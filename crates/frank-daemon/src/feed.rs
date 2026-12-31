//! The panel feed: the one `frank.panel/1` document the daemon publishes to subscribed panel
//! processes.
//!
//! The document is built only through [`frank_runtime::panel::snapshot`], from the same
//! [`PanelInputs`] the chat mode fills, so every section the snapshot produces reaches the panel.
//! What the chat mode takes from its own `Chat` and scene state, the daemon takes from the registry
//! (session identity, model, window, job registry) and from the `AgentEvent` stream every session
//! already broadcasts ([`Fold`]).
//!
//! The document is built on the `frank-panel-writer` thread, not the serve loop ([`publish`]).
//!
//! Source: old Frank `crates/frank_daemon/src/navigator.rs` (57 lines) and the row folding in
//! `crates/frank_daemon/src/ps.rs` (360), reshaped onto the `frank.panel/1` document. The event fold
//! follows the chat mode's own fold in `crates/frank-chat-state/src/state/panel.rs`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use frank_archive::metrics::failures;
use frank_lanes::children::ChildResult;
use frank_runtime::loaded::{Host, LoadedCache};
use frank_runtime::panel::{
    LiveDecode, PanelInputs, PanelSession, PhaseInputs, ReplyEnd, ReplyFacts, Rosters, phase,
    seeded_end, snapshot,
};
use frank_runtime::runtime::{Chat, completed_reply};
use frank_tool_api::todo::TodoPhase;
use frank_settings::Settings;
use frank_settings::build::BuildSettings;
use frank_settings::inbox::InboxSettings;
use frank_settings::msg::MsgSettings;
use frank_settings::remote::{LOCAL, Machine, MachinesSettings, is_this_machine};
use frank_update::build_cmd::RemotePlan;
use frank_tools::jobs::class as job_class;
use frank_tools::jobs::{JobSummary, job_views};
use frank_tools_lanes::tools::task::panel::{agent_rows, subagent_views};
use frank_tools::todo::phase_views;
use frank_rpc::protocol::ServerMsg;
use frank_types::LaneState;
use frank_types::loader::LoadedManifest;
use frank_types::now_ms;
use frank_panel_wire::model_with_thinking;
use frank_panel_wire::{
    ActivityKind, ActivityView, AgentInfo, AgentOrigin, AgentRequest, BuildTicket, Change, CompactionInfo,
    DeviceInfo, LandHead, LaneActivity,
    DeviceTransport, IrcMessage, LaneInfo, MachineInfo, PanelPatch, PanelState, PlanLimit,
    PlanWindow, QueueItemView, ReplyLine, RequestFailure, RetryInfo, SessionMarks, SessionPhase, SessionRowView,
    SubagentState, TokenUsage,
};
use frank_types::{AgentEvent, AssistantMessageEvent, Message};
use tokio::sync::{mpsc, watch};

use crate::build_slots;
use crate::inbox::replies::Replies;
use crate::panel_reads::GateLock;
use crate::registry::{Registry, Role, subscriber_channel};

mod discover;
pub mod fleet;
mod projects;
mod publish;

/// The lanes section's rows without their transcript paths. `lane_agent` copies each lane's path onto its
/// `agents` row, which `roster` and the chat's lane open read, so the lanes row sends the path once.
/// An ended lane also drops its last tool call: it is nearly always the final `yield` with the whole
/// report in its arguments, and the Agents rows draw a settled lane from its report, error or action.
fn without_transcripts(lanes: Vec<LaneInfo>) -> Vec<LaneInfo> {
    lanes
        .into_iter()
        .map(|mut lane| {
            lane.transcript = None;
            if lane.state.is_settled() {
                lane.last_tool = None;
            }
            lane
        })
        .collect()
}

/// Whether a revive has started, by the rule the daemon's successor map reads: it is running or left a transcript.
pub(crate) fn revive_started(row: &frank_rpc::protocol::LaneRow) -> bool {
    row.state == LaneState::Running || row.transcript.is_some()
}

/// One live lane's request progress as the panel carries it: the class, owner and next action
/// for the request this lane belongs to. Every field is optional: a lane the archive has no
/// grouped request for, or a status view that has not landed owner/next-action yet, carries
/// `None` and the wire field is skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaneProgress {
    pub lane: String,
    pub class: Option<String>,
    pub owner: Option<String>,
    pub next_action: Option<String>,
}

/// The daemon's lane roster as the panel's lanes. The state is the wire's own [`LaneState`], so a
/// budget-stopped lane reaches the panel as budget and a word this build does not know reads as
/// `unknown` rather than as settled. The column draws a lane's tokens, price, failure and report
/// from these lanes. A settled lane's report is a head of at most `settled_report_bytes`; the lane
/// row keeps the full text for `frank lane show`.
/// A row with `listed` false is past `lanes.keepSettled`, so the panel leaves it out.
/// `request_progress` is `lanes.requestProgress`: when it is off no lane carries its open request.
/// `lane_progress` carries each lane's request class, owner and next action when the status
/// derivation has them; it is not gated by `request_progress`, which gates only the open request.
pub fn lane_infos(
    rows: &[frank_rpc::protocol::LaneRow],
    settled_report_bytes: usize,
    excerpt_chars: usize,
    request_progress: bool,
    lane_progress: &[LaneProgress],
) -> Vec<LaneInfo> {
    let now = now_ms();
    rows.iter()
        .filter(|row| row.listed)
        .map(|row| {
            let lane_request = lane_progress.iter().find(|request| request.lane == row.lane);
            LaneInfo {
            id: row.lane.clone(),
            label: row.label.clone(),
            display_name: Some(row.label.clone().unwrap_or_else(|| row.lane.clone())),
            failed: row.state == LaneState::Failed && row.error.is_some(),
            // A local row's is set by `LaneRuntime::panel_lanes` from the ledgers; a peer row carries its daemon's (`LaneRow::delivered`).
            delivered: row.delivered,
            playbook: row.playbook.clone(),
            parent: row.parent.clone(),
            // A peer row (`<machine>/<id>`) was judged on its own machine, where its transcript is known; a local
            // revive is judged here, so a revive that never ran and left no transcript does not replace its lane.
            revived_from: row
                .revived_from
                .clone()
                .filter(|_| row.lane.contains('/') || revive_started(row)),
            depth: row.depth,
            seat: row.seat.clone(), tier: row.tier,
            model: row.model.clone(),
            thinking: row.thinking.clone(),
            step: row.step,
            state: row.state,
            cost_micros: row.cost_micros,
            tokens: row.tokens,
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            cached_tokens: row.cached_tokens,
            started_ms: row.start.map(|secs| secs.saturating_mul(1000)),
            settled_ms: row
                .settled_at
                .filter(|_| row.state.is_settled())
                .map(|secs| secs.saturating_mul(1000)),
            last_activity_ms: [row.last_event_at, row.last_chunk_at, row.inflight_since]
                .into_iter()
                .flatten()
                .max(),
            // [`OutputRates`] sets it from the counts the feed has seen.
            output_per_sec: None,
            action: row.action.clone(),
            last_tool: row.last_tool.clone(),
            activity: row.activity.clone(),
            wait_reason: row.wait_reason.clone(),
            stalled: row.stalled,
            error: row.error.clone(),
            report: document_report(row.state, row.report.as_deref(), settled_report_bytes),
            revivable: row.revivable,
            transcript: row.transcript.clone(),
            streaming: row.streaming.clone(),
            live_reply_tail: row
                .streaming
                .as_deref()
                .and_then(|text| reply_tail(text, excerpt_chars)),
            // [`FeedStream`] sets it for a subscriber that asked for it.
            reply_rows: None,
            host: row.host.clone(),
            project: row.project.clone(),
            session_cwd: row.session_cwd.clone(),
            session: row.session.clone(),
            request: row
                .inflight_since
                .filter(|_| request_progress)
                .map(|since| AgentRequest {
                    waiting_ms: now.saturating_sub(since),
                    bytes_out: row.inflight_bytes_out.unwrap_or(0),
                    bytes_in: row.inflight_bytes_in.unwrap_or(0),
                }),
            class: lane_request
                .and_then(|request| request.class.clone())
                .filter(|class| !class.is_empty()),
            owner: lane_request
                .and_then(|request| request.owner.clone())
                .filter(|owner| !owner.is_empty()),
            next_action: lane_request
                .and_then(|request| request.next_action.clone())
                .filter(|next_action| !next_action.is_empty()),
            cpu: row.cpu.map(|cpu| cpu.round() as u32),
            rss: row.rss,
            branch: row.branch.clone().filter(|branch| !branch.is_empty()),
            head: row.head.clone().filter(|head| !head.is_empty()),
            }
        })
        .collect()
}

/// The last `chars` characters of `text`'s last non-empty line, trimmed; `None` when there is none.
fn reply_tail(text: &str, chars: usize) -> Option<String> {
    let line = text.lines().rev().map(str::trim).find(|line| !line.is_empty())?;
    last_chars(line, chars).map(str::to_owned)
}

/// The last `chars` characters of `text`, the whole of a shorter one; `None` when `chars` is 0.
fn last_chars(text: &str, chars: usize) -> Option<&str> {
    let skipped = chars.checked_sub(1)?;
    let start = text.char_indices().rev().nth(skipped).map_or(0, |(at, _)| at);
    Some(&text[start..])
}

/// The end of a streaming reply for a client that draws its last rows as markdown: the last `chars` characters of
/// `text` without its trailing whitespace, `None` when `chars` is 0. When the cut leaves a code block open, the line
/// that opened it goes back in front, so the rest still reads as code and the closing fence opens no block of its
/// own. A cut inside a fence line moves to the next line, unless there is none. A cut inside any other line keeps the
/// rest of that line, which can be all there is to draw.
fn reply_end(text: &str, chars: usize) -> Option<String> {
    let text = text.trim_end();
    let mut cut = text.len() - last_chars(text, chars)?.len();
    let mut fence: Option<Fence> = None;
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        if start >= cut {
            break;
        }
        let end = start + line.len();
        // A line with fewer `>` markers than the block's own is out of the quote, which ends the block.
        let open = fence.filter(|fence| unquoted(line, fence.depth).0 == fence.depth);
        let after = match open {
            Some(fence) => (!fence.closed_by(line)).then_some(fence),
            None => Fence::opened_by(line),
        };
        if end > cut {
            // What is left of the line can read as a fence too, as the end of "open it with ```" does.
            let fences = after != open || Fence::opened_by(&text[cut..end]).is_some();
            if !fences || end == text.len() {
                fence = open;
                break;
            }
            cut = end;
        }
        fence = after;
        start = end;
    }
    let tail = &text[cut..];
    let Some(fence) = fence else {
        return Some(tail.to_owned());
    };
    // A line cut inside a quote lost its markers, and a line without them ends the quote's block.
    let quote = "> ".repeat(if start < cut { fence.depth } else { 0 });
    Some(format!("{}{quote}{tail}", fence.line))
}

