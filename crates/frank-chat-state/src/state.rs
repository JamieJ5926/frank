//! The chat screen's state: the transcript the painter draws, the input buffer, and the turn
//! clock. `apply` folds agent events into the transcript; the app calls it once per event. With a
//! paced reveal set, streamed text goes through the reveal buffer and the frame tick's
//! `stream_frame` moves it into the transcript.

pub(super) use std::cell::RefCell;
pub(super) use std::collections::VecDeque;
pub(super) use std::hash::{Hash, Hasher};
pub(super) use std::path::{Path, PathBuf};
pub(super) use std::sync::Arc;
pub(super) use std::sync::atomic::AtomicBool;
pub(super) use std::time::{Duration, Instant, SystemTime};

use self::approval_prompt::{ApprovalPrompt, PeerVerdict};
pub(super) use super::cmd_settings;
pub(super) use super::hub_view::{self, AgentTraffic, HubView};
pub(super) use super::input::InputBuffer;
pub(super) use super::prompt_log::PromptLog;
pub(super) use super::task_tail::TaskTails;
pub(super) use frank_headless::run::{failure_text, refusal_text};
pub(super) use chrono::format::{Item, StrftimeItems};
pub(super) use chrono::{DateTime, Utc};
pub(super) use frank_tools_lanes::msg::Hub;
pub(super) use frank_runtime::panel::{
    LiveDecode, PanelSession, PhaseInputs, ReplyEnd, ReplyFacts, phase, seeded_end,
};
pub(super) use frank_session::session::store::{
    BRANCH_SUMMARY_PREFIX, COMPACTION_SUMMARY_PREFIX, HANDOFF_SUMMARY_PREFIX,
};
pub(super) use frank_session::session::{CompactionMethod, SessionEntry};
pub(super) use frank_session::session::{SessionListing, SessionManager};
pub(super) use frank_settings::chat::TimestampZone;
pub(super) use frank_settings::tool_tuning::ReadToolSettings;
pub(super) use frank_theme::chat_theme;

pub(super) use frank_lanes::children::{ChildResult, ChildStatus};
pub(super) use frank_tools_lanes::tools::ask::AskRequest;
pub(super) use frank_tools::image;
pub(super) use frank_tools_lanes::tools::task::card::{self, Delivery};
pub(super) use frank_tools_lanes::tools::task::launch_errors;
pub(super) use frank_archive::usage::{DetailSnapshot, UsageSnapshot};
pub(super) use frank_fmt::token_format::{TokenFormat, format_tokens};
pub(super) use frank_fmt::truncate::format_size;
pub(super) use frank_tui::TreeList;
pub(super) use frank_tui::autocomplete::{
    AutocompleteItem, AutocompleteProvider, AutocompleteSuggestions, SuggestionOptions,
};
pub(super) use frank_tui::fuzzy_filter;
pub(super) use frank_tui::fx::FxSurface;
pub(super) use frank_tui::key_text;
pub(super) use frank_tui::keybindings::format_key_text;
pub(super) use frank_tui::scroll::ScrollView;
pub(super) use frank_tui::stream_buffer::{StreamBuffer, StreamOp};
pub(super) use frank_tui::utils::fill_template;
pub(super) use frank_tui_chat::chat::panel::{PanelMode, PanelView};
pub(super) use frank_tui_chat::chat::{
    ActivityKind, AskView, Badge, BusyPhase, CardBody, ContextCounts, Entry, FooterActivity,
    FooterData, Look, PanelLook, PastedImage, PendingRows, SelectItem, SelectList, Selection,
    SessionTokens, TodoRow, TodoStatus, ToolCard, ToolStatus, TurnFold, TurnLine, UsageReading,
};
pub(super) use frank_tui_chat::chat::model::AgentNote;
pub(super) use frank_tui_chat::plan_review::PlanReview;
pub(super) use frank_panel_wire::{PanelState, SessionMarks, SessionPhase};
pub(super) use frank_fmt::text::fill;
pub(super) use frank_types::{
    AgentEvent, Answer, AssistantContent, AssistantMessage, AssistantMessageEvent, Call, JsonObject,
    Message, Question, StopReason, ThinkingLevel, ToolResultMessage, UserContent, UserMessage,
    UserMessageContent, tokens_per_second,
};
pub(super) use ratatui::style::{Color, Style};
pub(super) use ratatui::text::Line;
pub(super) use serde_json::Value;

use self::input::KeywordPaint;
use self::session::{CompactionFact, LiveReply, ReadOnly};
use self::stream::StreamedCall;
use self::turn_fold::TurnOwner;
use self::turn_usage::TurnSums;

