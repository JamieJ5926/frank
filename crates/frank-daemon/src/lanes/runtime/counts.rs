use super::*;
use frank_panel_wire::LaneActivity;
use frank_types::{AssistantMessageEvent, LaneLive, LiveBlock, RunningCall};

/// A `task` wait a lane has open. `keys` are the child ids or lane ids the call names, `any` is its
/// mode (mode any returns on the first settle, mode all on the last) and `since_ms` is when it began.
/// While the wait is the lane's only tool in flight, the lane emits nothing but the wait's own progress
/// reads, so `since_ms` is the last event the lane made itself.
#[derive(Debug, Clone)]
pub struct Wait {
    pub keys: Vec<String>,
    pub any: bool,
    pub since_ms: u64,
}

/// A provider retry a lane has scheduled and not yet finished: `attempt` of `max_attempts`, after
/// `delay_ms`, failed with `error`. `until_ms` is when that delay ends, in Unix milliseconds; the lane's
/// stall clock does not start before it.
#[derive(Debug, Clone)]
pub struct Retry {
    pub attempt: u32,
    pub max_attempts: u32,
    pub delay_ms: u64,
    pub until_ms: u64,
    pub error: String,
}

/// A lane's message in progress and its running tool calls, held within `lanes.liveBytes`.
#[derive(Debug, Clone, Default)]
pub struct LiveMessage {
    /// The message's blocks in stream order, each with its stream `content_index`.
    blocks: Vec<(usize, LiveBlock)>,
    running: Vec<RunningCall>,
    /// Bytes of thinking, reply text and tool arguments in `blocks`.
    bytes: usize,
    /// The byte limit was reached: nothing more is added to this message, so no block has a hole.
    full: bool,
}

impl LiveMessage {
    /// The reply text so far; `None` when there is none.
    pub fn text(&self) -> Option<String> {
        let text: String = self
            .blocks
            .iter()
            .filter_map(|(_, block)| match block {
                LiveBlock::Text { text } => Some(text.as_str()),
                LiveBlock::Thinking { .. } | LiveBlock::Tool { .. } => None,
            })
            .collect();
        (!text.is_empty()).then_some(text)
    }

    /// Whether the message in progress has no block.
    pub fn no_blocks(&self) -> bool {
        self.blocks.is_empty()
    }

    /// The wire copy, for a run that had finished `message` messages before this one.
    pub fn snapshot(&self, message: u64) -> LaneLive {
        LaneLive {
            message,
            blocks: self.blocks.iter().map(|(_, block)| block.clone()).collect(),
            running: self.running.clone(),
        }
    }

    /// Drops the message's blocks; the running calls stay.
    fn end_message(&mut self) {
        self.blocks.clear();
        self.bytes = 0;
        self.full = false;
    }

    /// The part of `delta` that fits under `limit` bytes (0: no limit), counted as held.
    fn take<'a>(&mut self, delta: &'a str, limit: usize) -> &'a str {
        if self.full {
            return "";
        }
        let mut kept = delta;
        if limit > 0 && delta.len() > limit.saturating_sub(self.bytes) {
            kept = &delta[..delta.floor_char_boundary(limit.saturating_sub(self.bytes))];
            self.full = true;
        }
        self.bytes += kept.len();
        kept
    }

    /// Appends a thinking or reply delta to the last block when it is the same block, else starts one.
    fn push_delta(&mut self, content_index: usize, thinking: bool, delta: &str, limit: usize) {
        let delta = self.take(delta, limit);
        if delta.is_empty() {
            return;
        }
        match self.blocks.last_mut() {
            Some((index, LiveBlock::Thinking { text })) if thinking && *index == content_index => {
                text.push_str(delta);
            }
            Some((index, LiveBlock::Text { text })) if !thinking && *index == content_index => {
                text.push_str(delta);
            }
            _ => {
                let text = delta.to_owned();
                let block = if thinking {
                    LiveBlock::Thinking { text }
                } else {
                    LiveBlock::Text { text }
                };
                self.blocks.push((content_index, block));
            }
        }
    }

    fn start_call(&mut self, content_index: usize, name: &str, id: Option<&str>) {
        if self.full {
            return;
        }
        self.blocks.push((
            content_index,
            LiveBlock::Tool {
                id: id.unwrap_or_default().to_owned(),
                name: name.to_owned(),
                args: String::new(),
            },
        ));
    }

    fn push_args(&mut self, content_index: usize, delta: &str, limit: usize) {
        let delta = self.take(delta, limit);
        let args = self.blocks.iter_mut().rev().find_map(|(index, block)| match block {
            LiveBlock::Tool { args, .. } if *index == content_index => Some(args),
            _ => None,
        });
        if let Some(args) = args {
            args.push_str(delta);
        }
    }
}