/// A code block a line of a reply opened, as the chat's markdown reads fences (`parse_blocks` in frank-tui).
#[derive(Clone, Copy, PartialEq)]
struct Fence<'a> {
    /// The line that opened it, line end included.
    line: &'a str,
    /// The `>` markers before it.
    depth: usize,
    mark: char,
    run: usize,
}

impl<'a> Fence<'a> {
    /// The block `line` opens: its first text is a run of three or more backticks or tildes, which can follow quote
    /// markers and a list item's marker.
    fn opened_by(line: &'a str) -> Option<Self> {
        let (depth, rest) = unquoted(line, usize::MAX);
        let rest = rest.trim();
        let item = rest
            .split_once(' ')
            .filter(|(marker, _)| is_item_marker(marker))
            .map(|(_, text)| text.trim_start());
        let text = item.unwrap_or(rest);
        let mark = text.chars().next().filter(|mark| matches!(mark, '`' | '~'))?;
        let info = text.trim_start_matches(mark);
        let run = text.len() - info.len();
        // A backtick after the run makes the line inline code, and an item with more than a language after the run
        // talks about a fence.
        let prose = (mark == '`' && info.contains('`'))
            || (item.is_some() && info.trim().contains(char::is_whitespace));
        (run >= 3 && !prose).then_some(Self { line, depth, mark, run })
    }

    /// Whether `line` closes the block: a run of the same mark at least as long, and nothing after it.
    fn closed_by(&self, line: &str) -> bool {
        let rest = unquoted(line, self.depth).1.trim();
        rest.len() >= self.run && rest.trim_start_matches(self.mark).is_empty()
    }
}

/// How many `>` markers `line` starts with, counting at most `max`, and its text after them.
fn unquoted(line: &str, max: usize) -> (usize, &str) {
    let mut rest = line;
    let mut depth = 0;
    while depth < max
        && let Some(inner) = rest.trim_start_matches(' ').strip_prefix('>')
    {
        rest = inner;
        depth += 1;
    }
    (depth, rest)
}

/// Whether `text` is a list item's marker: a bullet, or a number with `.` or `)`.
fn is_item_marker(text: &str) -> bool {
    matches!(text, "-" | "*" | "+")
        || text
            .strip_suffix(['.', ')'])
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
}

/// How far back a lane's output rate looks, and how long after its last counted output a lane still
/// shows one.
const RATE_WINDOW_MS: u64 = 60_000;

/// A lane's output token count as it stood at one moment.
#[derive(Debug, Clone, Copy)]
struct Mark {
    at_ms: u64,
    count: u64,
}

/// What the feed knows about one running lane's output.
#[derive(Debug)]
enum LaneRate {
    /// Output was already counted when the feed first saw the lane, so the reply counted next began
    /// at an unknown time. Its rise gives the first mark and no rate.
    Unanchored { count: u64 },
    /// Counts at known moments, oldest first and never empty, and the rate worked out when the last
    /// one was added.
    Marked {
        marks: VecDeque<Mark>,
        rate: Option<u32>,
    },
}

impl LaneRate {
    /// The state for a lane seen for the first time, or `None` while there is nothing to measure from.
    fn first(output: Option<u64>, started_ms: Option<u64>) -> Option<Self> {
        match (output, started_ms) {
            (None | Some(0), Some(at_ms)) => Some(Self::Marked {
                marks: VecDeque::from([Mark { at_ms, count: 0 }]),
                rate: None,
            }),
            (Some(count), _) => Some(Self::Unanchored { count }),
            (None, None) => None,
        }
    }

    /// Take the lane's output count at `now_ms`. The rate changes only when the count rises, so it
    /// does not change the document on every tick.
    fn count(&mut self, output: u64, now_ms: u64) {
        let mark = Mark {
            at_ms: now_ms,
            count: output,
        };
        match self {
            Self::Unanchored { count } if output > *count => {
                *self = Self::Marked {
                    marks: VecDeque::from([mark]),
                    rate: None,
                };
            }
            Self::Unanchored { count } => *count = output,
            Self::Marked { marks, rate } => {
                let Some(last) = marks.back().map(|last| last.count) else {
                    return;
                };
                if output < last {
                    *self = Self::Unanchored { count: output };
                } else if output > last {
                    marks.push_back(mark);
                    // The base is the newest mark a whole window before this one, else the oldest.
                    let base = marks
                        .iter()
                        .rposition(|base| now_ms.saturating_sub(base.at_ms) >= RATE_WINDOW_MS)
                        .unwrap_or(0);
                    marks.drain(..base);
                    *rate = marks.front().and_then(|base| {
                        let elapsed = now_ms.saturating_sub(base.at_ms);
                        let tokens = output.saturating_sub(base.count).saturating_mul(1000);
                        let rounded = tokens.saturating_add(elapsed / 2).checked_div(elapsed)?;
                        Some(u32::try_from(rounded).unwrap_or(u32::MAX))
                    });
                }
            }
        }
    }

    /// The rate to show at `now_ms`: none once the last counted output is older than the window.
    fn per_sec(&self, now_ms: u64) -> Option<u32> {
        match self {
            Self::Unanchored { .. } => None,
            Self::Marked { marks, rate } => marks
                .back()
                .filter(|last| now_ms.saturating_sub(last.at_ms) <= RATE_WINDOW_MS)
                .and(*rate),
        }
    }
}

/// Each running lane's recent output rate, by lane id.
#[derive(Debug, Default)]
struct OutputRates {
    lanes: HashMap<String, LaneRate>,
}

impl OutputRates {
    /// Set each running lane's `output_per_sec` as of `now_ms`, and forget the lanes that are gone
    /// or no longer run.
    fn apply(&mut self, lanes: &mut [LaneInfo], now_ms: u64) {
        {
            let running: HashSet<&str> = lanes
                .iter()
                .filter(|lane| lane.state == LaneState::Running)
                .map(|lane| lane.id.as_str())
                .collect();
            self.lanes.retain(|id, _| running.contains(id.as_str()));
        }
        for lane in lanes {
            if lane.state != LaneState::Running {
                lane.output_per_sec = None;
                continue;
            }
            if let Some(held) = self.lanes.get_mut(&lane.id) {
                if let Some(output) = lane.output_tokens {
                    held.count(output, now_ms);
                }
                lane.output_per_sec = held.per_sec(now_ms);
            } else {
                lane.output_per_sec = None;
                if let Some(first) = LaneRate::first(lane.output_tokens, lane.started_ms) {
                    self.lanes.insert(lane.id.clone(), first);
                }
            }
        }
    }
}

/// The report text the panel document carries. A lane that has not settled keeps what it has. A
/// settled lane keeps a head of at most `cap` bytes, cut on a char boundary. `0` keeps none.
fn document_report(state: LaneState, report: Option<&str>, cap: usize) -> Option<String> {
    let text = report?;
    if !state.is_settled() {
        return Some(text.to_owned());
    }
    if cap == 0 || text.is_empty() {
        return None;
    }
    if text.len() <= cap {
        return Some(text.to_owned());
    }
    let mut end = cap;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (end > 0).then(|| text[..end].to_owned())
}

/// A daemon lane as an agent row, for a lane no `task` child runs on: a `frank lane spawn` lane
/// has no parent session, so its row has no parent either.
fn lane_agent(lane: &LaneInfo, glyph: String) -> AgentInfo {
    AgentInfo {
        id: lane.id.clone(),
        label: lane.label.clone(),
        role: lane.seat.clone(),
        state: match lane.state {
            LaneState::Completed => SubagentState::Completed,
            LaneState::Failed => SubagentState::Failed,
            LaneState::Cancelled => SubagentState::Cancelled,
            // A spent budget stopped the lane short of its assignment, so the panel shows it as
            // failed, the way it shows a `task` child that ended on one.
            LaneState::Budget => SubagentState::Failed,
            LaneState::Running | LaneState::Unknown => SubagentState::Running,
        },
        model: lane.model.as_deref().map(|model| {
            model_with_thinking(model, lane.thinking.as_deref())
        }),
        parent: lane.parent.clone(),
        transcript: lane.transcript.clone(),
        origin: AgentOrigin::Lane,
        lane: Some(lane.id.clone()),
        last_event: lane.last_tool.as_ref().map(|tool| tool.name.clone()),
        // An ended lane's last tool call is nearly always its final `yield` holding the whole report;
        // its Agents row draws the action or error, not the tool, and `last_event` keeps the name.
        last_tool: lane.last_tool.clone().filter(|_| !lane.state.is_settled()),
        activity: lane.activity.clone(),
        duration_ms: lane
            .settled_ms
            .zip(lane.started_ms)
            .map(|(end, start)| end.saturating_sub(start)),
        loaded: None,
        host: lane.host.clone(),
        glyph,
        request: lane.request.clone(),
        class: lane.class.clone(),
        owner: lane.owner.clone(),
        next_action: lane.next_action.clone(),
        session: lane.session.clone(),
    }
}

/// The text streamed so far in the turn that runs now, and the time since its first content.
#[derive(Debug, Clone, Copy)]
pub struct Live {
    pub chars: u64,
    pub elapsed_ms: u64,
}

/// The facts the registry holds about a session: everything its events cannot carry.
#[derive(Debug, Clone, Default)]
pub struct Identity {
    pub id: Option<String>,
    pub name: Option<String>,
    /// Turns the registry has run for the session, which its events do not carry.
    pub turns: u64,
    pub queued: usize,
    /// The chat holds a steering or follow-up message that no turn has taken yet.
    pub messages_queued: bool,
    pub model_id: String,
    pub provider: Option<String>,
    pub thinking_level: Option<String>,
    pub window_tokens: Option<u64>,
    /// The registry says a turn runs. A turn whose assistant reply ended in a tool call has no
    /// open reply in the events, so this is what keeps the phase off `idle` while the tool runs.
    pub running: bool,
    /// A tool call in this session waits on an approval verdict.
    pub awaiting_approval: bool,
    /// An `ask` question in this session waits for the client's answer.
    pub waiting_on_ask: bool,
    pub jobs: Vec<JobSummary>,
}

