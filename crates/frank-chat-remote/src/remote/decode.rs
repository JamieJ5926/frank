//! The mirror and the broadcasts that update it. Accessors read that copy.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Result, anyhow};
use frank_rpc::commands::stdio::get_messages::{GetMessages, Paging};
use frank_rpc::commands::{
    self,
    entries::{Op, RpcCommand},
};
use frank_rpc::host::Broadcast;
use frank_rpc::port::{CompactionFailed, ModelChoice, SkippedChoice};
use frank_rpc::protocol::{MirrorParts, TranscriptWindow};
use frank_session::session::{PromptReceipt, SessionEntry};
use frank_tools::jobs::{JobSummary, Kind, ServiceMode};
use frank_tools_lanes::tools::ask::AskRequest;
use frank_types::PromptTemplate;
use frank_types::Question;
use frank_types::{
    AgentEvent, AssistantContent, AssistantMessage, AssistantMessageEvent, Call, Message,
    StopReason, ThinkingLevel,
};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{ChatInner, ChoiceRow, Idle, Mirror, QueuedMessages, Tombstone, Turns};

use super::connection::{call_rpc, connection_cut, daemon_down};

/// Whether two messages are one message: a reply by its timestamp, a tool result also by its call
/// id, and anything else only when all of it is equal.
fn same_message(a: &Message, b: &Message) -> bool {
    match (a, b) {
        (Message::Assistant(a), Message::Assistant(b)) => a.timestamp == b.timestamp,
        (Message::ToolResult(a), Message::ToolResult(b)) => {
            a.timestamp == b.timestamp && a.tool_call_id == b.tool_call_id
        }
        _ => a == b,
    }
}

/// What the chat has been handed of the running turn's transcript, so a resync can give the screen
/// only the messages and tool calls the dropped events did not bring.
#[derive(Default)]
struct Delivered {
    /// The last transcript message the screen was given.
    last: Option<Message>,
    /// Tool calls whose execution start the screen was given, live or from an earlier resync, keyed
    /// by their reply's timestamp and call id.
    started: BTreeSet<(u64, String)>,
    /// Tool calls whose execution end the screen was given, live or from an earlier resync, keyed
    /// by their reply's timestamp and call id.
    ended: BTreeSet<(u64, String)>,
    /// Whether an assistant reply's start was given and its end has not.
    assistant_open: bool,
    /// Whether the open assistant reply lost tool-call update events to a drop, so its later
    /// streamed tool-call cards would land ahead of the cards its dropped calls draw at execution.
    updates_cut: bool,
    /// The timestamp of the open assistant reply whose start the screen was given.
    open_timestamp: Option<u64>,
    /// The timestamp of the last assistant reply whose start or end the screen was given.
    reply_timestamp: Option<u64>,
    /// The text deltas the screen was given of the open reply.
    streamed_text: String,
    /// The thinking deltas the screen was given of the open reply.
    streamed_thinking: String,
}

/// Hands one live event to the screen, noting what of the turn's transcript it brings. A tool call
/// the screen already has a card for is not started a second time: a resync can have drawn the card
/// from the snapshot before the live event arrives.
fn forward_event(event: AgentEvent, delivered: &mut Delivered, on_event: &mut dyn FnMut(AgentEvent)) {
    match &event {
        AgentEvent::MessageStart { message } => match message {
            Message::Assistant(reply) => {
                delivered.assistant_open = true;
                delivered.open_timestamp = Some(reply.timestamp);
                delivered.reply_timestamp = Some(reply.timestamp);
                delivered.streamed_text.clear();
                delivered.streamed_thinking.clear();
            }
            Message::User(_) | Message::Custom(_) => delivered.last = Some(message.clone()),
            _ => {}
        },
        AgentEvent::MessageEnd { message } => match message {
            Message::Assistant(reply) => {
                if delivered.assistant_open {
                    // A drop took some of the reply's deltas: hand the screen the rest before the end.
                    emit_missing_deltas(reply, delivered, on_event);
                }
                delivered.assistant_open = false;
                delivered.updates_cut = false;
                delivered.open_timestamp = None;
                delivered.reply_timestamp = Some(reply.timestamp);
                delivered.streamed_text.clear();
                delivered.streamed_thinking.clear();
                delivered.last = Some(message.clone());
            }
            Message::ToolResult(_) => delivered.last = Some(message.clone()),
            _ => {}
        },
        AgentEvent::MessageUpdate { event } => {
            match event {
                AssistantMessageEvent::TextDelta { delta, .. } => {
                    delivered.streamed_text.push_str(delta);
                }
                AssistantMessageEvent::ThinkingDelta { delta, .. } => {
                    delivered.streamed_thinking.push_str(delta);
                }
                _ => {}
            }
            if delivered.updates_cut
                && matches!(
                    event,
                    AssistantMessageEvent::ToolcallStart { .. }
                        | AssistantMessageEvent::ToolcallDelta { .. }
                        | AssistantMessageEvent::ToolcallEnd { .. }
                )
            {
                return;
            }
        }
        AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
            if let Some(timestamp) = delivered.reply_timestamp
                && delivered.started.contains(&(timestamp, tool_call_id.clone()))
            {
                delivered.ended.insert((timestamp, tool_call_id.clone()));
            }
        }
        AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
            if let Some(timestamp) = delivered.reply_timestamp
                && !delivered.started.insert((timestamp, tool_call_id.clone()))
            {
                return;
            }
        }
        _ => {}
    }
    on_event(event);
}

/// The reply a snapshot holds for the turn that just ended: the last assistant message after the
/// turn's last user message, when it ends the turn (a tool-use, pending or paused reply has not
/// ended it), as the headless held run reads it.
fn turn_reply(messages: &[Message]) -> Option<&AssistantMessage> {
    let reply = messages
        .iter()
        .rev()
        .take_while(|message| !matches!(message, Message::User(_)))
        .find_map(|message| match message {
            Message::Assistant(reply) => Some(reply),
            _ => None,
        })?;
    (!matches!(
        reply.stop_reason,
        StopReason::ToolUse | StopReason::Pending | StopReason::Pause
    ))
    .then_some(reply)
}