/// The payload a refused hand-in carries in its result's details, `None` for any other `yield` result.
fn held_hand_in(details: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    let yielded = details?.get("yield")?;
    if yielded.get("case")?.as_str()? != frank_runtime::todo_reminder::HAND_IN_CASE {
        return None;
    }
    yielded.get(frank_runtime::todo_reminder::HELD_KEY).cloned()
}

/// What the runtime saw a lane do. Kept per lane, not on the orch row, so `lanes.tsv` keeps its
/// shape.
#[derive(Debug, Clone, Default)]
pub struct Counts {
    pub turns: u64,
    pub tools: u64,
    pub last_tool: Option<frank_types::LaneTool>,
    /// The tool call id of `last_tool`, so a `task` wait can pair a live call's start with its name
    /// when several tools run in one batch.
    pub last_tool_id: Option<String>,
    pub data: Option<serde_json::Value>,
    /// The payload of the last accepted `yield`, kept when later work clears `data`. A lane that submitted
    /// its yield is settled with it and is never nudged to yield again.
    pub submitted: Option<serde_json::Value>,
    /// The payload of the last hand-in the todo reminder refused. It is no yield: the run ends with it as its report
    /// only when no `yield` is accepted after it. It never enters `submitted` or `data`.
    pub refused: Option<serde_json::Value>,
    /// Whether the last accepted `yield` still owed its todo list when the run judged it, `None` until it does. The todo
    /// reminder accepts one unjudged while children or jobs run. One that owed nothing stands whatever the lane does
    /// after it; one that owed is judged again after each later turn.
    pub hand_in_owes: Option<bool>,
    /// The text the last non-carried Completed settle delivered; a wake run that ends with it still
    /// set did not yield again.
    pub settled_output: Option<String>,
    pub calls: Vec<frank_types::Call>,
    /// The paths this run's `write`, `edit` and `ast_rewrite` calls named, counted once each ran without an
    /// error; carried across wake runs, because the yield gate's own list lives as long as the chat
    /// and the settle must read the same set.
    pub written: frank_archive::claim_check::WrittenPaths,
    /// The message in progress and the running calls. The lane view draws them as the lane works.
    pub live: LiveMessage,
    /// The message of the terminal `yield` refusal that ended the lane's turn, if one did.
    pub yield_abort: Option<String>,
    /// Unix milliseconds of the lane's last event (a stream chunk, a tool event or a turn end).
    /// `None` until the first event of this daemon's run.
    pub last_event_at: Option<u64>,
    /// Tool calls in flight, and the hold a lane keeps for its children after its run (no event marks
    /// it). A lane with one is stalled only through its open `task` wait, see `waits`.
    pub in_flight: u32,
    /// Whether `in_flight` holds the yield-loop hold now. `tools_in_flight` leaves it out.
    pub held: bool,
    /// Whether the lane waits in its provider's queue now (`provider_slot`). Its turn comes without an event of
    /// its own, so it is not stalled meanwhile.
    pub slot_queued: bool,
    /// The `task` waits open now, by tool call id. `agent_tree::blocked_waits` reads them.
    pub waits: BTreeMap<String, Wait>,
    /// What each other call in flight waits on, by tool call id: a job, a landing, mail or the user. A call that is
    /// no wait has no entry. Set once at the call's start (`LaneRuntime::observe`), with the life `waits` has.
    pub open: BTreeMap<String, LaneActivity>,
    /// What the lane is held for after its turn ended: its running helpers, else its background job. Set by
    /// `LaneRuntime::note_hold`; cleared before the lane's next send and when its run ends.
    pub hold: Option<LaneActivity>,
    /// The provider retry scheduled now, set by `RetryScheduled` and cleared by `RetryFinished`.
    pub retry: Option<Retry>,
    /// Why the lane's run waits now for a `providers.<name>.maxConcurrentLanes` permit. Set and cleared by
    /// `provider_slot`; on a mirror lane it is the reason on its host's last row, set by absorb.
    pub provider_wait: Option<String>,
    /// A mirror lane's activity on its host's last row; set by absorb, never by a local run. The mirror holds
    /// none of its host's waits, build records or open calls, so `agent_tree::row` reads its activity from here.
    pub peer_activity: Option<LaneActivity>,
    /// A mirror lane's open model request start, live tool start and live tool from its host's last row.
    pub peer_inflight_since: Option<u64>,
    pub peer_tool_since: Option<u64>,
    pub peer_active_tool: Option<frank_types::LaneTool>,
    /// A mirror lane's stalled flag as its host daemon computed it, with the host's blocked-wait mark; set by
    /// absorb, never by a local run. It drives the mirror's row and the blocked-wait chain.
    pub peer_stalled: bool,
    /// A mirror lane's own stalled flag as its host computed it, without the mark. A `task` wait returns a
    /// waited child on this one; set by absorb, never by a local run.
    pub peer_own_stalled: bool,
    /// Whether `data` was set by this run's yield. Only that data is invalidated by later work; a
    /// payload carried over a wake (`next_run`) survives this run's first tools.
    pub data_from_this_run: bool,
    /// The lane's open model request: the meter the lane's chat stamps on every send and chunk.
    pub inflight: Arc<InflightMeter>,
    /// Whether the lane's chat runs a send now. False while the lane starts, waits between sends for
    /// children and jobs, or settles.
    pub sending: bool,
    /// Whether a compaction's summary call runs now: a model call `inflight` does not meter.
    pub compacting: bool,
    /// The budget axes whose hand-over warning the lane was sent, until a raise withdraws it.
    pub budget_warned: BTreeSet<&'static str>,
    /// Why the stuck-lane sweep (`stall.rs`) ended the run: set just before its cancel fires, read and taken by the
    /// settle, which makes the lane `Failed` with this reason instead of `Cancelled`.
    pub stuck: Option<String>,
}