/// One session's running state, folded from the events that session broadcasts.
///
/// The chat mode folds the same events for the in-terminal panel. The daemon has no scene, so the
/// fold lives here and holds only what the document shows.
#[derive(Debug, Default)]
pub struct Fold {
    started_at_ms: Option<u64>,
    last_event_ms: Option<u64>,
    last_reply: Option<ReplyFacts>,
    rosters: Rosters,
    busy: Option<Instant>,
    reply_open: bool,
    last_end: Option<ReplyEnd>,
    first_content: Option<Instant>,
    streamed_chars: u64,
    marks: SessionMarks,
}

/// The reply a fold had open, kept across the reseed that replaces a fold a gap dropped.
#[derive(Debug, Clone, Copy)]
struct ReplyInFlight {
    first_content: Option<Instant>,
    streamed_chars: u64,
}

impl Fold {
    /// Fold one event. Every event stamps the session's last activity, as the chat mode does.
    pub fn apply(&mut self, event: &AgentEvent) {
        self.last_event_ms = Some(now_ms());
        self.marks.apply(event);
        match event {
            AgentEvent::Call { call } => {
                if completed_reply(call) {
                    self.last_reply = Some(ReplyFacts {
                        usage: call.usage.clone(),
                        timing: call.timing,
                    });
                }
            }
            AgentEvent::MessageStart {
                message: Message::User(_) | Message::Custom(_),
            } => {
                self.started_at_ms = Some(now_ms());
                self.busy = Some(Instant::now());
                self.first_content = None;
                self.streamed_chars = 0;
                self.last_end = None;
            }
            AgentEvent::MessageStart {
                message: Message::Assistant(_),
            } => {
                self.reply_open = true;
                self.first_content = None;
                self.streamed_chars = 0;
            }
            AgentEvent::MessageUpdate { event } => {
                let chars = match event {
                    AssistantMessageEvent::TextDelta { delta, .. }
                    | AssistantMessageEvent::ThinkingDelta { delta, .. } => delta.chars().count(),
                    _ => 0,
                };
                if chars > 0 {
                    self.first_content.get_or_insert_with(Instant::now);
                    self.streamed_chars += chars as u64;
                }
            }
            AgentEvent::MessageEnd {
                message: Message::Assistant(reply),
            } => {
                self.reply_open = false;
                self.first_content = None;
                self.busy = None;
                self.last_end = Some(ReplyEnd::of(reply.stop_reason));
            }
            AgentEvent::ToolExecutionUpdate {
                tool_name, details, ..
            } => self.rosters.record(tool_name, false, details.as_ref()),
            AgentEvent::ToolExecutionEnd {
                tool_name, result, ..
            } => self
                .rosters
                .record(tool_name, result.is_error, result.details.as_ref()),
            _ => {}
        }
    }

    /// The turn ended. Its last events may never have included an assistant `MessageEnd`, so the
    /// busy mark a seeded running turn set is cleared here rather than waiting for one.
    pub fn turn_ended(&mut self) {
        self.reply_open = false;
        self.first_content = None;
        self.busy = None;
    }

    /// The reply this fold has open, if any, for a gap to carry past the reseed that follows it.
    fn reply_in_flight(&self) -> Option<ReplyInFlight> {
        self.reply_open.then_some(ReplyInFlight {
            first_content: self.first_content,
            streamed_chars: self.streamed_chars,
        })
    }

    /// Put back the reply a gap carried, so the reseeded fold still shows it open and keeps its count.
    fn resume_reply(&mut self, reply: ReplyInFlight) {
        self.reply_open = true;
        self.first_content = reply.first_content;
        self.streamed_chars = reply.streamed_chars;
    }

    /// Keep what a session's transcript already carries: the tool rosters its results commit, and
    /// its last completed reply. A panel that attaches after a turn, or a daemon that restarted,
    /// then shows the same rosters a chat does, because the chat seeds itself from the same
    /// transcript. A child the transcript left `running` is settled from the ledger beside
    /// `session_file`. A turn that is running when the panel joins is busy from now on, so its
    /// live counter shows, though the characters it streamed before the join are not counted.
    pub fn seed(&mut self, messages: &[Message], session_file: Option<&Path>, running: bool) {
        if running {
            self.busy = Some(Instant::now());
        }
        self.rosters.seed(messages, session_file);
        self.last_end = seeded_end(messages);
        self.last_reply = messages.iter().rev().find_map(|message| match message {
            // The transcript keeps the reply's usage but not its call timings, so a seeded reply
            // shows its tokens and context and no speed, rather than a made-up rate.
            Message::Assistant(reply) => Some(ReplyFacts {
                usage: reply.usage.clone(),
                timing: frank_types::Timing::default(),
            }),
            _ => None,
        });
    }

    /// The session's facts for one document, beside what the registry holds.
    pub fn facts(
        &self,
        identity: Identity,
        lanes: Vec<LaneInfo>,
        chars_per_token: u64,
        replies: Vec<ReplyLine>,
    ) -> SessionFacts {
        let phase = self.phase(&identity);
        SessionFacts {
            id: identity.id,
            name: identity.name,
            turn: identity.turns,
            queued: identity.queued,
            phase,
            started_at_ms: self.started_at_ms,
            last_event_ms: self.last_event_ms,
            live: self.live(),
            model_id: identity.model_id,
            provider: identity.provider,
            thinking_level: identity.thinking_level,
            window_tokens: identity.window_tokens,
            last_reply: self.last_reply.as_ref().map(copy_reply),
            retry: self.marks.retry.clone(),
            compaction: self.marks.compaction.clone(),
            todos: self.rosters.todos.clone(),
            asks: Vec::new(),
            jobs: identity.jobs,
            subagents: self.rosters.subagents.clone(),
            lanes,
            chars_per_token,
            devices: Vec::new(),
            machine: None,
            replies,
        }
    }

    fn phase(&self, identity: &Identity) -> SessionPhase {
        phase(PhaseInputs {
            active: self.busy.is_some() || identity.running,
            awaiting_approval: identity.awaiting_approval,
            waiting_on_ask: identity.waiting_on_ask,
            reply_open: self.reply_open,
            queued: identity.queued > 0 || identity.messages_queued,
            last_end: self.last_end,
        })
    }

    fn live(&self) -> Option<Live> {
        let first = self.first_content?;
        self.busy.map(|_| Live {
            chars: self.streamed_chars,
            elapsed_ms: first.elapsed().as_millis() as u64,
        })
    }

    pub fn subagents(&self) -> &[ChildResult] {
        &self.rosters.subagents
    }
}

/// What the feed knows about one session when it takes a document.
#[derive(Debug)]
pub struct SessionFacts {
    pub id: Option<String>,
    pub name: Option<String>,
    pub turn: u64,
    pub queued: usize,
    pub phase: SessionPhase,
    pub started_at_ms: Option<u64>,
    pub last_event_ms: Option<u64>,
    pub live: Option<Live>,
    pub model_id: String,
    pub provider: Option<String>,
    pub thinking_level: Option<String>,
    pub window_tokens: Option<u64>,
    pub last_reply: Option<ReplyFacts>,
    pub retry: Option<RetryInfo>,
    pub compaction: Option<CompactionInfo>,
    pub todos: Vec<TodoPhase>,
    /// The live asks of the focused root chat, as the panel document carries them; empty for none.
    pub asks: Vec<frank_panel_wire::AskRowView>,
    pub jobs: Vec<JobSummary>,
    pub subagents: Vec<ChildResult>,
    pub lanes: Vec<LaneInfo>,
    /// Characters per token of the live speed estimate: the `[compaction] charsPerToken` setting.
    pub chars_per_token: u64,
    /// One entry per machine the Devices tab draws.
    pub devices: Vec<DeviceInfo>,
    pub machine: Option<MachineInfo>,
    /// The root chat's replies the Inbox tab's Replies folder lists, newest first.
    pub replies: Vec<ReplyLine>,
}

/// The ids of every session the daemon holds that is not unloaded, of any project: a claim by one stays open.
fn live_sessions(sessions: &[SessionRowView]) -> Vec<String> {
    sessions
        .iter()
        .filter(|row| row.state != SessionPhase::Unloaded)
        .map(|row| row.id.clone())
        .collect()
}

/// Build the panel document for one session. The queue is `waiting`, from [`crate::feed_queue::waiting_items`]. The
/// sections that read the chat's own state (settings, usage, detail, models, providers, extensions,
/// rules) are left empty: only the in-terminal panel fills them. `sessions` is the daemon's held set,
/// not the chat's.
pub fn document(
    facts: &SessionFacts,
    agents: &[AgentInfo],
    sessions: &[SessionRowView],
    waiting: Vec<QueueItemView>,
    excerpt_chars: usize,
) -> PanelState {
    let session = PanelSession {
        phase: facts.phase,
        turn: facts.turn,
        queued: facts.queued,
        started_at_ms: facts.started_at_ms,
        live: facts.live.map(|live| LiveDecode {
            chars: live.chars,
            elapsed_ms: live.elapsed_ms,
        }),
        retry: facts.retry.clone(),
        compaction: facts.compaction.clone(),
    };
    let todos = phase_views(&facts.todos);
    let asks = &facts.asks;
    let jobs = job_views(&facts.jobs);
    let subagents = subagent_views(&facts.subagents);
    let live_sessions = live_sessions(sessions);
    let inputs = PanelInputs {
        protocol: format!("frank-rpc/{}", frank_rpc::protocol::PROTOCOL_VERSION),
        session_id: facts.id.clone(),
        session_name: facts.name.clone(),
        session,
        last_event_ms: facts.last_event_ms,
        model_id: facts.model_id.clone(),
        provider: facts.provider.clone(),
        thinking_level: facts.thinking_level.clone(),
        window_tokens: facts.window_tokens,
        chars_per_token: facts.chars_per_token,
        last_reply: facts.last_reply.as_ref().map(copy_reply),
        todos: &todos,
        asks,
        jobs: &jobs,
        sessions: &[],
        steering: &[],
        follow_up: &[],
        sessions_shown: 0,
        subagents: &subagents,
        settings: None,
        extensions: None,
        rules: None,
        usage: None,
        detail: None,
        usage_rows: 0,
        providers: None,
        catalog: &[],
        roles: &[],
        files: &[],
        default_model: None,
        models_show_usage: false,
        lanes: &facts.lanes,
        live_sessions: &live_sessions,
        devices: &facts.devices,
        agents,
    };
    let mut state = snapshot(&inputs);
    state.lanes = state.lanes.map(without_transcripts);
    state.queue = (!waiting.is_empty()).then_some(waiting);
    state.inbox = crate::inbox::panel_view(
        frank_lanes::inbox::shared(),
        &facts.lanes,
        excerpt_chars,
        facts.replies.clone(),
    );
    state.machine = facts.machine.clone();
    state.asks = (!facts.asks.is_empty()).then(|| facts.asks.clone());
    state.sessions = (!sessions.is_empty()).then(|| sessions.to_vec());
    state
}