/// The sidechat drawer's own state: whether it has focus, the draft its focus types into, and the
/// lines `alt+l` logged. None of it reaches the root turn or the transcript.
#[derive(Debug, Default)]
pub struct SideState {
    pub focus: bool,
    pub draft: InputBuffer,
    pub logs: Vec<String>,
    /// The current side question's sid (`sc-xxxx`), `None` before the first one.
    pub id: Option<String>,
    /// The summed cost of this session's side answers, in nano-USD.
    pub cost_nano: i64,
    /// The sids whose answer cost is already in `cost_nano`, so a replayed answer adds it once only.
    pub costed_sids: std::collections::HashSet<String>,
    /// The label of `app.chat.sidechatFocus`, which the strip names. Set at startup.
    pub sidechat_focus_key: String,
    /// The label of `app.chat.sidechatLog`, which the drawer's hint names. Set at startup.
    pub sidechat_log_key: String,
}

/// A message this chat queued on the running reply and that is still waiting.
#[derive(Debug)]
struct QueuedRow {
    /// A steer, else a follow-up.
    steer: bool,
    /// The text the mirror lists this message by, which the restored input shows too.
    queued: String,
    /// The id the daemon's queue holds this message under, which a clear drops it by. `None` from a
    /// daemon that names no id: the message is then dropped by its text.
    id: Option<String>,
    /// What goes back into the box or out as the next turn: that text and the pictures sent with it.
    message: composer::Message,
}

/// One older page of the transcript as the daemon sent it, with its window.
pub type LoadPage = anyhow::Result<(
    Vec<frank_types::Message>,
    frank_rpc::protocol::TranscriptWindow,
)>;