impl Counts {
    /// The tool calls in flight: `in_flight` less the yield-loop hold.
    pub fn tools_in_flight(&self) -> u32 {
        self.in_flight.saturating_sub(u32::from(self.held))
    }

    /// The oldest tool call executing now: its start and the arguments it was started with.
    /// `last_tool` can name a different call when a batch runs several tools concurrently.
    pub fn live_tool(
        &self,
        last_tool_id: Option<&str>,
        last_tool: Option<&frank_types::LaneTool>,
    ) -> Option<(u64, Option<frank_types::LaneTool>)> {
        let call = self.live.running.iter().min_by_key(|call| call.since_ms)?;
        let tool = (last_tool_id == Some(call.id.as_str()))
            .then(|| last_tool.cloned())
            .flatten();
        Some((call.since_ms, tool))
    }

    /// Puts back the submitted payload that later work in this run cleared, so the settle and the
    /// nudge read the result the lane submitted.
    pub(super) fn restore_submitted(&mut self) {
        if self.data.is_none() && self.submitted.is_some() {
            self.data = self.submitted.clone();
            self.data_from_this_run = false;
        }
    }

    /// Drops the yield a failed cheap-model turn left, so the stronger model's own counts.
    pub(super) fn clear_yield(&mut self) {
        self.yield_abort = None;
        self.data = None;
        self.submitted = None;
        self.refused = None;
        self.hand_in_owes = None;
        self.data_from_this_run = false;
        self.settled_output = None;
    }

    /// Starts a wake run's tallies. The lane's yield, settled output, last event, open tools and
    /// running calls carry over.
    pub(super) fn next_run(&mut self) {
        *self = Counts {
            data: self.data.take(),
            submitted: self.submitted.take(),
            refused: self.refused.take(),
            hand_in_owes: self.hand_in_owes,
            settled_output: self.settled_output.take(),
            last_event_at: self.last_event_at,
            in_flight: self.in_flight,
            live: LiveMessage {
                running: std::mem::take(&mut self.live.running),
                ..LiveMessage::default()
            },
            held: self.held,
            waits: std::mem::take(&mut self.waits),
            open: std::mem::take(&mut self.open),
            written: std::mem::take(&mut self.written),
            peer_stalled: self.peer_stalled,
            peer_own_stalled: self.peer_own_stalled,
            inflight: self.inflight.clone(),
            ..Counts::default()
        };
    }