/// The built-in `msg` settings, for a feed built without settings (the shipped `settings-defaults.toml`).
fn builtin_msg() -> MsgSettings {
    let defaults = frank_settings::defaults().expect("the built-in settings parse");
    defaults["msg"]
        .clone()
        .try_into()
        .expect("the built-in msg settings parse")
}

fn copy_reply(facts: &ReplyFacts) -> ReplyFacts {
    ReplyFacts {
        usage: facts.usage.clone(),
        timing: facts.timing,
    }
}

/// The latest panel document, shared with every subscriber. A watch slot holds one value, so a
/// subscriber that reads slowly finds the newest document when it next reads and no older one
/// waits behind it.
pub type Published = watch::Sender<Option<Arc<PanelState>>>;

/// One subscriber's view of the feed: the documents [`Published`] holds, handed to its connection
/// as wire messages.
///
/// A subscriber that takes patches is sent the first document whole and then, for each newer one,
/// the sections and rows that differ from the document it was last sent, so an idle daemon whose
/// only change is the machine's CPU reading sends a few hundred bytes. One that also takes inbox
/// rows is sent an inbox change as its changed rows, not the whole section. Any other subscriber is sent
/// every document whole. Either way a subscriber that stops reading holds back nothing but the one
/// document it was last sent: the connection task is the only thing that reads the slot, and it
/// reads only when it can write.
///
/// A subscriber that names the lanes it views is sent `streaming` for those lanes only, and `reply_rows` for
/// the others when it asked for them.
pub struct FeedStream {
    latest: watch::Receiver<Option<Arc<PanelState>>>,
    /// The patches every subscriber shares, so a patch is computed once for the windows that want the same one.
    shared: Arc<PatchShared>,
    /// The document last sent, kept only while the subscriber takes patches.
    sent: Option<Arc<PanelState>>,
    patches: bool,
    /// A patch carries an inbox change as rows.
    inbox_rows: bool,
    /// The lanes whose `streaming` text is sent; `None` sends every lane's.
    viewed: Option<BTreeSet<String>>,
    /// How many characters of the end of its text a lane left out of `viewed` carries as `reply_rows`; 0 is none.
    reply_chars: usize,
    /// The document held when the stream was made has been looked at, so the next look waits for a
    /// publish.
    primed: bool,
    /// Decremented when this stream drops, so the device poll stops walking once the subscriber is gone.
    process_list: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

/// What a feed stream hands its connection: the whole document as a message, or a patch that the
/// windows holding the same one share, and whose wire line is serialized once.
pub enum Pushed {
    Message(ServerMsg),
    Patch(Arc<SharedPatch>),
}

/// How many patches [`PatchShared`] keeps. A window reads the newest document within a publish or two, so a
/// patch from an older pair is dropped to make room.
const SHARED_PATCH_SLOTS: usize = 8;

/// One patch from a last-sent document to a newer one, for the subscribers with the same `inbox_rows`,
/// `viewed` and `reply_chars`. The entry holds both documents, so their addresses cannot be reused while it is kept.
pub struct SharedPatch {
    sent: Arc<PanelState>,
    document: Arc<PanelState>,
    inbox_rows: bool,
    viewed: Option<BTreeSet<String>>,
    reply_chars: usize,
    /// The patch has nothing to send.
    empty: bool,
    message: ServerMsg,
    line: std::sync::OnceLock<Arc<String>>,
}

impl SharedPatch {
    /// The `feed_patch` message this patch is sent as.
    pub fn message(&self) -> &ServerMsg {
        &self.message
    }

    /// The message's wire line, serialized on first use and then shared.
    pub fn line(&self) -> Result<Arc<String>, serde_json::Error> {
        if let Some(line) = self.line.get() {
            return Ok(Arc::clone(line));
        }
        let line = Arc::new(frank_rpc::jsonl::to_line(&self.message)?);
        Ok(Arc::clone(self.line.get_or_init(|| line)))
    }

    fn matches(
        &self,
        sent: &Arc<PanelState>,
        document: &Arc<PanelState>,
        inbox_rows: bool,
        viewed: Option<&BTreeSet<String>>,
        reply_chars: usize,
    ) -> bool {
        Arc::ptr_eq(&self.sent, sent)
            && Arc::ptr_eq(&self.document, document)
            && self.inbox_rows == inbox_rows
            && self.viewed.as_ref() == viewed
            && self.reply_chars == reply_chars
    }
}

/// The patches the subscribers share: a bounded FIFO of [`SharedPatch`] keyed by the two documents and the
/// subscriber's settings. [`PanelPatch`]'s `between` is a pure function of the two documents and `inbox_rows`,
/// and [`leave_out_unviewed`] of the patch, `sent`, `viewed` and `reply_chars`, so windows with the same key get
/// the same bytes.
pub struct PatchShared {
    entries: Mutex<VecDeque<Arc<SharedPatch>>>,
}

impl PatchShared {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(VecDeque::new()),
        }
    }

    /// Drops every kept patch, and with it the documents they hold, so the cache keeps nothing once no
    /// subscriber is left to read it.
    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// The patch from `sent` to `document` for a subscriber with these settings. It is computed on the first
    /// window that asks and read by every later one with the same key.
    fn patch_for(
        &self,
        sent: &Arc<PanelState>,
        document: &Arc<PanelState>,
        inbox_rows: bool,
        viewed: Option<&BTreeSet<String>>,
        reply_chars: usize,
    ) -> Arc<SharedPatch> {
        let found = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|entry| entry.matches(sent, document, inbox_rows, viewed, reply_chars))
            .cloned();
        if let Some(entry) = found {
            return entry;
        }
        let mut patch = PanelPatch::between(sent, document, inbox_rows);
        if let Some(viewed) = viewed {
            leave_out_unviewed(&mut patch, sent, viewed, reply_chars);
        }
        let entry = Arc::new(SharedPatch {
            sent: Arc::clone(sent),
            document: Arc::clone(document),
            inbox_rows,
            viewed: viewed.cloned(),
            reply_chars,
            empty: patch.is_empty(),
            message: ServerMsg::FeedPatch {
                patch: Box::new(patch),
            },
            line: std::sync::OnceLock::new(),
        });
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() == SHARED_PATCH_SLOTS {
            entries.pop_front();
        }
        entries.push_back(Arc::clone(&entry));
        entry
    }
}

impl Drop for FeedStream {
    fn drop(&mut self) {
        if let Some(count) = self.process_list.take() {
            count.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
        // The daemon holds one `Arc<PatchShared>` and each live stream holds one, so a count of 2 here, with
        // this stream's own still counted, means no other stream holds the cache: clear it.
        if Arc::strong_count(&self.shared) == 2 {
            self.shared.clear();
        }
    }
}

impl FeedStream {
    pub fn new(
        published: &Published,
        shared: Arc<PatchShared>,
        patches: bool,
        inbox_rows: bool,
        viewed: Option<BTreeSet<String>>,
        reply_chars: usize,
        process_list: Option<Arc<std::sync::atomic::AtomicUsize>>,
    ) -> Self {
        Self {
            latest: published.subscribe(),
            shared,
            sent: None,
            patches,
            inbox_rows,
            viewed,
            reply_chars,
            primed: false,
            process_list,
        }
    }

    /// The next message for this subscriber: the document the slot holds when the stream is made,
    /// then the newest document, or its patch, after each publish. `None` once the daemon drops the
    /// slot.
    pub async fn next(&mut self) -> Option<Pushed> {
        loop {
            if self.primed {
                self.latest.changed().await.ok()?;
            }
            self.primed = true;
            let newest = self.latest.borrow_and_update().clone();
            if let Some(message) = newest.and_then(|document| self.message_for(document)) {
                return Some(message);
            }
        }
    }

    fn message_for(&mut self, document: Arc<PanelState>) -> Option<Pushed> {
        if !self.patches {
            return Some(Pushed::Message(self.whole(&document)));
        }
        let pushed = match self.sent.as_ref() {
            None => Pushed::Message(self.whole(&document)),
            Some(sent) => {
                let entry = self.shared.patch_for(
                    sent,
                    &document,
                    self.inbox_rows,
                    self.viewed.as_ref(),
                    self.reply_chars,
                );
                if entry.empty {
                    return None;
                }
                Pushed::Patch(entry)
            }
        };
        self.sent = Some(document);
        Some(pushed)
    }

    /// The whole document, as this subscriber is sent it.
    fn whole(&self, document: &PanelState) -> ServerMsg {
        let mut state = Box::new(document.clone());
        if let Some(viewed) = &self.viewed {
            for lane in state.lanes.iter_mut().flatten() {
                without_unviewed_text(lane, viewed, self.reply_chars);
            }
        }
        ServerMsg::Feed { state }
    }
}

/// Drops `lane`'s `streaming` text unless `viewed` names the lane, and keeps its [`reply_end`] of `reply_chars` as
/// `reply_rows`. `live_reply_tail` then says the lane is streaming, so a text with no line to show keeps an empty one.
fn without_unviewed_text(lane: &mut LaneInfo, viewed: &BTreeSet<String>, reply_chars: usize) {
    if viewed.contains(&lane.id) {
        return;
    }
    if let Some(text) = lane.streaming.take() {
        lane.reply_rows = reply_end(&text, reply_chars);
        lane.live_reply_tail.get_or_insert_default();
    }
}

/// Drops unviewed text from a patch made against `sent`, the last document with every lane's text, and
/// drops the lane rows that differ from the subscriber's rows in nothing else.
fn leave_out_unviewed(
    patch: &mut PanelPatch,
    sent: &PanelState,
    viewed: &BTreeSet<String>,
    reply_chars: usize,
) {
    let Change::Set(rows) = &mut patch.lanes else {
        return;
    };
    let held = sent.lanes.as_deref().unwrap_or_default();
    let (at, changed) = std::mem::take(&mut rows.at)
        .into_iter()
        .zip(std::mem::take(&mut rows.rows))
        .filter_map(|(index, mut lane)| {
            without_unviewed_text(&mut lane, viewed, reply_chars);
            let same = held.get(index).is_some_and(|was| {
                let mut was = was.clone();
                without_unviewed_text(&mut was, viewed, reply_chars);
                was == lane
            });
            (!same).then_some((index, lane))
        })
        .unzip();
    (rows.at, rows.rows) = (at, changed);
    if rows.at.is_empty() && sent.lanes.is_some() && rows.len == held.len() {
        patch.lanes = Change::Keep;
    }
}

/// The daemon's panel feed: one [`Fold`] per session, and the document last published.
///
/// The daemon takes a document for the focused session on its `panel.sampleMs` tick and on every
/// request that changes the inputs, and `next_document` hands it back only when it differs from the
/// one before. The publish job sends that document and nothing else, so an idle daemon is silent
/// until something a panel draws changes. Only jobs on the `frank-panel-writer` thread touch it.
#[derive(Debug)]
pub struct PanelFeed {
    folds: BTreeMap<String, Fold>,
    /// The reply a gap left open, kept until the reseed that follows the gap puts it back.
    in_flight: BTreeMap<String, ReplyInFlight>,
    published: Option<Arc<PanelState>>,
    pub(crate) host: Option<Host>,
    /// The settings the machine glyphs are read from, set by [`Source::with_settings`].
    settings: Option<Settings>,
    loaded: LoadedCache,
    tokens: Arc<Mutex<TokenCache>>,
    rates: OutputRates,
    discover: discover::Cache,
}

impl Default for PanelFeed {
    fn default() -> Self {
        Self::new()
    }
}

impl PanelFeed {
    pub fn new() -> Self {
        Self {
            folds: BTreeMap::new(),
            in_flight: BTreeMap::new(),
            published: None,
            host: None,
            settings: None,
            loaded: LoadedCache::new(),
            tokens: Arc::new(Mutex::new(TokenCache::default())),
            rates: OutputRates::default(),
            discover: Default::default(),
        }
    }