#[derive(Debug)]
pub struct ChatState {
    pub entries: Rows,
    /// The open turn's usage sums and the session's token totals the bottom bar shows.
    turn_sums: TurnSums,
    /// The most loaded entries the transcript keeps, from `chat.transcriptKeepRows` through
    /// `set_loaded_keep`. Zero keeps them all.
    loaded_keep: usize,
    /// A cap dropped the newest loaded rows. The next bottom-pinned paint reloads them.
    tail_clipped: bool,
    /// Bumped by each setter that changes a field the footer clones. The footer cache is valid only
    /// while this and the minute hold.
    footer_inputs: u64,
    footer_cache: RefCell<Option<footer::FooterCache>>,
    /// The feed, jobs, session and minute `refresh_home` last ran with.
    home_key: Option<footer::HomeKey>,
    /// The message index the drawn transcript starts at: the window's `first_index` when the rows
    /// were last replaced, and the start of each older page prepended since. A refresh leaves it
    /// alone, so a page is always fetched from where the drawn rows begin.
    drawn_start: usize,
    /// The daemon's history changed under the drawn rows (an auto-compaction), so the turn end redraws them.
    history_moved: bool,
    /// The tool results of the pages drawn so far. A call on an older page takes its result from here
    /// when the result sits in a page already drawn, outside the mirror window.
    page_results: Vec<Message>,
    /// Whether the drawn transcript folded the archive's decisions from the session's original branch
    /// floor, so an older page adds none of its own.
    decisions_from_floor: bool,
    pub input: InputBuffer,
    /// The paste marker sizes from `tui.pasteMarkerLines` and `tui.pasteMarkerChars`, kept for the
    /// ask editors built later. `set_paste_marker` sets them.
    paste_marker_lines: usize,
    paste_marker_chars: usize,
    /// The `(columns, rows)` a pasted image's transcript card takes, from `chat.pastedImageMaxCols`
    /// and `chat.pastedImageMaxRows`. `None` when `chat.pastedImages` is off, so the transcript keeps
    /// only the `[Image #N]` marker.
    pasted_image_cards: Option<(u16, u16)>,
    pub input_history_limit: usize,
    /// The file the sent prompts are kept in, `None` when the history file is off.
    pub prompt_log: Option<PromptLog>,
    /// Steering messages queued while a reply runs, oldest first. They mirror the agent's queue.
    pub steering: Vec<String>,
    /// The submission id the client minted for each steering message, with the text the daemon
    /// queued, so the row is retired by id when the daemon echoes it back.
    steer_ids: Vec<(String, String)>,
    /// The ids the daemon echoed for submissions that landed, with the text each landed as, until
    /// that message's `MessageStart` retires the queued row it belongs to.
    landed: Vec<(String, String)>,
    /// Follow-up messages queued while a reply runs, oldest first.
    pub follow_up: Vec<String>,
    /// The messages this chat queued. The mirrors above hold every attached client's, but dequeue
    /// takes back only these. Each kind's rows stand in its mirror's order.
    queued_rows: Vec<QueuedRow>,
    pub overlay: Overlay,
    /// The digest waiting for the session it belongs to: under `frank -r` the picked session
    /// replaces the transcript, so the digest is drawn once that session has loaded.
    pub pending_digest: Option<digest::Digest>,
    /// Whether thinking blocks show their full text rather than the folded head.
    pub expanded_thinking: bool,
    /// Whether tool, error, message and interrupt bodies show every row rather than the folded ones.
    pub expanded_bodies: bool,
    /// Whether the open approval card shows at its full height (the expand key); reset when it is answered.
    pub approval_expanded: bool,
    pub scroll: ScrollView, jump_selected: Option<usize>, jump_tops: Vec<usize>,
    /// The `lane:<lane>` and `inbox:<id>` rows this chat already picked in `/catchup`. In memory
    /// only: the chat-open stamp is the one persisted seen state.
    pub catchup_seen: std::collections::HashSet<String>,
    /// The views `/back` returns to, each the scroll view as `/catchup` found it, with its anchor,
    /// so it comes back to the same text though its rows changed meanwhile. A place belongs to the
    /// transcript it was saved in: a new, switched, moved, compacted or cleared transcript drops
    /// them, and an open child has its own while the parent's wait for it to close.
    pub catchup_return: Vec<ScrollView>,
    /// The transcript text a drag has covered, painted and copied until a click, the interrupt key
    /// or a new transcript drops it.
    pub selection: Option<Selection>,
    /// Whether plan mode is on: the footer's plan segment and `/plan-review` follow it.
    plan: bool,
    /// The footer's `/loop` status, `None` while no loop is active.
    loop_label: Option<String>,
    /// The footer's goal status, `None` while no goal is on the session.
    goal_label: Option<String>,
    /// The footer's daemon link text, `None` while the chat is attached.
    daemon_label: Option<String>,
    /// The project folder the startup wordmark names, home-shortened with `~`.
    project: String,
    /// Running daemon sessions for the footer's daemon segment, `None` hides it.
    daemon_activity: Option<usize>,
    /// The configured delegation level for the footer's delegation segment, `None` draws nothing.
    delegation: Option<frank_tui_chat::chat::footer::DelegationView>,
    /// Whether the session has been sent `/orchestrate`.
    orchestrated: bool,
    /// The lane pool's counts for the footer's pool segment, `None` draws nothing.
    pool: Option<frank_tui_chat::chat::footer::PoolCounts>,
    /// The background activities the footer's activity segment draws, empty when none runs.
    activities: Vec<FooterActivity>,
    /// The session name the footer's session segment draws, `None` draws nothing.
    session: Option<String>,
    /// Running subagent lanes for the footer's lanes segment, zero draws nothing.
    lanes: usize,
    /// The session tabs the footer draws, in drawing order. Rebuilt from the daemon's rows by `set_tab_rows`.
    tabs: Vec<frank_tui_chat::chat::footer::TabInfo>,
    /// The sessions that were busy at the last read of the tabs.
    tabs_busy: std::collections::HashSet<String>,
    /// The finished sessions the chat has not viewed since they finished.
    tabs_unread: std::collections::HashSet<String>,
    /// The session the chat showed at the last read of the tabs.
    tabs_current: String,
    /// The sidebar's Recent rows, this session first then the newest others; `fill_recent` sets it.
    pub recent: Vec<sidebar::RecentSession>,
    /// The session id the redesign session column's Session section draws, `""` before the first
    /// frame.
    sidebar_session_id: String,
    sidebar_id_line: String,
    /// The usage reading the footer's usage segment draws, re-read every `chat.usageRefreshSecs`.
    usage: Option<UsageReading>,
    /// When `usage` was last read, `None` before the first read.
    usage_read_at: Option<Instant>,
    /// The footer-usage thread's answer, when one is running. `refresh_usage` takes it from here.
    usage_job: Option<std::sync::mpsc::Receiver<crate::state::footer::UsageRefresh>>,
    /// The previous reading's percent per window key, which the next reading's changed bars compare with.
    usage_keyed: Vec<(String, f64)>,
    /// Which running activity the footer's activity slot shows, taken modulo the count.
    activity_index: usize,
    /// The kind the activity slot showed last, so a change of it starts the slot's transition.
    activity_slot_kind: Option<ActivityKind>,
    /// The profile the session runs, `None` until the chat has asked the daemon for it.
    profile: Option<String>,
    /// The plan `/plan-review` shows: the last reply at the moment the overlay opened.
    plan_text: Option<String>,
    zone: TimestampZone,
    /// The theme's texts: notices, the session picker's cursor, empty row and age units.
    texts: chat_theme::Look,
    busy_since: Option<Instant>,
    /// Set while a compaction's summary is being made: a manual `/compact` marks it, and an
    /// in-turn one is set by the `CompactionStart` event and cleared when the compaction lands
    /// or the turn ends. It picks the status row's `compacting` phase.
    compacting: bool,
    /// Set while the chat reattaches to the daemon. It picks the status row's `reattaching` phase
    /// until the turn ends.
    reattaching: bool,
    /// The footer's provider/id. `new` stores the bare id it is given, and `set_model` overwrites it before the first frame.
    model: String,
    thinking: Option<ThinkingLevel>,
    ctx_limit: Option<u64>,
    /// Whether the chat draws the redesign, which picks how the context total is read.
    redesign: bool,
    measured_context: Option<u64>,
    last_reply: Option<Call>,
    /// Set when `/model` or a cycle key changes the model after the last reply finished. That
    /// reply's ttft and token rates belong to the old model, so the footer hides them until the
    /// next reply finishes.
    timing_stale: bool,
    spinner_frame: usize,
    activity_frame: usize,
    /// The tool calls whose arguments are still streaming, oldest first: what each has written, and
    /// the card drawn for it once the arguments show it is a `task` call. The stream carries no tool
    /// name, so a `task` card opens on the keys only `task` writes and is renamed when the call starts.
    streamed: Vec<StreamedCall>,
    /// The `ask` picker on screen. Every key goes to it while it is open.
    pub ask: Option<AskPrompt>,
    /// `ask` requests waiting behind the open picker, oldest first.
    pub asks: VecDeque<AskRequest>,
    /// An answer went back to its ask and the turn it starts has not begun: the program status holds its
    /// last report, so no `done` goes out between the answer and the work resuming.
    pub answer_sent: bool,
    /// The approval waiting on `y`, `n` or Esc. Every approve or deny key goes to it while it is open.
    pub approval: Option<ApprovalPrompt>,
    /// The `/add-provider` flow. Every key goes to it while it is open and the composer shows its
    /// prompt line instead of the input buffer.
    pub add_provider: Option<super::add_provider_prompt::AddProvider>,
    /// Gated calls waiting behind the open approval, oldest first.
    pub approvals: VecDeque<frank_agent::safety_gate::ApprovalNotice>,
    /// The approval journal's directory, read by the chat's bridge. `None` keeps the chat from
    /// showing held calls, as a chat built without a session working directory has none.
    pub approvals_dir: Option<PathBuf>,
    /// Whether this chat is attached to a peer daemon. Its tickets come from that daemon over the wire, so the
    /// local folder is never read or written while it is set.
    pub approvals_remote: bool,
    /// Verdicts answered on a peer's prompts, sent on the next poll, oldest first; each is bound to
    /// the daemon whose prompt it answered.
    pub peer_verdicts: Vec<PeerVerdict>,
    /// The daemon whose peer prompts are on screen (`RemoteChat::approval_owner`), which a new verdict
    /// is bound to.
    pub peer_prompt_owner: Option<String>,
    /// The peer's tickets that belong to a helper, which `/clear` leaves open as it does local helper prompts.
    pub peer_helpers: std::collections::HashSet<String>,
    /// Where the retry stands: idle, waiting out its delay on screen, or due with its row gone.
    retry: Retry,
    /// Whether this retry sequence has already shown the relay outage notice.
    relay_outage_noted: bool,
    /// The retry and compaction the panel document shows. The daemon fold applies the same type.
    marks: SessionMarks,
    /// The row the retry last drew. The next draw replaces it.
    retry_row: Option<String>,
    /// The text of the status line `push_status` drew last, so the next one replaces it only while it is still the newest row.
    status_text: Option<String>,
    /// The journal snapshots the Detail and Usage tabs draw, with the session they were read from
    /// and when. Read again after `panel.detailRefreshMs`, and at once at a turn end or when the transcript view grows.
    window_cache: Option<(Instant, Option<String>, UsageSnapshot, DetailSnapshot)>,
    /// The key that cancels a retry wait, as the chat config names it.
    interrupt_key: String,
    /// Turns started in this chat, counted from one.
    turn: u64,
    /// Wall clock epoch milliseconds when this chat state was created: the side panel's session start.
    started_at_ms: u64,
    /// When the first streamed content of the running reply arrived.
    first_content: Option<Instant>,
    /// Whether an assistant reply is streaming: from its `MessageStart` to its `MessageEnd`.
    reply_open: bool,
    /// Whether the open reply has streamed text, as opposed to only reasoning or tool arguments.
    text_streaming: bool,
    /// Tool calls that have started and not ended: the status row says a tool runs while any does.
    tools_running: usize,
    /// The `HH:MM:SS` of the open reply's own timestamp, the clock a replay of the session reads.
    reply_time: Option<String>,
    /// When the open reply's thinking began; it ends when text or a tool call follows.
    thinking_since: Option<Instant>,
    /// Whitespace-only text deltas held until non-blank text opens a row.
    blank_text: String,
    /// Whitespace-only thinking deltas held until non-blank thinking opens a row.
    blank_thinking: String,
    /// Where the transcript stood when the open reply's `MessageStart` was placed, so the reply's
    /// own rows are the ones after it.
    reply_from: usize,
    /// Which turn the rows being added belong to, for the turn fold: a harness message opens one.
    turn_owner: TurnOwner,
    /// The round the chat is in, read as the messages arrive: a reply under an open round draws its
    /// hand-over block as a line.
    round: frank_types::handover::RoundRun,
    /// Whether every text delta of the reply being placed reached this chat: true from its
    /// `MessageStart`, false for a reply the chat joined in the middle or lost the rows of. Under an
    /// open round the text of a reply that is not whole waits for its end, since what is missing may
    /// be the start of its hand-over block.
    reply_whole: bool,
    /// The raw text of the reply's current text run while a round is open, empty when no run is open.
    /// Its rows are drawn from `handover::pieces` of this text, so the block's own text never reaches
    /// the rows. The reply's own thinking and tool call rows end the run; a notice or a card from
    /// elsewhere does not, so it cannot cut a block in two.
    run_raw: String,
    /// Where the transcript stood when the text run in `run_raw` opened: its rows are the text and
    /// hand-over rows from here on.
    run_from: usize,
    /// Whether `run_raw` has a backtick, so the run's rows go through `handover::pieces`; until
    /// then its rows are the plain text, which is the same thing.
    run_fenced: bool,
    /// Identity of the last finished/seeded reply: timestamp + fingerprint (`response_id`, else a
    /// hash). `MessageEnd` naming it again draws nothing. Timestamp alone is not identity: distinct
    /// replies can share the millisecond; only timestamp+fingerprint is the same reply re-emitted.
    last_finished_reply: Option<(u64, ReplyFingerprint)>,
    /// Set while the chat follows a turn another client started: that turn's first user message is
    /// a prompt this chat never pushed, so it is drawn when it arrives.
    follows_foreign_turn: bool,
    streamed_chars: u64,
    /// How the last finished assistant reply ended; `None` once a user message starts a turn.
    last_end: Option<ReplyEnd>,
    last_event: Option<u64>,
    /// The child lane whose transcript the chat draws in place of its own.
    readonly: Option<ReadOnly>,
    /// The session archive the chat reads the decisions a turn made from, drawn on the Decisions
    /// card. `None` draws no decision-model line; the archive path comes from `set_decisions_archive`.
    decisions_archive: Option<PathBuf>,
    rosters: Rosters,
    /// The compactions the session's entries record, for the rows a replay draws.
    compactions: Vec<CompactionFact>,
    /// The id of the newest compaction entry, handoffs included, that a note has seen since the
    /// reset.
    compaction_seen: Option<String>,
    /// The fixed-context note in force on the branch, or the one the chat said. Drawn after the
    /// compaction row, so a rebuilt transcript keeps it.
    fixed_note: Option<String>,
    /// The session listings the Sessions tab shows, newest activity first. Shared with the last
    /// finished read, so a publish with nothing new copies no list.
    sessions: Arc<Vec<SessionListing>>,
    /// The side panel's mode, tab and column.
    pub sidebar: Sidebar,
    /// The session file and the side panel state last written or read beside it, so a tick writes only a
    /// change. `None` inside means the file could not be read: the next tick writes the panel's state over it.
    pub panel_saved: Option<(std::path::PathBuf, Option<crate::refresh::PanelSnapshot>)>,
    /// The session the chat shows, whose children ledger the result cards are read beside, as
    /// `show_session` was last told. `None` until it is told after a reset; `Some(None)` when that
    /// session is no file on this machine.
    report_session: Option<Option<std::path::PathBuf>>,
    /// A row with a rev at or below this was drawn under another session, so its card is left alone.
    report_floor: u64,
    /// The Providers tab's credential rows, and the read that produces them.
    pub providers: frank_panel::tabs::providers::watch::Watch,
    /// The `/resume` picker's scope and sort for the open picker. Each open starts from the defaults.
    pub session_scope: SessionScope,
    pub session_sort: SessionSort,
    /// The `/resume` picker's body search, preview, rename, armed delete and their job slots.
    pub session_pick: SessionPick,
    /// The older transcript page the scroll-to-top asked the daemon for, running beside the loop. It
    /// dies with the transcript: `reset` aborts it, so a page never lands in a session it was not for.
    pub load_job: Option<tokio::task::JoinHandle<LoadPage>>,
    /// The steer RPC in flight, running beside the loop. The turn's select lands it; the turn end waits
    /// for it, so a steer is not lost when the reply ends first.
    pub steer_job: Option<tokio::task::JoinHandle<anyhow::Result<(String, String, Option<String>)>>>,
    /// The typed message of the steer in flight, restored to the input box if it fails.
    pub steer_sent: Option<composer::Message>,
    /// The steer key pressed again while a steer was in flight. Its text stays in the input box until the
    /// first steer lands, then it is sent as this kind.
    pub steer_waiting: Option<frank_settings::chat::BusyEnter>,
    /// The follow-up RPC in flight, running beside the loop like the steer. The turn's select lands it;
    /// the turn end waits for it, so a follow-up is not lost when the reply ends first.
    pub follow_job: Option<tokio::task::JoinHandle<anyhow::Result<(String, Option<String>)>>>,
    /// The typed message of the follow-up in flight, restored to the input box if it fails.
    pub follow_sent: Option<composer::Message>,
    /// The promote RPC in flight, running beside the loop. A promote key pressed again while one runs
    /// does nothing.
    pub promote_job: Option<tokio::task::JoinHandle<anyhow::Result<bool>>>,
    /// The clear-queue RPC in flight, running beside the loop. A dequeue key pressed again while one
    /// runs does nothing.
    pub clear_job: Option<tokio::task::JoinHandle<anyhow::Result<frank_rpc::protocol::QueuedTexts>>>,
    /// The in-flight dequeue came from the dequeue key, so its landing says how many came back.
    pub clear_notice: bool,
    /// The model-cycle RPC in flight, running beside the loop.
    pub model_job: Option<tokio::task::JoinHandle<anyhow::Result<frank_rpc::port::ModelCycle>>>,
    /// The thinking-cycle RPC in flight, running beside the loop.
    pub thinking_job:
        Option<tokio::task::JoinHandle<anyhow::Result<Option<frank_types::ThinkingLevel>>>>,
    /// The `/tree` move waiting on its branch summary: the choice list, or the custom prompt.
    pub tree_move: Option<TreeMove>,
    /// Which agent mail the transcript has shown.
    hub: HubView,
    /// Which messages between this chat's own lanes the transcript has shown.
    agent_traffic: AgentTraffic,
    /// The messages between agents that wait for a `!` run to end, `None` while none runs.
    held_notes: Option<Vec<AgentNote>>,
    /// The paced reveal of streamed text, when `chat.smoothStreaming` is on. `None` shows each delta as it arrives.
    stream: Option<StreamBuffer>,
    /// The open child's streamed reply. Apart from `stream`, because this chat's own reply can keep
    /// streaming behind the open child.
    live: LiveReply,
    /// Agent events that arrived while the reveal still held text from before them, oldest
    /// first. They apply once that text is shown, so the transcript's order never changes.
    held: VecDeque<AgentEvent>,
    /// The magic keywords the input box paints, per line of the input, and the words and text they
    /// were computed from, so an unchanged frame recomputes nothing.
    keywords: KeywordPaint,
    scan: scan::Scan,
    /// The `/btw` side question the chat is showing, `None` when none is. It runs beside a turn, so
    /// it is drawn in its own card rather than as a transcript row.
    pub btw: Option<BtwCard>,
    /// The sidechat drawer's focus, draft and logged lines. The drawer is `btw` as an `/issue` card.
    pub side: SideState,
    /// The live tails of the running `task` children, read by the idle loop and the turn loop.
    tails: TaskTails,
}