    pub(crate) fn observe(&mut self, event: &AgentEvent, live_bytes: usize) {
        // Nothing else is emitted until the compaction lands or fails, so any later event ends it.
        self.compacting = matches!(event, AgentEvent::CompactionStart);
        // A nested call's card events are no call the model made, so they count nowhere.
        if matches!(
            event,
            AgentEvent::ToolExecutionStart { nested: true, .. }
                | AgentEvent::ToolExecutionEnd { nested: true, .. }
        ) {
            return;
        }
        // A call counts once it ran: a call refused past the cap starts and ends with no duration.
        if let AgentEvent::ToolExecutionEnd {
            tool_call_id,
            duration_ms,
            result,
            ..
        } = event
        {
            self.in_flight = self.in_flight.saturating_sub(1);
            self.waits.remove(tool_call_id);
            self.open.remove(tool_call_id);
            self.live.running.retain(|call| call.id != *tool_call_id);
            self.written.finished(
                tool_call_id,
                *duration_ms,
                result.is_error,
                result.details.as_ref(),
            );
            if duration_ms.is_some() {
                self.tools += 1;
            }
        }
        match event {
            AgentEvent::MessageStart { .. } => {
                self.live.end_message();
                // The retried reply's first event: the lane is no longer waiting out the retry delay.
                self.retry = None;
            }
            AgentEvent::MessageUpdate { event } => match event {
                AssistantMessageEvent::TextDelta { content_index, delta } => {
                    self.live.push_delta(*content_index, false, delta, live_bytes);
                }
                AssistantMessageEvent::ThinkingDelta {
                    content_index,
                    delta,
                    ..
                } => {
                    self.live.push_delta(*content_index, true, delta, live_bytes);
                }
                AssistantMessageEvent::ToolcallStart { content_index, name, id } => {
                    self.live.start_call(*content_index, name, id.as_deref());
                }
                AssistantMessageEvent::ToolcallDelta { content_index, delta } => {
                    self.live.push_args(*content_index, delta, live_bytes);
                }
                _ => {}
            },
            AgentEvent::MessageEnd {
                message: Message::Assistant(_),
            } => {
                self.live.end_message();
                self.turns += 1;
                // This turn may have closed the items the hand-in owed.
                self.hand_in_owes = self.hand_in_owes.filter(|owes| !owes);
            }
            AgentEvent::MessageEnd { .. } => self.live.end_message(),
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
                ..
            } => {
                // Work after this run's yield clears `data`; `submitted` keeps the payload for the
                // settle, and a payload carried over a wake survives the run's first tools.
                if tool_name != "yield" && self.data_from_this_run {
                    self.data = None;
                    self.data_from_this_run = false;
                }
                self.in_flight += 1;
                self.live.running.push(RunningCall {
                    id: tool_call_id.clone(),
                    since_ms: now_ms(),
                });
                self.last_tool = Some(frank_types::LaneTool {
                    name: tool_name.clone(),
                    args: args.clone(),
                });
                self.last_tool_id = Some(tool_call_id.clone());
                self.written.started(tool_call_id, tool_name, args);
            }
            AgentEvent::ToolExecutionEnd {
                tool_name, result, ..
            } if tool_name == "yield" => {
                // A call listed beside the yield in its batch does not void it: the model wrote
                // both before seeing either result.
                if !result.is_error {
                    self.data = result
                        .details
                        .as_ref()
                        .and_then(|details| details.get("data"))
                        .cloned();
                    self.data_from_this_run = true;
                    self.submitted = self.data.clone();
                    self.refused = None;
                    self.hand_in_owes = None;
                    self.settled_output = None;
                } else if let Some(held) = held_hand_in(result.details.as_ref()) {
                    // A hand-in the todo reminder refused is no delivered yield: `data` and `submitted` stay as they were.
                    self.refused = Some(held);
                } else if result
                    .details
                    .as_ref()
                    .and_then(|details| details.pointer("/yield/status"))
                    == Some(&serde_json::json!("exhausted"))
                {
                    self.data = None;
                    self.submitted = None;
                    self.data_from_this_run = false;
                    self.settled_output = None;
                    self.yield_abort = Some(
                        result
                            .content
                            .iter()
                            .find_map(|part| match part {
                                frank_types::UserContent::Text(text) => Some(text.text.clone()),
                                frank_types::UserContent::Image(_) => None,
                            })
                            .unwrap_or_default(),
                    );
                }
            }
            AgentEvent::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => {
                self.retry = Some(Retry {
                    attempt: *attempt,
                    max_attempts: *max_attempts,
                    delay_ms: *delay_ms,
                    until_ms: now_ms().saturating_add(*delay_ms),
                    error: error_message.clone(),
                });
            }
            AgentEvent::RetryFinished { .. } => self.retry = None,
            AgentEvent::Call { call } => self.calls.push(call.clone()),
            _ => {}
        }
    }
}