    /// Sets each device's `lanes` to the machine's running agent lanes with their helpers and project chats, as
    /// `frank status` counts them: job rows and a peer's own top-level lane (`<machine>/<id>`) are left out.
    /// The `local` device counts the lanes on this machine, a remote one the lanes on its
    /// `[machines.<name>]` row. A device with no host report keeps `None`.
    pub(crate) fn count_device_lanes(&self, devices: &mut [DeviceInfo], lanes: &[LaneInfo]) {
        let Some(settings) = self.settings.as_ref() else {
            return;
        };
        let machines = settings.get::<MachinesSettings>().list();
        let on = |pred: &dyn Fn(&str) -> bool| {
            lanes
                .iter()
                .filter(|lane| {
                    lane.state == LaneState::Running
                        && pred(&lane.host)
                        && (lane.parent.is_some() || !lane.id.contains('/'))
                })
                .count()
        };
        for device in devices.iter_mut().filter(|device| device.host.is_some()) {
            let machine = match device.transport {
                DeviceTransport::Local => None,
                DeviceTransport::Ssh => machines.iter().find(|machine| machine.ssh == device.id),
            };
            device.machine_key = machine.map(|machine| machine.name.clone());
            device.lanes = match device.transport {
                DeviceTransport::Local => Some(on(&|host: &str| is_this_machine(settings, host))),
                DeviceTransport::Ssh => machine.map(|machine| on(&|host: &str| host == machine.name)),
            };
        }
    }

    /// Sets each device's `gate_slots_used` to the build-queue rows that hold a slot on it, its `local`
    /// device for `local` rows and an ssh device for rows naming its host. An ssh device's
    /// `gate_slots_total` is [`device_slots_total`] of its `[machines.<name>]` row, `None` for a
    /// machine `[build.remote]` does not name. A device with no host report keeps `None`; with no
    /// settings the values are left untouched.
    fn count_device_slots(&self, devices: &mut [DeviceInfo], queue: &[BuildTicket]) {
        let Some(settings) = self.settings.as_ref() else {
            return;
        };
        let machines = settings.get::<MachinesSettings>().list();
        for device in devices.iter_mut().filter(|device| device.host.is_some()) {
            let used = queue
                .iter()
                .filter(|ticket| {
                    ticket.held_secs.is_some()
                        && ticket.machine.as_deref() == Some(device.id.as_str())
                })
                .count();
            let used = u32::try_from(used).unwrap_or(u32::MAX);
            let total = (device.transport == DeviceTransport::Ssh).then(|| {
                machines
                    .iter()
                    .find(|machine| machine.ssh == device.id)
                    .and_then(|machine| device_slots_total(settings, machine))
            });
            if let Some(host) = device.host.as_mut() {
                host.gate_slots_used = Some(used);
                if let Some(total) = total {
                    host.gate_slots_total = total;
                }
            }
        }
    }

    /// The `msg` settings the inbox and mail sections read: the daemon's own merged settings, the copy
    /// its hub opens from, so the mail section names the root the hub names. The built-in defaults
    /// without a host.
    fn msg(&self) -> Cow<'_, MsgSettings> {
        match &self.host {
            Some(host) => Cow::Borrowed(host.settings().get::<MsgSettings>()),
            None => Cow::Owned(builtin_msg()),
        }
    }

    /// Fold one event from `session`. A session the feed has not seen starts a fresh fold, so a
    /// session that appears mid-run still shows its later turns.
    pub fn observe(&mut self, session: &str, event: &AgentEvent) {
        // The key is copied only for a session's first event; every later one folds in place.
        match self.folds.get_mut(session) {
            Some(fold) => fold.apply(event),
            None => self.folds.entry(session.to_string()).or_default().apply(event),
        }
    }

    /// The fold for `session`, which the caller fills from the transcript when a session joins the
    /// registry with history behind it.
    pub fn fold_mut(&mut self, session: &str) -> &mut Fold {
        self.folds.entry(session.to_string()).or_default()
    }

    /// Drop a session the registry no longer holds, so a finished session leaves no fold behind.
    pub fn forget(&mut self, session: &str) {
        self.folds.remove(session);
        self.in_flight.remove(session);
    }

    /// Drop a session's fold after a gap in its events, keeping the reply it had open so the reseed
    /// that follows still shows that reply open.
    pub fn forget_gapped(&mut self, session: &str) {
        if let Some(reply) = self.folds.get(session).and_then(Fold::reply_in_flight) {
            self.in_flight.insert(session.to_string(), reply);
        }
        self.folds.remove(session);
    }

    /// Put back the reply a gap carried onto the fold a reseed just built.
    fn resume_reply(&mut self, session: &str) {
        if let Some(reply) = self.in_flight.remove(session) {
            self.fold_mut(session).resume_reply(reply);
        }
    }

    /// Every session's `task` children, then every daemon lane no `task` child runs on. A settled
    /// agent stays in its session's roster until the next `task` publish.
    pub fn agents(&mut self, lanes: &[LaneInfo]) -> Vec<AgentInfo> {
        let mut rows = Vec::new();
        for (session, fold) in &self.folds {
            let children = agent_rows(Some(session.as_str()), fold.subagents());
            rows.extend(children.into_iter().map(|row| AgentInfo {
                session: Some(session.clone()),
                ..row
            }));
        }
        let on_lane: BTreeSet<String> = rows.iter().filter_map(|row| row.lane.clone()).collect();
        let settings = self.settings.as_ref();
        rows.extend(
            lanes
                .iter()
                .filter(|lane| !on_lane.contains(&lane.id))
                .map(|lane| {
                    let glyph = settings
                        .map(|settings| {
                            frank_settings::remote::host_glyph(settings, &lane.host)
                        })
                        .unwrap_or_default();
                    lane_agent(lane, glyph)
                }),
        );
        // A task child that runs a lane shadows that lane's row, so the child carries the lane's open
        // request, its activity and its model with the thinking level the lane runs at.
        let mut lane_by_id: HashMap<&str, &LaneInfo> = HashMap::with_capacity(lanes.len());
        for lane in lanes {
            lane_by_id.entry(lane.id.as_str()).or_insert(lane);
        }
        for row in &mut rows {
            if let Some(lane) = row.lane.as_deref().and_then(|id| lane_by_id.get(id).copied()) {
                row.request = lane.request.clone();
                row.class = lane.class.clone();
                row.owner = lane.owner.clone();
                row.next_action = lane.next_action.clone();
                row.activity = lane.activity.clone();
                row.transcript = row.transcript.take().or_else(|| lane.transcript.clone());
                if let Some(model) = lane.model.as_deref() {
                    row.model = Some(model_with_thinking(model, lane.thinking.as_deref()));
                }
            }
        }
        if let Some(host) = &self.host {
            let mut by_role: HashMap<String, LoadedManifest> = HashMap::new();
            for row in &mut rows {
                let manifest = match by_role.get(&row.role) {
                    Some(manifest) => manifest.clone(),
                    None => {
                        let manifest = self.loaded.get(host, &row.role);
                        by_role.insert(row.role.clone(), manifest.clone());
                        manifest
                    }
                };
                row.loaded = Some(manifest);
            }
        }
        rows
    }

    /// The document for `facts`, when it differs from the last one the feed handed out.
    pub fn next_document(
        &mut self,
        facts: &SessionFacts,
        sessions: &[SessionRowView],
        agents: &[AgentInfo],
        fill: TickFill,
    ) -> Option<Arc<PanelState>> {
        let mut document = {
            let msg = self.msg();
            let mut document = document(
                facts,
                agents,
                sessions,
                fill.waiting,
                msg.pointer_excerpt_chars,
            );
            document.mail = crate::inbox::mail::view(
                &fill.irc,
                &facts.lanes,
                &msg.root_name,
                msg.pointer_excerpt_chars,
            );
            document
        };
        document.irc = (!fill.irc.is_empty()).then_some(fill.irc);
        document.activities = (!fill.activities.is_empty()).then_some(fill.activities);
        document.running_jobs = (!fill.running_jobs.is_empty()).then(|| job_views(&fill.running_jobs));
        self.rates
            .apply(document.lanes.as_deref_mut().unwrap_or_default(), now_ms());
        document.land_heads = Some(land_heads(document.lanes.as_deref().unwrap_or_default()));
        document.gates_queued = Some(gates_queued(&fill.build_queue));
        document.build_queue = Some(fill.build_queue);
        document.token_usage = self.token_usage(fill.usage.as_ref());
        (document.plan_limits, document.request_failures) = self.plan_rows(fill.usage.as_ref());
        document.fleet = fleet::section(fill.fleet, document.lanes.as_deref().unwrap_or_default());
        self.join_units(&mut document, &facts.lanes);
        document.projects = self.projects(&facts.lanes, sessions);
        if self.published.as_deref() == Some(&document) {
            return None;
        }
        let document = Arc::new(document);
        self.published = Some(Arc::clone(&document));
        Some(document)
    }

    /// One inbox item per unit ([`crate::inbox::join_units`]), read from `lanes`, which still name their
    /// transcripts. A feed built without settings joins none.
    fn join_units(&self, document: &mut PanelState, lanes: &[LaneInfo]) {
        if let Some(settings) = &self.settings {
            crate::inbox::join_units(document, lanes, settings, self.msg().pointer_excerpt_chars);
        }
    }