/// Hands the screen the rest of the text and thinking of a reply it only streamed part of before
/// the drop, as the deltas up to the snapshot's full content.
fn emit_missing_deltas(
    reply: &AssistantMessage,
    delivered: &Delivered,
    on_event: &mut dyn FnMut(AgentEvent),
) {
    let text: String = reply
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    // Thinking first: a row opened after the text would draw the thinking below the answer.
    let thinking: String = reply
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Thinking(thinking) => Some(thinking.thinking.as_str()),
            _ => None,
        })
        .collect();
    if let Some(delta) = thinking.strip_prefix(&delivered.streamed_thinking)
        && !delta.is_empty()
    {
        on_event(AgentEvent::MessageUpdate {
            event: AssistantMessageEvent::ThinkingDelta {
                content_index: 0,
                delta: delta.to_owned(),
                note: false,
            },
        });
    }
    if let Some(delta) = text.strip_prefix(&delivered.streamed_text)
        && !delta.is_empty()
    {
        on_event(AgentEvent::MessageUpdate {
            event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: delta.to_owned(),
            },
        });
    }
}

/// Hands `on_event` the messages of a resync's snapshot that the dropped events did not bring, in
/// transcript order, as the live events draw them, and the cards and results of tool calls whose
/// execution events were dropped. `base_start` and `baseline` are the mirror window the turn started
/// from; `window_start` and `messages` are the refreshed mirror window.
fn replay_missed(
    messages: &[Message],
    window_start: usize,
    base_start: usize,
    baseline: &[Message],
    delivered: &mut Delivered,
    on_event: &mut dyn FnMut(AgentEvent),
) -> bool {
    let base_end = base_start + baseline.len();
    let new_end = window_start + messages.len();
    // The transcript index just past the last message the screen holds.
    let cut = match &delivered.last {
        Some(last) => match messages.iter().rposition(|message| same_message(message, last)) {
            Some(index) => window_start + index + 1,
            None => return false,
        },
        None => {
            // Nothing was handed this turn: the drawn prefix is the baseline, provided the window
            // still holds the same messages there.
            let overlap_lo = base_start.max(window_start);
            let overlap_hi = base_end.min(new_end);
            let agrees = (overlap_lo..overlap_hi)
                .all(|abs| same_message(&baseline[abs - base_start], &messages[abs - window_start]));
            if !agrees {
                return false;
            }
            base_end
        }
    };
    let missed_from = cut.saturating_sub(window_start).min(messages.len());
    // This turn's messages start where the turn's baseline ended.
    let turn_from = base_end.saturating_sub(window_start).min(messages.len());
    // The cards and results of replies the screen already got, whose execution events the drop lost.
    for index in turn_from.min(missed_from)..missed_from {
        if let Message::Assistant(reply) = &messages[index] {
            emit_tool_calls(reply, index, messages, delivered, on_event);
        }
    }
    for index in missed_from..messages.len() {
        let message = &messages[index];
        match message {
            Message::User(_) | Message::Custom(_) => {
                if let Message::Custom(custom) = message
                    && !custom.display
                {
                    delivered.last = Some(message.clone());
                    continue;
                }
                on_event(AgentEvent::MessageStart { message: message.clone() });
                on_event(AgentEvent::MessageEnd { message: message.clone() });
                delivered.last = Some(message.clone());
            }
            Message::Assistant(reply) => {
                if delivered.assistant_open && delivered.open_timestamp == Some(reply.timestamp) {
                    // The screen streamed part of this reply before the drop: give it the rest of
                    // the snapshot's text and thinking, then the end that settles the row.
                    emit_missing_deltas(reply, delivered, on_event);
                    on_event(AgentEvent::MessageEnd { message: message.clone() });
                } else {
                    on_event(AgentEvent::MessageStart { message: message.clone() });
                    on_event(AgentEvent::MessageEnd { message: message.clone() });
                }
                delivered.assistant_open = false;
                delivered.updates_cut = false;
                delivered.open_timestamp = None;
                delivered.reply_timestamp = Some(reply.timestamp);
                delivered.streamed_text.clear();
                delivered.streamed_thinking.clear();
                delivered.last = Some(message.clone());
                emit_tool_calls(reply, index, messages, delivered, on_event);
            }
            Message::ToolResult(result) => {
                // The reply that holds the call, found by scanning back from the result; when the
                // replayed range does not reach it, the reply the screen was given the call under.
                let owner = messages[..index].iter().rev().find_map(|message| match message {
                    Message::Assistant(reply) => reply
                        .content
                        .iter()
                        .any(|block| match block {
                            AssistantContent::ToolCall(call) => call.id == result.tool_call_id,
                            _ => false,
                        })
                        .then_some(reply.timestamp),
                    _ => None,
                });
                let timestamp = owner.or_else(|| {
                    delivered
                        .started
                        .iter()
                        .find(|(_, id)| *id == result.tool_call_id)
                        .map(|(timestamp, _)| *timestamp)
                });
                // A call whose start the screen was given, whose end the drop lost, settles from its
                // result even when its reply is outside the replayed range.
                let settles = match timestamp {
                    Some(timestamp) => {
                        delivered.started.contains(&(timestamp, result.tool_call_id.clone()))
                            && delivered.ended.insert((timestamp, result.tool_call_id.clone()))
                    }
                    None => false,
                };
                if settles {
                    on_event(AgentEvent::ToolExecutionEnd {
                        tool_call_id: result.tool_call_id.clone(),
                        tool_name: result.tool_name.clone(),
                        result: result.clone(),
                        duration_ms: result.duration_ms,
                        nested: false,
                    });
                }
                delivered.last = Some(message.clone());
            }
            Message::System(_) => {}
        }
    }
    true
}