impl ChatState {
    /// Sets the project folder the startup wordmark names.
    pub fn set_project(&mut self, project: String) {
        self.project = project;
    }

    /// Whether the startup wordmark is due: no child view is open and the transcript has no row but notices.
    pub fn wordmark_due(&self) -> bool {
        self.readonly.is_none() && !self.entries.has_real()
    }

    /// The facts the startup wordmark's header names: the session or else the model, the project
    /// folder, the daemon link text (`None` while attached) and the running lane count.
    pub fn wordmark_facts(&self) -> (&str, &str, Option<&str>, usize) {
        (
            self.session.as_deref().unwrap_or(self.model.as_str()),
            &self.project,
            self.daemon_label.as_deref(),
            self.lanes,
        )
    }

    /// Opens `/studio` over the chat.
    pub fn open_studio(&mut self, view: super::cmd_studio::View) {
        self.overlay = Overlay::Studio(Box::new(view));
    }

    /// The open `/studio` overlay, which answers the keys.
    pub fn studio_mut(&mut self) -> Option<&mut super::cmd_studio::View> {
        match &mut self.overlay {
            Overlay::Studio(view) => Some(view.as_mut()),
            _ => None,
        }
    }

    /// `count` fresh revs, for rows the chat keeps outside `entries`.
    fn alloc_revs(&mut self, count: usize) -> Vec<u64> {
        (0..count).map(|_| Rows::alloc_rev()).collect()
    }