    /// The last document with its `devices`, `machine`, lanes, queue, sessions, agents, `inbox`, `mail`, `irc`,
    /// `units` and `projects` replaced, for a tick where the focused session is unloaded and its other sections
    /// cannot be rebuilt.
    pub(crate) fn refresh_machines(
        &mut self,
        devices: Vec<DeviceInfo>,
        machine: Option<MachineInfo>,
        mut lanes: Vec<LaneInfo>,
        sessions: Vec<SessionRowView>,
        agents: Vec<AgentInfo>,
        fill: TickFill,
    ) -> Option<Arc<PanelState>> {
        let mut document = (**self.published.as_ref()?).clone();
        self.rates.apply(&mut lanes, now_ms());
        document.units = frank_runtime::panel::units_section(&lanes, &live_sessions(&sessions));
        {
            let msg = self.msg();
            document.mail = crate::inbox::mail::view(
                &fill.irc,
                &lanes,
                &msg.root_name,
                msg.pointer_excerpt_chars,
            );
            let replies = document.inbox.take().map(|view| view.replies).unwrap_or_default();
            document.inbox = crate::inbox::panel_view(
                frank_lanes::inbox::shared(),
                &lanes,
                msg.pointer_excerpt_chars,
                replies,
            );
        }
        document.fleet = fleet::section(fill.fleet, &lanes);
        self.join_units(&mut document, &lanes);
        document.projects = self.projects(&lanes, &sessions);
        document.devices = (!devices.is_empty()).then_some(devices);
        document.machine = machine;
        document.lanes = (!lanes.is_empty()).then(|| without_transcripts(lanes));
        document.queue = (!fill.waiting.is_empty()).then_some(fill.waiting);
        document.activities = (!fill.activities.is_empty()).then_some(fill.activities);
        document.land_heads = Some(land_heads(document.lanes.as_deref().unwrap_or_default()));
        document.gates_queued = Some(gates_queued(&fill.build_queue));
        document.build_queue = Some(fill.build_queue);
        document.sessions = (!sessions.is_empty()).then_some(sessions);
        document.agents = (!agents.is_empty()).then_some(agents);
        document.irc = (!fill.irc.is_empty()).then_some(fill.irc);
        document.running_jobs = (!fill.running_jobs.is_empty()).then(|| job_views(&fill.running_jobs));
        document.asks = (!fill.asks.is_empty()).then_some(fill.asks);
        document.token_usage = self.token_usage(fill.usage.as_ref());
        (document.plan_limits, document.request_failures) = self.plan_rows(fill.usage.as_ref());
        if self.published.as_deref() == Some(&document) {
            return None;
        }
        let document = Arc::new(document);
        self.published = Some(Arc::clone(&document));
        Some(document)
    }

    pub(crate) fn has_published(&self) -> bool {
        self.published.is_some()
    }

    /// The token usage a document carries: the index's read while `panel.usageTokens` is on. A read
    /// runs no sooner than `panel.usageTokenRefreshMs` after the last one, and it aggregates only when the
    /// database's data version (an insert, an in-place update or a delete of a call row) or the minute has
    /// moved (`TokenMark`), and one scan serves every window the panel shows; otherwise the cached value is returned.
    /// `None` when the setting is off. A failed read is cached as no usage until the next read.
    /// The same read, on the same connection, also reads the rows [`Self::plan_rows`] returns.
    fn token_usage(&mut self, usage: Option<&UsageRead>) -> Option<TokenUsage> {
        let usage = usage?;
        let mut cache = self.token_cache();
        let fresh = cache
            .read_at
            .is_some_and(|read| read.elapsed() < usage.refresh);
        if !fresh && !cache.reading {
            cache.reading = true;
            let print_notes = cache.read_at.is_none();
            let usage = usage.clone();
            let shared = Arc::clone(&self.tokens);
            tokio::task::spawn_blocking(move || {
                let done = ReadDone(shared);
                let (last, mut store) = {
                    let mut cache = done.0.lock().unwrap_or_else(PoisonError::into_inner);
                    (cache.mark, cache.store.take())
                };
                let before = store.as_ref().map(TokenStore::identity);
                let read = read_tokens(&usage, print_notes, last, &mut store);
                let mut cache = done.0.lock().unwrap_or_else(PoisonError::into_inner);
                if before != store.as_ref().map(TokenStore::identity) {
                    // A replaced file: the mark was of the old one, so the next read aggregates.
                    cache.mark = None;
                }
                cache.store = store;
                if let TokenRead::Read(read) = read {
                    let (value, (limits, failures), mark) = *read;
                    cache.value = value;
                    cache.limits = limits;
                    cache.failures = failures;
                    cache.mark = mark;
                }
            });
        }
        cache.value.clone()
    }

    /// The plan limits and request failures a document carries: the rows the last index read found.
    /// Both absent when `panel.usageTokens` is off, before the first read and after a failed one, so
    /// a chat then reads its own index. A read that found no failure carries an empty list.
    fn plan_rows(&self, usage: Option<&UsageRead>) -> PlanRows {
        if usage.is_none() {
            return PlanRows::default();
        }
        let cache = self.token_cache();
        (cache.limits.clone(), cache.failures.clone())
    }

    fn token_cache(&self) -> std::sync::MutexGuard<'_, TokenCache> {
        self.tokens.lock().expect("token cache lock")
    }
}

/// The `plan_limits` and `request_failures` of a document.
type PlanRows = (Option<Vec<PlanLimit>>, Option<Vec<RequestFailure>>);

/// The daemon's feed: the fold, and the sessions it follows. It lives on the serve loop and changes
/// the fold only through jobs on the panel writer.
///
/// The registry says which sessions exist; this follows each one's own event stream while a panel
/// is attached. Nothing drains a followed stream except the publish, so with no panel attached
/// none is followed: a turn's events would otherwise stay in memory until the session ends. A
/// session that leaves the registry, or every session when the last panel goes, is unsubscribed
/// and its fold dropped.
#[derive(Default)]
pub struct Source {
    feed: Arc<Mutex<PanelFeed>>,
    /// Each session's root-chat replies, kept on the loop because they are read from its `Chat`.
    /// Dropped with the session's fold.
    pub(crate) replies: BTreeMap<String, Replies>,
    /// `inbox.repliesKeep` of the host. `None` without a host.
    pub(crate) replies_keep: Option<u64>,
    watching: BTreeMap<String, Watching>,
    /// The registry's membership count at the last follow while a panel was attached.
    followed: Option<u64>,
    /// The sessions owed a subscribe on the next follow: a watching the queue dropped, or a seed that
    /// failed. A follow over an unchanged held set subscribes these and looks up no other session.
    owed: HashSet<String>,
    /// `daemon.subscriberQueueDepth`: the queue each followed session's events are read from.
    depth: usize,
}

/// One session the feed follows: the subscription it holds and the events it reads.
struct Watching {
    subscription: u64,
    events: mpsc::Receiver<ServerMsg>,
    /// Events the subscriber queue dropped while full. A count above zero means the fold has a gap.
    missed: Arc<std::sync::atomic::AtomicU64>,
}

impl Source {
    pub fn new(depth: usize) -> Self {
        Self {
            depth,
            ..Self::default()
        }
    }

    /// The same source, with the panel's rows loaded through `host`. Each agent row's `loaded` manifest
    /// then comes from `frank_runtime::loaded::manifest`, so the panel shows the numbers
    /// `frank role show --loaded` prints. An unchanged role costs a stat sweep, not a recount.
    pub fn with_host(mut self, host: Host) -> Self {
        self.replies_keep = Some(host.settings().get::<InboxSettings>().replies_keep);
        self.job(move |feed| feed.host = Some(host));
        self
    }

    /// The same source, with each lane agent's machine glyph read from `settings`.
    pub fn with_settings(self, settings: Settings) -> Self {
        self.job(move |feed| feed.settings = Some(settings));
        self
    }

    /// Drop a session the registry no longer holds.
    fn forget(&mut self, session: String) {
        self.replies.remove(&session);
        self.job(move |feed| feed.forget(&session));
    }

    /// Drop a session's fold after a gap in its events.
    fn forget_gapped(&mut self, session: String) {
        self.replies.remove(&session);
        self.job(move |feed| feed.forget_gapped(&session));
    }

    /// Follow every session the registry holds while `attached`, and stop following the ones it no
    /// longer holds. Without a panel attached it follows none, so this is also how the last panel's
    /// going releases every session.
    pub fn follow(&mut self, registry: &Registry, attached: bool) {
        self.follow_seeding(registry, attached, |chat| chat.panel_seed());
    }