/// Draws the tool calls of `reply` as their live execution events do: a card at each call's start
/// and its result settled on the card at its end. A call the screen already has a card for keeps
/// it, and settling a card that already took its result changes nothing.
fn emit_tool_calls(
    reply: &AssistantMessage,
    index: usize,
    messages: &[Message],
    delivered: &mut Delivered,
    on_event: &mut dyn FnMut(AgentEvent),
) {
    // A reply's results are committed after it, before the next assistant reply.
    let results_end = messages[index + 1..]
        .iter()
        .position(|message| matches!(message, Message::Assistant(_)))
        .map_or(messages.len(), |offset| index + 1 + offset);
    let results = &messages[index + 1..results_end];
    for block in &reply.content {
        let AssistantContent::ToolCall(call) = block else { continue };
        if delivered.started.insert((reply.timestamp, call.id.clone())) {
            on_event(AgentEvent::ToolExecutionStart {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                args: call.arguments.clone(),
                nested: false,
            });
        }
        if let Some(result) = results.iter().find_map(|message| match message {
            Message::ToolResult(result) if result.tool_call_id == call.id => Some(result),
            _ => None,
        }) && delivered.ended.insert((reply.timestamp, call.id.clone()))
        {
            on_event(AgentEvent::ToolExecutionEnd {
                tool_call_id: call.id.clone(),
                tool_name: result.tool_name.clone(),
                result: result.clone(),
                duration_ms: result.duration_ms,
                nested: false,
            });
        }
    }
}

/// A `get_messages` reply: the page and where it starts.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessagesPage {
    messages: Vec<Message>,
    window: TranscriptWindow,
}

fn choices(rows: &[ChoiceRow]) -> Vec<ModelChoice> {
    rows.iter()
        .map(|row| ModelChoice {
            provider: row.provider.clone(),
            id: row.id.clone(),
            name: row.name.clone(),
            window_tokens: row.window_tokens,
            reasoning: row.reasoning,
            cost: row.cost,
            input: row.input.clone(),
            max_tokens: row.max_tokens,
            accounts: row.accounts.clone(),
        })
        .collect()
}