    /// Adds `entry` at the end of the transcript, with a fresh rev, in the turn the transcript is in.
    pub(super) fn push_row(&mut self, entry: Entry) {
        let fold = self.turn_owner.fold_of(&entry);
        self.push_row_as(entry, fold);
    }

    /// Adds `entry` at the end of the transcript, with a fresh rev and the fold it is given.
    pub(super) fn push_row_as(&mut self, entry: Entry, fold: TurnFold) {
        // Blank text held before this row belongs above it, where it would draw nothing.
        self.blank_text.clear();
        self.blank_thinking.clear();
        self.entries.push_fold(entry, fold);
    }

    pub(super) fn extend_rows(&mut self, rows: Vec<Entry>) {
        for row in rows {
            self.push_row(row);
        }
    }

    /// Adds `entry` at `at`, with a fresh rev.
    pub(super) fn insert_row(&mut self, at: usize, entry: Entry) {
        self.entries.insert(at, entry);
    }

    /// Removes the entry at `at`, with its rev.
    pub(super) fn remove_row(&mut self, at: usize) -> Entry {
        self.entries.remove(at)
    }

    pub(super) fn clear_rows(&mut self) {
        self.entries.clear();
    }

    /// Gives the entry at `at` a fresh rev after it changed in place.
    pub(super) fn touch_row(&mut self, at: usize) {
        self.entries.touch(at);
    }