    /// `follow`, with each new watching's seed read through `history`: the daemon reads the chat's
    /// history, and a test reads one that fails. Returns how many held sessions the tick looked up: all
    /// of them when the held set changed, the owed ones otherwise, none when nothing changed.
    pub fn follow_seeding(
        &mut self,
        registry: &Registry,
        attached: bool,
        history: impl Fn(&Chat) -> anyhow::Result<Vec<Message>>,
    ) -> usize {
        let membership = attached.then(|| registry.membership());
        // A queue that filled dropped events the fold never saw, so that session's fold has a gap. The
        // subscriber keeps its sender, so the watching is unsubscribed and dropped here, and the owed
        // reseed below reads the session again the way a disconnected watching does in `drain`.
        let gapped: Vec<String> = self
            .watching
            .iter()
            .filter(|(_, watching)| {
                watching
                    .missed
                    .swap(0, std::sync::atomic::Ordering::Relaxed)
                    != 0
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in gapped {
            if let Some(watching) = self.watching.remove(&id)
                && let Some(entry) = registry.session(&id)
            {
                entry.unsubscribe(watching.subscription);
            }
            self.forget_gapped(id.clone());
            self.owed.insert(id);
        }
        let changed = self.followed != membership;
        // A tick that changed nothing and owes nothing has nothing to follow or drop, so it costs no walk.
        if !changed && self.owed.is_empty() {
            return 0;
        }
        self.followed = membership;
        let owed = std::mem::take(&mut self.owed);
        // An owed session the registry no longer holds is never reseeded, so the reply its gap carried goes too.
        for id in &owed {
            if registry.session(id).is_none() {
                self.forget(id.clone());
            }
        }
        // The sessions this tick looks up in the registry: every held one when the held set changed, else
        // only the ones owed a subscribe.
        let (entries, looked_up) = match membership {
            None => (Vec::new(), 0),
            Some(_) if changed => {
                let held = registry.held_unordered();
                let count = held.len();
                (held, count)
            }
            Some(_) => (
                owed.iter().filter_map(|id| registry.session(id)).collect(),
                owed.len(),
            ),
        };
        if changed {
            // A set: every watched id is checked against the held ids, so a list made each tick cost
            // watched x held comparisons (about 13 s a tick at 50,000 sessions).
            let held: HashSet<&str> = entries.iter().map(|entry| entry.id()).collect();
            let dropped: Vec<String> = self
                .watching
                .keys()
                .filter(|id| !held.contains(id.as_str()))
                .cloned()
                .collect();
            for id in dropped {
                if let Some(watching) = self.watching.remove(&id)
                    && let Some(entry) = registry.session(&id)
                {
                    entry.unsubscribe(watching.subscription);
                }
                self.forget(id);
            }
        }
        for entry in entries {
            let id = entry.id().to_owned();
            if self.watching.contains_key(&id) {
                continue;
            }
            let seed = match entry.chat().map(|chat| (history(&chat), chat)) {
                Some((Ok(history), chat)) => Some((history, chat)),
                Some((Err(error), _)) => {
                    eprintln!(
                        "frank-daemon: session {id} panel not seeded, retried on the next follow: {error:#}"
                    );
                    self.owed.insert(id);
                    continue;
                }
                None => None,
            };
            let (sender, events) = subscriber_channel(self.depth);
            let missed = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let (subscription, _) = entry.subscribe(sender, Role::Observer, None, Arc::clone(&missed));
            let seed = seed.map(|(history, chat)| (history, chat.session_file(), entry.running()));
            if seed.is_some() {
                self.replies.entry(id.clone()).or_default().owed = true;
            }
            let session = id.clone();
            self.job(move |feed| {
                if let Some((history, session_file, running)) = seed {
                    feed.fold_mut(&session)
                        .seed(&history, session_file.as_deref(), running);
                }
                feed.resume_reply(&session);
            });
            self.watching.insert(
                id,
                Watching {
                    subscription,
                    events,
                    missed,
                },
            );
        }
        looked_up
    }

    /// Empties every followed session's queue into one job on the panel writer. Each session's events
    /// keep their order; the order across sessions does not matter, because each has its own fold.
    pub fn drain(&mut self) {
        let mut fed = Vec::new();
        let mut dropped = Vec::new();
        for (id, watching) in &mut self.watching {
            let mut events = Vec::new();
            loop {
                match watching.events.try_recv() {
                    Ok(ServerMsg::Event { event }) => events.push(Fed::Event(event)),
                    Ok(ServerMsg::TurnEnded { .. }) => {
                        self.replies.entry(id.clone()).or_default().owed = true;
                        events.push(Fed::TurnEnded);
                    }
                    Ok(_) => {}
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        // The sender was dropped because the queue filled. Drop the watching so the
                        // next follow reseeds instead of leaving a dead receiver forever.
                        dropped.push(id.clone());
                        break;
                    }
                }
            }
            if !events.is_empty() {
                fed.push((id.clone(), events));
            }
        }
        if !fed.is_empty() {
            self.job(move |feed| {
                for (id, events) in fed {
                    for event in events {
                        match event {
                            Fed::Event(event) => feed.observe(&id, &event),
                            Fed::TurnEnded => feed.fold_mut(&id).turn_ended(),
                        }
                    }
                }
            });
        }
        for id in dropped {
            self.watching.remove(&id);
            // The session's fold and subagent rows go with its watching, or they stay for the
            // daemon's lifetime when the session leaves the registry before the next follow.
            self.forget_gapped(id.clone());
            self.owed.insert(id);
        }
    }
}

/// One drained message that changes a fold.
enum Fed {
    Event(AgentEvent),
    TurnEnded,
}

/// Queue rows, hub sends, machine activities and the token-usage read for one tick. One argument, so
/// `refresh_machines` stays within clippy's argument limit.
pub struct TickFill {
    pub waiting: Vec<QueueItemView>,
    pub irc: Vec<IrcMessage>,
    pub activities: Vec<ActivityView>,
    /// The build slot queue, from the tick's disk reads through [`build_queue`].
    /// Published in the panel document JSON as `buildQueue` (the serde camelCase rename of `build_queue`).
    pub build_queue: Vec<BuildTicket>,
    /// `None` when `panel.usageTokens` is off, so no index is opened.
    pub usage: Option<UsageRead>,
    /// The parsed fleet files and the schedules, for [`fleet::section`].
    pub fleet: fleet::Inputs,
    /// The live asks of every loaded root chat, which `publish` fills from the registry.
    pub asks: Vec<frank_panel_wire::AskRowView>,
    /// The running background commands of every loaded session and live lane, oldest first.
    pub running_jobs: Vec<JobSummary>,
}

/// Where `panel.usageTokens` reads the token usage: the metrics index the archive pass keeps current,
/// and the `panel.usageWindowDays` and `panel.usageTokenRefreshMs` settings.
#[derive(Clone)]
pub struct UsageRead {
    pub location: frank_archive::index::Location,
    pub window_days: u32,
    /// The `panel.usageTokenRows` cap on each token row list; 0 draws every row.
    pub rows: u32,
    pub refresh: Duration,
    /// The agent directory and `authDir` setting whose accounts the plan and failure rows count.
    pub agent_dir: std::path::PathBuf,
    pub auth_dir: Option<String>,
}

/// The token usage last read from the index, when it was read, and the mark it was aggregated at.
#[derive(Debug, Default)]
struct TokenCache {
    value: Option<TokenUsage>,
    /// The plan limits of the same read as `value`; `None` when it found none.
    limits: Option<Vec<PlanLimit>>,
    /// The request failures of the same read; `None` when no read succeeded.
    failures: Option<Vec<RequestFailure>>,
    read_at: Option<Instant>,
    reading: bool,
    /// `(data version, minute)` of the last aggregation; `None` after a failed read.
    mark: Option<TokenMark>,
    /// The read-only index connection, with what it was opened on, kept between reads so each read
    /// does not reopen the database. Empty until the database exists and after a failed read.
    store: Option<TokenStore>,
}

/// The panel's one read-only index connection, and what it was opened on: the location it came
/// from and the identity of the file. A file replaced in place (`frank usage --rebuild`, a
/// restore) leaves the connection reading the file it opened, so the identity is compared before
/// each read and the connection reopened when it moved.
#[derive(Debug)]
struct TokenStore {
    location: frank_archive::index::Location,
    file: Option<frank_archive::index::FileId>,
    store: frank_archive::index::Store,
    tokens: frank_archive::metrics::tokens::TokenCacheData, // per-slice aggregates of `store`
}

impl TokenStore {
    fn identity(&self) -> (frank_archive::index::Location, Option<frank_archive::index::FileId>) {
        (self.location.clone(), self.file)
    }
}

/// What a token read keys on: the database's data version and the minute of the read. The version moves
/// when another connection inserts, updates in place or deletes a call row, and the minute moves the
/// window's start, so the totals change only then.
type TokenMark = (i64, u64);

/// The outcome of one token read: the aggregation ran, or the mark was unchanged and the cached value stands.
enum TokenRead {
    Unchanged,
    /// The `(value, plan rows, mark)` of the read, boxed to keep the enum small.
    Read(Box<(Option<TokenUsage>, PlanRows, Option<TokenMark>)>),
}

/// Ends one background token read on every exit, a panic included, so `reading` never stays set.
struct ReadDone(Arc<Mutex<TokenCache>>);

impl Drop for ReadDone {
    fn drop(&mut self) {
        let mut cache = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        cache.read_at = Some(Instant::now());
        cache.reading = false;
    }
}

/// One read of the token usage from the metrics index, over a read-only connection kept in `slot`.
/// A failure is logged, reads as no usage, drops the connection and forgets the mark so the next
/// read reopens and aggregates again.
fn read_tokens(
    usage: &UsageRead,
    print_notes: bool,
    last: Option<TokenMark>,
    slot: &mut Option<TokenStore>,
) -> TokenRead {
    match index_tokens(usage, print_notes, last, slot) {
        Ok(read) => read,
        Err(error) => {
            *slot = None;
            eprintln!("frank-daemon: token usage: {error:#}");
            TokenRead::Read(Box::new((None, PlanRows::default(), None)))
        }
    }
}

/// The query reads the index as the archive pass left it; no session file is walked here. It
/// aggregates only when the mark moved since `last`: a changed data version or a new minute. The rollup
/// generation is the writer's job (`ingest.rs` brings it current on every recorded call), and a
/// read-only connection cannot write it.
fn index_tokens(
    usage: &UsageRead,
    print_notes: bool,
    last: Option<TokenMark>,
    slot: &mut Option<TokenStore>,
) -> anyhow::Result<TokenRead> {
    let stale = match slot.as_ref() {
        Some(held) => {
            held.location != usage.location || held.file != usage.location.read_only_file_id()?
        }
        None => true,
    };
    if stale {
        *slot = None;
    }
    if slot.is_none() {
        let Some(store) = usage.location.open_read_only()? else {
            return Ok(TokenRead::Unchanged);
        };
        let file = usage.location.read_only_file_id()?;
        *slot = Some(TokenStore {
            location: usage.location.clone(),
            file,
            store,
            tokens: frank_archive::metrics::tokens::TokenCacheData::new(),
        });
    }
    let Some(held) = slot.as_mut() else {
        return Ok(TokenRead::Unchanged);
    };
    let conn = &held.store.conn;
    if print_notes {
        for note in &held.store.notes {
            eprintln!("frank-daemon: token usage: {note}");
        }
    }
    let now = now_ms();
    let version = frank_archive::metrics::tokens::data_version(conn)?;
    let mark = (version, now / frank_panel_wire::MINUTE_MS);
    if last == Some(mark) {
        return Ok(TokenRead::Unchanged);
    }
    let since = now.saturating_sub(u64::from(usage.window_days) * frank_panel_wire::DAY_MS);
    // On `Err` the `?` returns before `held.tokens = cache`, so this slot keeps the empty fill.
    let mut cache = std::mem::replace(&mut held.tokens, frank_archive::metrics::tokens::TokenCacheData::new());
    let tokens = frank_archive::metrics::tokens::token_usage_cached(conn, &mut cache, since, now, usage.window_days, usage.rows)?;
    held.tokens = cache;
    let rows = index_plan_rows(&held.store, usage).unwrap_or_else(|error| {
        eprintln!("frank-daemon: plan limits: {error:#}");
        PlanRows::default()
    });
    Ok(TokenRead::Read(Box::new((tokens, rows, Some(mark)))))
}

/// One row per active window of each account there is now, a provider's own-named weekly window
/// among the weekly ones. Any other window, such as a rolling or monthly one, is `Other`, which Home
/// does not draw but the Config page's at-limit count does. `None` when there is no row. Each row
/// carries the failure of its account's newest finished request. Beside them, every failing provider
/// and account, with or without a window.
fn index_plan_rows(store: &frank_archive::index::Store, usage: &UsageRead) -> anyhow::Result<PlanRows> {
    let conn = &store.conn;
    let held = failures::held_accounts(&usage.agent_dir, usage.auth_dir.as_deref())?;
    let failing = failures::request_failures(conn, &held)?;
    let mut limits = Vec::new();
    for window in frank_archive::metrics::quota::latest_active(conn)? {
        if !failures::is_held(&held, &window.provider, &window.account_key) {
            continue;
        }
        let kind = match frank_archive::accounts::usage::window_label(&window.window_id) {
            "5h" => PlanWindow::FiveHour,
            "weekly" | "opencode_weekly" => PlanWindow::Weekly,
            _ => PlanWindow::Other,
        };
        let failure = failing
            .iter()
            .find(|row| {
                row.provider == window.provider
                    && row.account.as_deref() == Some(window.account_key.as_str())
            })
            .map(|row| row.reason.clone());
        limits.push(PlanLimit {
            window: kind,
            provider: window.provider,
            account: (!window.account_key.is_empty()).then_some(window.account_key),
            used_percent: window.used_percent,
            resets_at_ms: window.cycle_end_ms.and_then(|ms| u64::try_from(ms).ok()),
            failure,
        });
    }
    Ok(((!limits.is_empty()).then_some(limits), Some(failing)))
}

/// The lane branches a landing command names.
enum Landed<'a> {
    NoBranch,
    One(&'a str),
    Several,
    /// A newer call hides the landing's command from the lane's row.
    Hidden,
}

/// The lane the command names through a `frank/lane/<id>` or `origin/frank/lane/<id>` branch.
fn landed_lane(command: &str) -> Landed<'_> {
    let mut ids = command
        .split(|c: char| c.is_whitespace() || ";&|()<>\"'`".contains(c))
        .filter_map(|word| {
            let branch = word.strip_prefix("origin/").unwrap_or(word);
            branch.strip_prefix("frank/lane/").filter(|id| !id.is_empty())
        });
    let Some(first) = ids.next() else {
        return Landed::NoBranch;
    };
    if ids.all(|id| id == first) {
        Landed::One(first)
    } else {
        Landed::Several
    }
}