impl super::ChatInner {
    /// Asks later `mirror` requests for these transcript views. The client sets what it is drawing,
    /// so `/tree` and the panel pay for the entries and a pick does not.
    pub fn want_parts(&self, parts: MirrorParts) {
        self.wants.set(parts);
    }
    /// The transcript views this client asks for now.
    pub fn parts(&self) -> MirrorParts {
        self.wants.get()
    }
    /// One `mirror` request, replacing the whole mirror.
    pub async fn refresh_from_daemon(&self) -> Result<()> {
        let value = self.mirror_reply().await?;
        self.install_mirror(value)
    }
    /// Replaces the whole mirror with a `mirror` reply.
    fn install_mirror(&self, value: Value) -> Result<()> {
        let mut next: Mirror = serde_json::from_value(value)
            .map_err(|error| anyhow!("reading the session mirror: {error}"))?;
        next.received = Some(Instant::now());
        next.queued = self.mirror.borrow_mut().queued.take();
        *self.selector.borrow_mut() = (!next.model.provider.is_empty())
            .then(|| format!("{}/{}", next.model.provider, next.model.id));
        *self.mirror.borrow_mut() = next;
        Ok(())
    }
    /// The `mirror` line this client sends: the read view for the parts it is drawing.
    pub(super) fn mirror_line(&self) -> Result<String> {
        Ok(serde_json::to_string(&self.mirror_command())?)
    }
    /// The `mirror` command [`Self::mirror_line`] carries.
    pub(super) fn mirror_command(&self) -> RpcCommand {
        let builtin = self
            .local
            .builtin
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        RpcCommand::Mirror(frank_rpc::commands::stdio::mirror::Mirror {
            builtin,
            parts: self.wants.get(),
            max_bytes: self.next_mirror_budget.take(),
        })
    }
    /// One `mirror` round trip, with the reply read into a mirror.
    async fn mirror_reply(&self) -> Result<Value> {
        let line = self.mirror_line()?;
        self.rpc_line("mirror", line).await
    }
    /// Notices this client raised itself, and attach-reply warnings held before a warning sink was
    /// set. A refreshed mirror carries no warning list.
    pub fn take_warnings(&self) -> Vec<String> {
        let mut warnings = std::mem::take(&mut *self.warnings.borrow_mut());
        if let Turns::Outside(session) = &self.turns
            && let Ok(held) = session.try_borrow()
        {
            warnings.extend(held.take_warnings());
        }
        warnings
    }
    pub fn trust_override(&self) -> Option<bool> {
        self.trust_override
    }
    pub fn session_id(&self) -> Option<String> {
        self.outside_session_id().or_else(|| self.mirror.borrow().session.id.clone())
    }
    /// The id the daemon's safety gate stamps on its tickets, which a fork or clone does not move.
    pub fn approval_session(&self) -> Option<String> {
        let mirror = self.mirror.borrow();
        mirror
            .session
            .approval_session
            .clone()
            .or_else(|| mirror.session.id.clone())
    }
    pub fn session_file(&self) -> Option<PathBuf> {
        self.mirror.borrow().session.file.clone()
    }
    pub fn session_name(&self) -> Option<String> {
        self.mirror.borrow().session.name.clone()
    }
    pub fn session_parent(&self) -> Option<String> {
        self.mirror.borrow().session.parent_session.clone()
    }
    pub fn tombstones(&self) -> Vec<Tombstone> {
        self.mirror.borrow().session.tombstones.clone()
    }
    /// The earliest timestamp among the branch's context heads, from the daemon's mirror. `None`
    /// from an older daemon that does not send it.
    pub fn branch_floor_ms(&self) -> Option<i64> {
        self.mirror.borrow().branch_floor_ms
    }
    pub fn leaf_seq(&self) -> Option<usize> {
        self.mirror.borrow().session.leaf_seq
    }
    /// The prompt receipt of the last run, `None` before the chat's first run.
    pub fn receipt(&self) -> Option<PromptReceipt> {
        self.mirror.borrow().receipt.clone()
    }
    pub fn panel_settings(&self) -> frank_settings::panel::PanelSettings {
        self.local.panel.clone()
    }
    pub fn binary_reload(&self) -> frank_settings::Reload {
        self.local.reload
    }
    pub fn branch_summary_settings(&self) -> &frank_settings::session::BranchSummarySettings {
        &self.local.branch_summary
    }
    pub fn chars_per_token(&self) -> u64 {
        self.local.chars_per_token
    }
    pub fn job_summaries(&self) -> Vec<JobSummary> {
        self.mirror
            .borrow()
            .jobs
            .iter()
            .map(|job| JobSummary {
                id: job.id.clone(),
                command: job.command.clone(),
                kind: if job.kind == "service" {
                    Kind::Service
                } else {
                    Kind::Job
                },
                mode: job.mode.as_deref().and_then(ServiceMode::parse),
                running: job.running,
                exit_code: job.exit_code,
                timed_out: job.timed_out,
                cancelled: job.cancelled,
                signalled: false,
                output_path: job.output_path.clone(),
                wall_secs: job.wall_secs,
                started: None,
            })
            .collect()
    }
    pub fn running_jobs(&self) -> usize {
        self.mirror.borrow().running_jobs
    }
    /// The child agents and plain background jobs running under this chat, services excluded.
    pub fn running_work(&self) -> usize {
        self.mirror.borrow().running_work
    }
    /// This chat's running background jobs with the elapsed seconds of the longest: the daemon's
    /// `wallSecs` snapshot for it plus the time since this mirror arrived. `None` when none runs.
    pub fn running_jobs_for(&self) -> Option<(usize, u64)> {
        let mirror = self.mirror.borrow();
        if mirror.running_jobs == 0 {
            return None;
        }
        let wall = mirror
            .jobs
            .iter()
            .filter(|job| job.running)
            .map(|job| job.wall_secs)
            .fold(0.0, f64::max);
        Some((
            mirror.running_jobs,
            (wall as u64) + mirror.received?.elapsed().as_secs(),
        ))
    }
    pub fn model_id(&self) -> String {
        self.mirror.borrow().model.id.clone()
    }
    pub fn provider(&self) -> String {
        self.mirror.borrow().model.provider.clone()
    }
    pub fn thinking(&self) -> (bool, ThinkingLevel) {
        let mirror = self.mirror.borrow();
        (mirror.thinking.reasoning, level_of(&mirror.thinking.level))
    }
    pub fn chain(&self) -> Option<String> {
        self.mirror.borrow().chain.clone()
    }
    pub fn context_window(&self) -> Option<u64> {
        self.mirror.borrow().context_window
    }
    pub fn history(&self) -> Vec<Message> {
        if let Turns::Outside(session) = &self.turns && let Ok(held) = session.try_borrow() { return self.outside_rows(held.history()); }
        self.mirror.borrow().messages.clone()
    }
    /// The rows an outside chat reads from its own session. A failed read is a warning and no rows.
    fn outside_rows<T: Default>(&self, rows: Result<T>) -> T { rows.unwrap_or_else(|error| { self.warnings.borrow_mut().push(format!("frank: warning: {error:#}")); T::default() }) }
    /// The queued steers and follow-ups the attach snapshot carried, taken once; `None` when no
    /// attach set them.
    pub fn take_queued(&self) -> Option<(Vec<String>, Vec<String>)> {
        self.mirror.borrow_mut().queued.take()
    }
    pub fn branch_messages(&self) -> Vec<Message> {
        self.mirror.borrow().branch_messages.clone()
    }
    /// How many branch messages before the mirror's first one the daemon did not send: the
    /// `branchWindow` of the `branchMessages` reply.
    pub fn earlier_branch_messages(&self) -> usize {
        self.mirror.borrow().branch_window.first_index
    }
    pub fn tree(&self) -> Vec<SessionEntry> {
        self.mirror.borrow().entries.clone()
    }
    /// Whether the mirror holds any entries. Reads the length, where `tree()` clones every entry.
    pub fn has_tree(&self) -> bool {
        !self.mirror.borrow().entries.is_empty()
    }
    /// How many messages before the mirror's first one the daemon did not send: the start of the
    /// transcript this client holds.
    pub fn earlier_messages(&self) -> usize {
        // An outside chat's `history` is the whole in-process transcript, not the mirror's window.
        if self.is_outside() { return 0; }
        self.mirror.borrow().window.first_index
    }
    /// Whether a round is open before the first reply of `history`: the mirror window's flag. An
    /// outside chat's `history` is its whole context, so the flag is that context's only while the
    /// window starts where it does; a window cut to the budget says nothing of the earlier start.
    pub fn history_round(&self) -> bool {
        let window = self.mirror.borrow().window;
        window.round && (window.first_index == 0 || !self.is_outside())
    }
    /// How many entries before the mirror's first one the daemon did not send.
    pub fn earlier_entries(&self) -> usize {
        self.mirror.borrow().entries_window.first_index
    }
    /// Starts the fetch of the page of messages that ends before `before`, the newest that fit the
    /// daemon's budget. The mirror keeps its newest window; the caller draws the page above its own
    /// rows. Runs beside the loop. Returns the page with its window.
    pub fn begin_messages_before(
        &self,
        before: usize,
    ) -> tokio::task::JoinHandle<Result<(Vec<Message>, TranscriptWindow)>> {
        let caller = self.caller();
        tokio::spawn(async move {
            let caller = caller?;
            let line = serde_json::to_string(&RpcCommand::GetMessages(GetMessages {
                paging: Paging {
                    before_index: Some(before),
                    max_bytes: None,
                },
            }))?;
            let value = call_rpc(&caller, "get_messages", line).await?;
            let page: MessagesPage = serde_json::from_value(value)
                .map_err(|error| anyhow!("reading the older messages: {error}"))?;
            Ok((page.messages, page.window))
        })
    }
    /// The branch's entries that are not messages, which a pick replays the session's shape from.
    pub fn control_entries(&self) -> Vec<SessionEntry> {
        if let Turns::Outside(session) = &self.turns && let Ok(held) = session.try_borrow() { return self.outside_rows(held.control_entries()); }
        self.mirror.borrow().control.clone()
    }
    /// The branch's `task` and `todo` tool results, which the rosters fold.
    pub fn roster_messages(&self) -> Vec<Message> {
        self.mirror.borrow().roster.clone()
    }
    /// The magic keywords the daemon applies to a turn, which the input box highlights. Borrowed
    /// rather than cloned, because the input box asks for them every frame.
    pub fn magic_words(&self) -> std::cell::Ref<'_, Vec<String>> {
        std::cell::Ref::map(self.mirror.borrow(), |mirror| &mirror.magic_words)
    }
    pub fn leaf_id(&self) -> Option<String> {
        self.mirror.borrow().leaf_id.clone()
    }
    pub fn last_call(&self) -> Option<Call> {
        self.mirror.borrow().last_call.clone()
    }
    pub fn fork_messages(&self) -> Vec<(String, String)> {
        self.mirror
            .borrow()
            .fork_messages
            .iter()
            .map(|row| (row.id.clone(), row.text.clone()))
            .collect()
    }
    pub fn extension_commands(&self, _builtin: &[&str]) -> Vec<frank_ext_wire::ext::CommandSpec> {
        // An outside chat has no route to run one, so it lists none.
        if self.is_outside() { return Vec::new(); }
        self.mirror
            .borrow()
            .extension_commands
            .iter()
            .map(|row| frank_ext_wire::ext::CommandSpec {
                name: row.name.clone(),
                description: row.description.clone(),
            })
            .collect()
    }
    /// The prompt templates the daemon's chat expands. Autocomplete reads only the name, the
    /// description and the argument hint; the body stays in the daemon, which expands `/name`.
    pub fn templates(&self) -> Vec<PromptTemplate> {
        self.mirror
            .borrow()
            .templates
            .iter()
            .map(|row| PromptTemplate {
                name: row.name.clone(),
                description: row.description.clone(),
                argument_hint: row.argument_hint.clone(),
                content: String::new(),
                file_path: PathBuf::new(),
            })
            .collect()
    }
    /// The daemon chat's skills as `(name, description)`, which the popup lists as `/skill:name`.
    pub fn skills(&self) -> Vec<(String, String)> {
        self.mirror
            .borrow()
            .skills
            .iter()
            .map(|row| (row.name.clone(), row.description.clone()))
            .collect()
    }
    /// When the mirror was last filled, or `None` before the daemon has answered one.
    pub fn mirror_stamp(&self) -> Option<std::time::Instant> {
        self.mirror.borrow().received
    }
    pub fn plan_on(&self) -> bool {
        if let Turns::Outside(session) = &self.turns && let Ok(held) = session.try_borrow() { return held.plan_on(); }
        self.mirror.borrow().plan
    }
    pub fn advisor_on(&self) -> bool {
        if let Turns::Outside(session) = &self.turns && let Ok(held) = session.try_borrow() { return held.advisor_on(); }
        self.mirror.borrow().advisor
    }
    /// The goal bounds the daemon's settings hold.
    pub fn goal_settings(&self) -> frank_settings::goal::GoalSettings {
        let goal = &self.mirror.borrow().goal;
        frank_settings::goal::GoalSettings {
            max_rounds: goal.max_rounds,
            max_turns_per_round: goal.max_turns,
            max_tokens: goal.max_tokens,
            max_idle_rounds: goal.max_idle_rounds,
            prompt: String::new(),
            done_check: goal.done_check.clone(),
            done_check_timeout_secs: goal.done_check_timeout_secs,
            background_wait_secs: goal.background_wait_secs,
        }
    }
    /// The goal the session's newest `goal` entry records.
    pub fn goal(&self) -> Option<frank_session::session::entries::GoalRecord> {
        self.control_entries()
            .into_iter()
            .rev()
            .find_map(|entry| match entry {
                SessionEntry::Goal(goal) => Some(goal.record),
                _ => None,
            })
    }
    pub fn vibe_on(&self) -> bool {
        self.mirror.borrow().vibe
    }
    pub fn fast_on(&self) -> bool {
        self.mirror.borrow().fast_mode
    }
    pub fn available_models(&self) -> Result<Vec<ModelChoice>> {
        Ok(choices(&self.mirror.borrow().models))
    }
    pub fn catalog_models(&self) -> Result<Vec<ModelChoice>> {
        Ok(choices(&self.mirror.borrow().catalog))
    }
    /// The `models.toml` rows the daemon left out of [`Self::catalog_models`].
    pub fn skipped_models(&self) -> Vec<SkippedChoice> {
        self.mirror.borrow().skipped_models.clone()
    }
    pub fn extensions_view(&self) -> Option<frank_panel_wire::ExtensionsView> {
        self.mirror.borrow().extensions.clone()
    }
    pub fn model_roles(&self) -> std::collections::BTreeMap<String, String> {
        self.mirror.borrow().model_roles.clone()
    }
    pub fn session_dir(&self) -> Option<PathBuf> {
        self.mirror.borrow().session_dir.clone()
    }
    /// The hook tally lives in the daemon, which runs the extensions, so the chat reads it from the mirror.
    pub fn hooks(&self) -> Option<Vec<frank_panel_wire::HookInfo>> {
        let hooks = self.mirror.borrow().hooks.clone();
        (!hooks.is_empty()).then_some(hooks)
    }
    pub fn seat_roles(&self) -> Vec<String> {
        self.mirror.borrow().seat_roles.clone()
    }
    /// The catalog row a bare `frank` starts on, borrowed from the mirror for the length of the
    /// call the scene makes on it.
    pub fn default_model(&self) -> Option<(String, String)> {
        let mirror = self.mirror.borrow();
        mirror
            .default_model
            .as_ref()
            .map(|row| (row.provider.clone(), row.id.clone()))
    }
    pub fn available_thinking_levels(&self) -> Vec<ThinkingLevel> {
        self.mirror
            .borrow()
            .thinking_levels
            .iter()
            .map(|level| level_of(level))
            .collect()
    }
    /// The cache note the daemon computed for a level change on the current row, from the mirror's
    /// thinking row.
    pub fn thinking_cache_note(&self, level: ThinkingLevel) -> Option<String> {
        self.mirror
            .borrow()
            .thinking
            .cache_notes
            .get(level.name())
            .cloned()
    }
    /// True when the session has a transcript to clone or fork. Read from the messages the mirror
    /// always carries, not from `entries`, which only a view that draws the tree asks for.
    pub fn has_conversation(&self) -> bool {
        !self.mirror.borrow().messages.is_empty()
    }
    /// The next broadcast: one a `!` bash run parked comes first, in arrival order. A broadcast, or the
    /// part of one, that the mirror already holds is skipped (see [`Self::unheld`]).
    async fn next_broadcast(&self) -> Option<Broadcast> {
        loop {
            let parked = self.parked.borrow_mut().pop_front();
            let broadcast = match parked {
                Some(broadcast) => broadcast,
                // A chat with no daemon connection gets no broadcast, which reads as a closed connection.
                None => match self.host() {
                    Ok(host) => host.next_broadcast().await?,
                    Err(_) => return None,
                },
            };
            if let Some(broadcast) = self.unheld(broadcast) {
                return Some(broadcast);
            }
        }
    }
    /// The part of `broadcast` the mirror does not already hold, `None` when all of it is held. A switch
    /// reads the mirror after the daemon has started the new session's wake, so the mirror can carry
    /// messages that are still queued here, and drawing them again doubles the turn. Only a switch arms
    /// `replayed`, and the first message the mirror does not hold disarms it. Tool execution events
    /// always pass: they update and settle cards whose results the mirror may already carry.
    fn unheld(&self, broadcast: Broadcast) -> Option<Broadcast> {
        let Some(skipping) = self.replayed.get() else {
            return Some(broadcast);
        };
        let mirror = self.mirror.borrow();
        let held = |message: &Message| mirror.messages.iter().any(|known| same_message(known, message));
        match broadcast {
            Broadcast::Wake(messages) => {
                let fresh: Vec<Message> = messages.into_iter().filter(|message| !held(message)).collect();
                if fresh.is_empty() {
                    return None;
                }
                self.replayed.set(None);
                Some(Broadcast::Wake(fresh))
            }
            Broadcast::Event(event) => {
                let skip = match event.as_ref() {
                    AgentEvent::MessageStart { message } => {
                        let skip = held(message);
                        self.replayed.set(skip.then_some(true));
                        skip
                    }
                    AgentEvent::MessageUpdate { .. } => skipping,
                    AgentEvent::MessageEnd { message } => {
                        let skip = held(message);
                        if skip {
                            self.replayed.set(Some(false));
                        }
                        skip
                    }
                    _ => false,
                };
                (!skip).then_some(Broadcast::Event(event))
            }
            other => Some(other),
        }
    }
    /// Waits until the daemon wakes this chat for background jobs that settled while it sat idle,
    /// and returns their notices, or until an agent event arrives that no turn of this chat is
    /// reading: a child's progress after the turn that spawned it ended. The daemon starts the wake
    /// turn itself, so the caller follows it with `follow_wake`. A status that moves the chat to
    /// another session or generation is handed back as `Replaced`, so the reattach runs outside
    /// this wait, which any other wake of the idle loop drops mid-await. A connection that closed
    /// ends the first idle wait that sees it with `Idle::AskClosed`, so the loop arms the redial
    /// (`start_redial`) after the reload poll; later waits hold until the redial swaps in a live
    /// connection.
    pub async fn next_completion(&self) -> Idle {
        if self.joined_mid_turn.take() {
            return Idle::Followed;
        }
        if let Turns::Outside(session) = &self.turns {
            let Ok(held) = session.try_borrow() else { return std::future::pending().await; };
            return Idle::Wake(held.next_completion().await);
        }
        let Ok(host) = self.host() else {
            return std::future::pending().await;
        };
        loop {
            // An answer to a picker the user opened while idle is sent from here, as a turn sends it.
            let broadcast = tokio::select! {
                Some((ask, answers)) = async { self.answered_rx.lock().await.recv().await } => {
                    let answer = commands::answer::AnswerOp { ask, answers, session: None };
                    if host.call(Op::Answer(answer)).await.is_err() {
                        let session = self.attached.borrow().session.clone().unwrap_or_default();
                        return Idle::Replaced(session);
                    }
                    continue;
                }
                broadcast = self.next_broadcast() => broadcast,
            };
            match broadcast {
                Some(Broadcast::Wake(messages)) => return Idle::Wake(messages),
                Some(Broadcast::Event(event)) => return Idle::Event(event),
                Some(Broadcast::TurnStarted) => return Idle::Followed,
                Some(Broadcast::Status { session, status }) => {
                    if self.reset(&session, status.generation) {
                        return Idle::Replaced(session);
                    }
                }
                Some(Broadcast::Ask {
                    ask,
                    id,
                    questions,
                    other_label,
                    preview,
                }) => self.open_ask(ask, id, questions, other_label, preview),
                Some(Broadcast::AskClosed { ask }) => {
                    self.close_ask(ask).await;
                    return Idle::AskClosed;
                }
                Some(Broadcast::Btw(outcome)) => self.send_btw(outcome),
                Some(Broadcast::RefreshBuild) => self.send_build_refresh(),
                Some(Broadcast::LookChanged) => self.send_look_reload(),
                Some(Broadcast::Warning(text)) => self.send_warning(text),
                Some(Broadcast::Reloading { .. }) => {}
                Some(Broadcast::Resync { .. }) => {
                    let session = self.attached.borrow().session.clone().unwrap_or_default();
                    return Idle::Replaced(session);
                }
                Some(_) => {}
                // The connection closed. The first wait to see it ends, so the idle loop passes and arms
                // the redial (`start_redial`) at once, with no key press; `outage_started` marks the
                // outage as woken, so later waits hold until the redial swaps in a live connection.
                // The wake is `Idle::AskClosed`, which also reports a closed connection. This
                // wait never dials.
                None => {
                    if self.outage_started.get().is_none() {
                        self.outage_started.set(Some(Instant::now()));
                        return Idle::AskClosed;
                    }
                    return std::future::pending().await;
                }
            }
        }
    }
    /// Opens a question the daemon asked on the local ask sink. The answer goes back as `Op::Answer`
    /// once the user gives it.
    fn open_ask(
        &self,
        ask: u64,
        id: String,
        questions: Vec<Question>,
        other_label: String,
        preview: Option<String>,
    ) {
        if let Some(sink) = self.ask_sink.borrow().as_ref() {
            let (reply, answer) = tokio::sync::oneshot::channel();
            if sink
                .send(AskRequest {
                    id,
                    questions,
                    reply,
                    other_label,
                    preview,
                })
                .is_ok()
            {
                let answered = self.answered_tx.clone();
                let (closer, closed) = tokio::sync::oneshot::channel();
                // The picker dropping its reply (an Esc, or another client's answer) also ends this task.
                let waiter = tokio::spawn(async move {
                    tokio::select! {
                        answers = answer => {
                            if let Ok(answers) = answers {
                                let _ = answered.send((ask, answers));
                            }
                        }
                        _ = closed => {}
                    }
                });
                self.open_asks.borrow_mut().insert(ask, (closer, waiter));
            }
        }
    }
    /// Withdraws a question the daemon closed: its picker drops and its waiter ends.
    /// It waits for the waiter to end, so the picker's reply is closed when this returns.
    async fn close_ask(&self, ask: u64) {
        let waiter = self.open_asks.borrow_mut().remove(&ask);
        if let Some((closer, waiter)) = waiter {
            let _ = closer.send(());
            let _ = waiter.await;
        }
    }
    /// Runs or follows a wake turn for `messages`, reporting its events to `on_event` until it ends. A daemon chat follows the turn its daemon started; an outside chat runs the wake locally on its own session.
    pub async fn follow_wake(
        &self,
        messages: Vec<Message>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        if let Turns::Outside(session) = &self.turns {
            // A foreign-turn follow carries no messages; an outside chat runs no wake turn for it.
            if messages.is_empty() {
                return Ok(None);
            }
            let _sending = super::commands::OutsideSend::new(&self.outside_sends);
            let outcome = super::outside::held(session)?.send_messages(messages, cancel, on_event).await;
            self.refresh().await?;
            return outcome;
        }
        self.turn(None, cancel, on_event).await
    }
    /// Runs a turn: `command` is sent first when there is one, and the events are reported until
    /// the turn ends. A follow has no command, since the daemon already started the turn.
    pub(super) async fn turn(
        &self,
        command: Option<RpcCommand>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        let host = self.host()?;
        if command.is_some() {
            self.ensure_attached().await?;
        }
        // The mirror window the turn starts from, so a resync can tell which snapshot messages are new.
        let (base_start, baseline) = {
            let mirror = self.mirror.borrow();
            (mirror.window.first_index, mirror.messages.clone())
        };
        let mut delivered = Delivered::default();
        let mut accepted = std::pin::pin!(async {
            match command {
                Some(command) => self.rpc(command).await.map(drop),
                None => std::future::pending().await,
            }
        });
        let mut answered = false;
        let mut cancelled = false;
        loop {
            tokio::select! {
                reply = &mut accepted, if !answered => {
                    // A refused prompt answers with its error and no turn runs.
                    match reply {
                        Ok(()) => answered = true,
                        Err(error) if connection_cut(&error) => return self.turn_cut(cancel).await,
                        Err(error) => return Err(error),
                    }
                }
                Some((ask, answers)) = async { self.answered_rx.lock().await.recv().await } => {
                    // An answer that met a dead link is lost, and the rejoin reattaches the turn it was for.
                    if let Err(error) = host.call(Op::Answer(commands::answer::AnswerOp { ask, answers, session: None })).await {
                        let error = daemon_down(error);
                        if connection_cut(&error) {
                            return self.turn_cut(cancel).await;
                        }
                        return Err(error);
                    }
                }
                broadcast = self.next_broadcast() => match broadcast {
                    Some(Broadcast::Event(event)) => forward_event(*event, &mut delivered, on_event),
                    Some(Broadcast::Ask {
                        ask,
                        id,
                        questions,
                        other_label,
                        preview,
                    }) => self.open_ask(ask, id, questions, other_label, preview),
                    Some(Broadcast::AskClosed { ask }) => self.close_ask(ask).await,
                    Some(Broadcast::Btw(outcome)) => self.send_btw(outcome),
                    Some(Broadcast::TurnEnded { error, .. }) => return self.finish_turn(error).await,
                    Some(Broadcast::Status { session, status }) => {
                        if self.reset(&session, status.generation) {
                            self.reattach_rejoining(&session).await?;
                        }
                    }
                    Some(Broadcast::Submitted { client_id, message }) => {
                        if let Message::User(user) = *message {
                            self.landed
                                .borrow_mut()
                                .push((client_id, user_text_of(&user.content)));
                        }
                    }
                    Some(Broadcast::Queue { steers, follow_ups }) => {
                        self.send_queue(QueuedMessages { steers, follow_ups });
                    }
                    Some(Broadcast::RefreshBuild) => self.send_build_refresh(),
                    Some(Broadcast::LookChanged) => self.send_look_reload(),
                    Some(Broadcast::Warning(text)) => self.send_warning(text),
                    Some(Broadcast::Resync { .. }) => {
                        let session = self.attached.borrow().session.clone().unwrap_or_default();
                        let running = self.resync(&session).await?;
                        let (messages, window_start) = {
                            let mirror = self.mirror.borrow();
                            (mirror.messages.clone(), mirror.window.first_index)
                        };
                        let replayed = replay_missed(
                            &messages,
                            window_start,
                            base_start,
                            &baseline,
                            &mut delivered,
                            on_event,
                        );
                        // A reply still streaming across the resync may have lost tool-call update events;
                        // its remaining streamed cards would land ahead of the cards its dropped calls draw
                        // at execution, so the execution events draw them all in call order.
                        delivered.updates_cut = delivered.assistant_open;
                        if !replayed {
                            // The snapshot no longer holds the message the screen last drew, so the queued
                            // live events the refreshed mirror holds are all that is left to draw.
                            self.replayed.set(None);
                        }
                        if !running {
                            // A resync can drop the `TurnEnded` that closed this turn. The snapshot the resync
                            // refetched shows how the turn ended: a reply between the turn's prompt and its end that
                            // ends the turn is its outcome and was drawn above; only a snapshot with no such reply, or
                            // one whose replay could not find the message the screen last drew, leaves the outcome
                            // unconfirmed.
                            let base_end = base_start + baseline.len();
                            let new_end = window_start + messages.len();
                            let turn_from = base_end.saturating_sub(window_start).min(messages.len());
                            let reply = replayed
                                .then(|| {
                                    turn_reply(&messages[turn_from..]).or_else(|| {
                                        (new_end < base_end).then(|| turn_reply(&messages)).flatten()
                                    })
                                })
                                .flatten();
                            let error = reply.is_none().then(|| {
                                "the turn ended while the daemon dropped events for this client, so its outcome could not be confirmed".to_owned()
                            });
                            return self.finish_turn(error).await;
                        }
                    }
                    Some(
                        Broadcast::TurnStarted
                        | Broadcast::Chunk(_)
                        | Broadcast::Wake(_)
                        | Broadcast::Reloading { .. },
                    ) => {}
                    None => return self.turn_cut(cancel).await,
                },
                () = cancel.cancelled(), if !cancelled => {
                    // The turn does not stop at once: its running children settle, and the card
                    // that shows them takes its final shape from events that arrive after this.
                    // Read on until the daemon reports the end.
                    cancelled = true;
                    match host.call(Op::Cancel(commands::cancel::Cancel { session: None })).await {
                        Ok(frank_rpc::protocol::ServerMsg::Ok { .. }) => {}
                        // The Esc stays in `cancel` on a dead link: the rejoin sends the cancel once the connection is back.
                        Err(error) => {
                            let error = daemon_down(error);
                            if connection_cut(&error) {
                                return self.turn_cut(cancel).await;
                            }
                            return Ok(None);
                        }
                        Ok(_) => return Ok(None),
                    }
                }
            }
        }
    }
    /// Ends a turn the way a `TurnEnded` does: the mirror is refetched so the cards settle, and the
    /// turn's end is returned. The turn is no longer in flight, so a later idle wait must not follow it.
    async fn finish_turn(&self, error: Option<String>) -> Result<Option<CompactionFailed>> {
        self.joined_mid_turn.set(false);
        self.refresh_settled().await?;
        turn_ended(error)
    }
    /// The connection closed under a turn: the daemon was replaced or stopped. A drained daemon
    /// finishes the turn before it exits, so the refreshed mirror holds its end. A handover cuts the
    /// turn instead and the next daemon resumes it as a new turn, which the rejoin's snapshot marks
    /// for the idle wait to follow. The rejoin says whether the daemon still runs the turn (`Rejoin::running`),
    /// which keeps the turn's streamed calls for the events still to come.
    ///
    /// An Esc pressed during the rejoin, or one whose cancel met the dead link, cancelled `cancel`, which this
    /// turn does not poll while it rejoins. When the daemon still runs the turn, the cancel goes to it now, once,
    /// and the rejoin's notice says so.
    async fn turn_cut(&self, cancel: &CancellationToken) -> Result<Option<CompactionFailed>> {
        self.rejoin().await?;
        if self.joined_mid_turn.get() && cancel.is_cancelled() {
            let reply = self
                .host()?
                .call(Op::Cancel(commands::cancel::Cancel { session: None }))
                .await
                .map_err(daemon_down)?;
            if !matches!(reply, frank_rpc::protocol::ServerMsg::Ok { .. }) {
                return Err(anyhow!("expected an ok reply to the cancel, got {reply:?}"));
            }
            if let Some(rejoin) = self.rejoined.borrow_mut().as_mut() {
                rejoin.stopped = true;
            }
        }
        Ok(None)
    }
}