    /// Gives the newest tool card of `id` a fresh rev after an in-place edit.
    pub(super) fn touch_tool(&mut self, id: &str) {
        if let Some(at) = self
            .entries
            .iter()
            .rposition(|entry| matches!(entry, Entry::Tool(card) if card.id == id))
        {
            self.touch_row(at);
        }
    }

    /// The newest entry for an in-place change. It takes a fresh rev whether or not the caller
    /// changes it, so a caller that matches on the entry may ignore the rev.
    pub fn last_row_mut(&mut self) -> Option<&mut Entry> {
        let at = self.entries.len().checked_sub(1)?;
        self.touch_row(at);
        self.entries.last_mut()
    }

    pub fn new(
        zone: TimestampZone,
        model_id: String,
        scroll_page_overlap_rows: usize,
        interrupt_key: String,
    ) -> Self {
        Self {
            entries: Rows::default(),
            turn_sums: TurnSums::default(),
            loaded_keep: 0,
            tail_clipped: false,
            footer_inputs: 0,
            footer_cache: RefCell::new(None),
            home_key: None,
            drawn_start: 0,
            history_moved: false,
            page_results: Vec::new(),
            decisions_from_floor: false,
            input: InputBuffer::default(),
            paste_marker_lines: 0,
            paste_marker_chars: 0,
            input_history_limit: 0,
            prompt_log: None,
            pasted_image_cards: None,
            steering: Vec::new(),
            steer_ids: Vec::new(),
            queued_rows: Vec::new(),
            landed: Vec::new(),
            follow_up: Vec::new(),
            overlay: Overlay::Closed,
            pending_digest: None,
            expanded_thinking: false,
            expanded_bodies: false,
            approval_expanded: false,
            scroll: ScrollView::new(scroll_page_overlap_rows), jump_selected: None, jump_tops: Vec::new(),
            catchup_seen: std::collections::HashSet::new(),
            catchup_return: Vec::new(),
            selection: None,
            plan: false,
            loop_label: None,
            goal_label: None,
            daemon_label: None,
            project: String::new(),
            daemon_activity: None,
            delegation: None,
            orchestrated: false,
            pool: None,
            activities: Vec::new(),
            session: None,
            lanes: 0,
            tabs: Vec::new(),
            tabs_busy: Default::default(),
            tabs_unread: Default::default(),
            tabs_current: String::new(),
            recent: Vec::new(),
            sidebar_session_id: String::new(),
            sidebar_id_line: String::new(),
            usage: None,
            usage_read_at: None,
            usage_job: None,
            usage_keyed: Vec::new(),
            activity_index: 0,
            activity_slot_kind: None,
            profile: None,
            plan_text: None,
            zone,
            texts: chat_theme::built_in_look(),
            busy_since: None,
            compacting: false,
            reattaching: false,
            model: model_id,
            thinking: None,
            ctx_limit: None, redesign: false, measured_context: None,
            last_reply: None,
            timing_stale: false,
            spinner_frame: 0,
            activity_frame: 0,
            streamed: Vec::new(),
            ask: None,
            asks: VecDeque::new(),
            answer_sent: false,
            approval: None,
            add_provider: None,
            approvals: VecDeque::new(),
            approvals_dir: None,
            approvals_remote: false,
            peer_verdicts: Vec::new(),
            peer_prompt_owner: None,
            peer_helpers: std::collections::HashSet::new(),
            retry: Retry::Idle,
            relay_outage_noted: false,
            marks: SessionMarks::default(),
            retry_row: None,
            window_cache: None,
            status_text: None,
            interrupt_key,
            turn: 0,
            started_at_ms: frank_types::now_ms(),
            first_content: None,
            reply_open: false,
            text_streaming: false,
            tools_running: 0,
            reply_time: None,
            thinking_since: None,
            blank_text: String::new(),
            blank_thinking: String::new(),
            reply_from: 0,
            turn_owner: TurnOwner::default(),
            round: frank_types::handover::RoundRun::default(),
            reply_whole: false,
            run_raw: String::new(),
            run_from: 0,
            run_fenced: false,
            last_finished_reply: None,
            follows_foreign_turn: false,
            streamed_chars: 0,
            last_end: None,
            last_event: None,
            readonly: None,
            decisions_archive: None,
            rosters: Rosters::default(),
            compactions: Vec::new(),
            compaction_seen: None,
            fixed_note: None,
            sessions: Arc::new(Vec::new()),
            sidebar: Sidebar::default(),
            panel_saved: None,
            report_session: None,
            report_floor: 0,
            providers: frank_panel::tabs::providers::watch::Watch::default(),
            session_scope: SessionScope::default(),
            session_pick: SessionPick::default(),
            load_job: None,
            steer_job: None,
            steer_sent: None,
            steer_waiting: None,
            follow_job: None,
            follow_sent: None,
            promote_job: None,
            clear_job: None,
            clear_notice: false,
            model_job: None,
            thinking_job: None,
            session_sort: SessionSort::default(),
            tree_move: None,
            hub: HubView::new(),
            agent_traffic: AgentTraffic::default(),
            held_notes: None,
            stream: None,
            live: LiveReply::default(),
            held: VecDeque::new(),
            keywords: KeywordPaint::default(),
            scan: scan::Scan::default(),
            btw: None,
            side: SideState::default(),
            tails: TaskTails::default(),
        }
    }