/// The document's `land_heads` section: each lane whose activity is a landing, the one that runs
/// `tools/land-branch.sh` and holds the land lock or waits for it, by its id. `unit` is the label of the
/// lane its bash command names by branch, or its own label when the command names no lane branch, and absent
/// while a call made beside the landing hides that command; `unit_lane` is that lane's id; `sha`
/// is read from the `READY` first line of the named lane's report; `status` is the activity's word.
pub fn land_heads(lanes: &[LaneInfo]) -> Vec<LandHead> {
    lanes
        .iter()
        .filter_map(|lane| {
            let activity @ LaneActivity::Landing = lane.activity.as_ref()? else {
                return None;
            };
            let named = lane
                .last_tool
                .as_ref()
                .map_or(Landed::NoBranch, |tool| {
                    tool.args
                        .get("command")
                        .and_then(|command| command.as_str())
                        .filter(|command| {
                            job_class::of_call(command)
                                .is_some_and(|class| class.name == job_class::LANDING)
                        })
                        .map_or(Landed::Hidden, landed_lane)
                });
            let (unit, unit_lane, landed) = match named {
                Landed::NoBranch => (lane.label.clone(), Some(lane.id.clone()), None),
                Landed::One(id) => {
                    let landed = lanes.iter().find(|other| other.id == id);
                    (landed.and_then(|other| other.label.clone()), Some(id.to_owned()), landed)
                }
                Landed::Several | Landed::Hidden => (None, None, None),
            };
            let sha = landed
                .and_then(|other| other.report.as_deref())
                .and_then(|report| frank_archive::claim_check::landing_sha(report.trim_start().lines().next()?));
            Some(LandHead {
                lane: lane.id.clone(),
                unit,
                unit_lane,
                sha,
                status: Some(activity.word(lane.wait_reason.as_deref()).to_owned()),
            })
        })
        .collect()
}

/// The document's `gates_queued` count: the `gate-*` tickets in the build queue that wait for a slot
/// (a ticket with `waited_secs`). A ticket that holds a slot carries `held_secs` and is not counted.
pub fn gates_queued(queue: &[BuildTicket]) -> u32 {
    let waiting = queue
        .iter()
        .filter(|ticket| ticket.waited_secs.is_some() && ticket.holder.starts_with("gate-"))
        .count();
    u32::try_from(waiting).unwrap_or(u32::MAX)
}

/// The agent a build row belongs to: the lane its working directory is in (`lane_of`), else the lane whose id,
/// label or display name is the holder. That lane's display name, else its label, else its id. `None` when no lane
/// matches.
fn build_owner(cwd: Option<&str>, holder: &str, lanes: &[Arc<LaneInfo>]) -> Option<String> {
    let by_cwd = cwd
        .and_then(build_slots::lane_of)
        .and_then(|id| lanes.iter().find(|lane| lane.id == id));
    let lane = by_cwd.or_else(|| {
        lanes.iter().find(|lane| {
            lane.id == holder
                || lane.label.as_deref() == Some(holder)
                || lane.display_name.as_deref() == Some(holder)
        })
    })?;
    lane.display_name
        .clone()
        .or_else(|| lane.label.clone())
        .or_else(|| Some(lane.id.clone()))
}

/// The document's `build_queue` section from the tick's disk reads: each waiting ticket carries
/// `waited_secs`, each running hold carries `held_secs`, and a hold routed to a remote machine
/// whose slot is not free there yet carries `waited_secs` and its remote as `machine` instead.
/// A ticket file and a slot dir are disjoint records (`tools/build-slot.sh` removes the ticket
/// when the claim takes the slot), so a ticket is never matched to a hold: `held_secs` is the
/// age of the hold's own slot record. `command` is the hold's `cmd` record, empty when it names none
/// and for a waiting ticket.
/// `machine` is the remote host a running or waiting hold names, else `local`; a gate coordinator (`coord`)
/// names the machine its compile runs on, or none. A waiting ticket names no machine yet, so it is `None`.
/// A waiting row's `waited_secs` counts from the ask (`asked`) when the claim wrote one, and its `reason` is
/// the words the claim wrote. `owner` is the agent the row's build belongs to, see [`build_owner`].
pub fn build_queue(
    tickets: &[build_slots::Ticket],
    holds: &[build_slots::Hold],
    lanes: &[Arc<LaneInfo>],
) -> Vec<BuildTicket> {
    let now = now_ms();
    let mut queue: Vec<BuildTicket> = tickets
        .iter()
        .map(|ticket| BuildTicket {
            holder: ticket.holder.clone(),
            owner: build_owner(ticket.cwd.as_deref(), &ticket.holder, lanes),
            command: ticket.cmd.clone().unwrap_or_default(),
            machine: None,
            waited_secs: Some(now.saturating_sub(ticket.asked_ms.unwrap_or(ticket.since_ms)) / 1000),
            held_secs: None,
            reason: ticket.reason.clone(),
            coord: false,
        })
        .collect();
    queue.extend(holds.iter().map(|hold| BuildTicket {
        holder: hold.holder.clone(),
        owner: build_owner(hold.cwd.as_deref(), &hold.holder, lanes),
        command: hold.cmd.clone().unwrap_or_default(),
        // A gate coordinator runs here and compiles where its nested claim runs: its row names that machine, or none.
        machine: if hold.coord {
            hold.compiling_on.clone()
        } else {
            Some(hold.remote.clone().unwrap_or_else(|| LOCAL.to_owned()))
        },
        waited_secs: hold
            .waiting
            .then(|| now.saturating_sub(hold.asked_ms.unwrap_or(hold.since_ms)) / 1000),
        held_secs: (!hold.waiting).then(|| now.saturating_sub(hold.since_ms) / 1000),
        reason: hold.waiting.then(|| hold.reason.clone()).flatten(),
        coord: hold.coord,
    }));
    queue
}

/// The build slots one ssh device offers: `None` for a machine `[build.remote]` does not name,
/// which is off the build pool. A named machine offers its `[machines.<name>]` row's `buildSlots`,
/// else the route's slots as `RemotePlan::from_settings` resolves them, else `build.remote.slots`.
fn device_slots_total(settings: &Settings, machine: &Machine) -> Option<u32> {
    let remote = &settings.get::<BuildSettings>().remote;
    let route_slots = if remote.machine == machine.name {
        RemotePlan::from_settings(settings, None).slots
    } else if remote.route_linux == machine.name {
        RemotePlan::from_settings(settings, Some("linux")).slots
    } else if remote.route_darwin == machine.name {
        RemotePlan::from_settings(settings, Some("apple-darwin")).slots
    } else if remote.machines.contains(&machine.name) {
        remote.slots
    } else {
        return None;
    };
    Some(machine.build_slots.unwrap_or(route_slots))
}

/// The machine's background activities, for the document's `activities` section: every
/// `tools/build-slot.sh` slot a live process holds that is not waiting for a remote slot,
/// classified by its holder name, plus the
/// landing locks `tools/land-branch.sh` holds at `gate_root` (`land.lock` for the landing's
/// fetch, merge, push and tag, `install.lock` for a release build and install). A missing or
/// unreadable directory holds none. An update or a landing shows once even when its lock and its
/// slot overlap: the row starts at the slot's grant, the lock's start in `lock_started_ms`.
pub fn background_activities(
    holds: &[build_slots::Hold],
    gate_locks: &[GateLock],
) -> Vec<ActivityView> {
    let mut activities: Vec<ActivityView> = Vec::new();
    for hold in holds.iter().filter(|hold| !hold.waiting) {
        let kind = if hold.holder == "update" || hold.holder.starts_with("update-") {
            ActivityKind::Update
        } else if hold.holder.starts_with("gate-") {
            ActivityKind::Gate
        } else {
            ActivityKind::Build
        };
        activities.push(ActivityView {
            kind,
            started_ms: hold.since_ms,
            lock_started_ms: None,
            remote: hold.remote.clone(),
        });
    }
    for lock in gate_locks {
        // One row per kind: the row keeps the slot's grant; the lock's start goes in `lock_started_ms`.
        if let Some(row) = activities.iter_mut().find(|item| item.kind == lock.kind) {
            row.lock_started_ms = Some(lock.started_ms);
            continue;
        }
        activities.push(ActivityView {
            kind: lock.kind,
            started_ms: lock.started_ms,
            lock_started_ms: None,
            remote: None,
        });
    }
    activities.sort_by_key(|item| (item.kind, item.started_ms));
    activities
}