/// The text a user message reads as, which is what a submission's echo is matched against.
fn user_text_of(content: &frank_types::UserMessageContent) -> String {
    match content {
        frank_types::UserMessageContent::Text(text) => text.clone(),
        frank_types::UserMessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                frank_types::UserContent::Text(text) => Some(text.text.as_str()),
                frank_types::UserContent::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// A turn that ran and ended with a compaction failure: the reply is there, and the row says the
/// summary did not run. Any other error text is the turn's own failure and ends the turn as one.
/// A compaction failure stays `Ok` so the row can name the summary. Any other error text is the
/// turn's own failure, including a steer dropped because the turn never took it, and ends the
/// turn as that error so the chat does not send the queue again.
fn turn_ended(error: Option<String>) -> Result<Option<CompactionFailed>> {
    if let Some(failed) = compaction_failed(&error) {
        return Ok(Some(failed));
    }
    match error {
        Some(text) => Err(anyhow!(text)),
        None => Ok(None),
    }
}

fn compaction_failed(error: &Option<String>) -> Option<CompactionFailed> { error.as_deref().and_then(CompactionFailed::from_error_text) }

/// The level a wire word names. An unknown word keeps the lowest level, which the next refresh overwrites with the daemon's own answer.
fn level_of(word: &str) -> ThinkingLevel { ThinkingLevel::from_name(word).unwrap_or(ThinkingLevel::Off) }
impl ChatInner {
    /// Rebuilds the mirror: from the daemon, or for an outside chat from its in-process session
    /// through the same `mirror` command. A session being replaced is skipped: its replacement
    /// installs its own mirror.
    pub async fn refresh(&self) -> Result<()> {
        let Turns::Outside(session) = &self.turns else { return self.refresh_from_daemon().await };
        let Ok(held) = session.try_borrow() else { return Ok(()) };
        let value = held.read(self.mirror_command()).await?;
        self.install_mirror(value)
    }
    pub fn outside_session_id(&self) -> Option<String> { match &self.turns { Turns::Outside(s) => s.try_borrow().ok().and_then(|held| held.session_id()), Turns::Daemon => None } }
}