    /// Sets the paste marker sizes on the draft and on the ask editors built later.
    pub fn set_paste_marker(&mut self, lines: usize, chars: usize) {
        self.paste_marker_lines = lines;
        self.paste_marker_chars = chars;
        self.input.set_paste_marker(lines, chars);
    }
}
pub mod approval_prompt;
mod asks;
mod attachments;
pub mod composer;
pub mod digest;
pub mod footer;
mod input;
mod popup;
mod panel;
mod panel_usage;
mod picker;
mod reply_fingerprint;
mod replay;
mod retry;
mod rows;
mod scan;
pub mod session;
mod session_usage;
pub mod sidebar;
pub mod stream;
mod thinking;
mod transcript;
mod turn_fold;
mod turn_usage;
pub use scan::ScanDone;
use reply_fingerprint::ReplyFingerprint;
use frank_runtime::panel::Rosters;
use retry::Retry;

pub use asks::AskPrompt;
pub use panel::{PanelLimits, Sidebar, session_listings, session_listings_landed};
pub use picker::{
    BodyMatch, Pick, PickRow, RenameDraft, SessionPick, SessionScope, SessionSort, TreeMove,
    preview_key,
};

pub use attachments::{Clipboard, read_clipboard};
pub use footer::{BtwCard, thinking_label};
pub use input::Overlay;
pub use rows::Rows;
pub use session::ChildMark;
pub use session_usage::{SessionUsage, UsageTotals, session_usage};
pub use transcript::{clock_hms, user_text};

impl ChatState {
    /// Reads this chat's decision-model calls from `archive`, the session archive the decision
    /// backend writes, and draws them on the Decisions card beside the rules. `None` draws no
    /// decision-model line; a regex or code decision still draws from its rule fire.
    pub fn set_decisions_archive(&mut self, archive: Option<PathBuf>) {
        self.decisions_archive = archive;
    }
}
