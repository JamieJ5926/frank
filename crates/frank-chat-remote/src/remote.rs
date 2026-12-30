//! The chat scene's one client of the daemon: [`RemoteChat`] answers every call the scene makes on
//! `frank_runtime::Chat`, by sending the wire a command and mirroring what it reads back.
//! The scene keeps its method names, so a scene file changes a type and the calls that became
//! awaits, and nothing else.
//!
//! The mirror is the seam's whole design: one `mirror` request returns the session's identity, its
//! model and level, its entries, messages and fork rows, its jobs and the model catalog, and every
//! synchronous accessor reads that copy. A mutation or a finished turn refreshes it, so a read is
//! never a round trip and the scene never holds two sources of truth for one fact.
//!
//! An outside chat holds a `RefCell` borrow of its in-process session across awaits, on one thread.
//! Every borrow is a `try_borrow`, so an overlap is a refusal, never a panic.
//!
//! Source: old Frank `crates/frank_chat/src/host.rs` (the seam between the loop and the scene, and
//! the local mirror behind it). Only the seam shape is lifted: the wire is `frank_rpc::protocol`,
//! the commands are `RpcCommand`, and no old Frank `Chat` type comes across.

#![allow(clippy::await_holding_refcell_ref)]

mod attach;
mod commands;
mod connection;
mod outside;
pub use commands::{CloneOutcome, PreviewLine, SessionPreviewReply, SessionSearchReply, approvals_on};
pub use connection::{DAEMON_DRAINING, SLOW_NOTE, not_opened};
mod decode;
mod redial;

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use frank_session::session::{PromptReceipt, SessionEntry};
use frank_tools_lanes::host::AskSender;
use frank_rpc::commands::open::OpenRequest;
use frank_rpc::host::Host;
use frank_rpc::port::SkippedChoice;
use frank_rpc::protocol::BtwOutcome;
use frank_rpc::protocol::Capabilities;
use frank_rpc::protocol::MirrorParts;
use frank_rpc::protocol::TranscriptWindow;
use frank_types::{AgentEvent, Call, InputModality, Message};
use frank_types::{Answer, Rates};
use serde::Deserialize;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

/// What reaches an idle chat from the daemon.
pub enum Idle {
    /// Background work settled and the daemon started a wake turn with these notices.
    Wake(Vec<Message>),
    /// An agent event no turn of this chat is reading.
    Event(Box<AgentEvent>),
    /// The daemon moved this chat's conversation to another session or generation. The caller
    /// reattaches outside the idle wait, which any other wake of the loop can cut short.
    Replaced(String),
    /// Another client started a turn on this session. The caller follows it with `follow_wake`.
    Followed,
    /// The daemon closed a question this idle client has open, so its picker must drop. It also
    /// means the connection closed on the first idle wait, so the loop arms the redial.
    AskClosed,
}

/// The steering messages and follow-ups the session has queued, oldest first, after another client
/// changed them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedMessages {
    pub steers: Vec<String>,
    pub follow_ups: Vec<String>,
}

/// One chat session, on the daemon. The scene holds it as a `RemoteChat`, a shared handle, so the
/// redial task on the scene's `LocalSet` can own a clone.
pub type RemoteChat = Rc<ChatInner>;

/// Where this chat's turns run: on the daemon, or in this process on a session the chat writes itself.
pub enum Turns {
    Daemon,
    Outside(crate::env::OutsideHandle),
}

/// What a wire call answers when this chat has no daemon connection.
const DAEMON_AWAY: &str = "the daemon is away: this chat runs its turns outside it";

/// What a session command answers in a chat whose turns run outside the daemon, connected or not.
const OUTSIDE_PLACEMENT: &str = "this does not work in a chat whose turns run outside the daemon (chat.placement = \"outside\")";

/// The state behind a `RemoteChat`.
pub struct ChatInner {
    /// The daemon connection, absent for a chat that runs its turns outside the daemon. It is dialled
    /// again on the first wire call after the daemon comes back.
    host: OnceCell<Host>,
    feed_none: tokio::sync::watch::Receiver<frank_rpc::host::FeedDocument>,
    turns: Turns,
    /// The outside sends alive now, counted from the call until its future returns or is dropped.
    /// A turn has no run token until its model request, so `turn_running` alone misses its start.
    outside_sends: Cell<usize>,
    /// The picker's reads of an outside chat's in-process session. Each holds a borrow of it, so
    /// `/new` aborts them first.
    picker_reads: RefCell<Vec<tokio::task::AbortHandle>>,
    /// The socket the connection came from, which a rejoin dials again.
    socket: PathBuf,
    link: Cell<Link>,
    /// Set while a redial task runs, so the loop's tick starts one redial at a time.
    redialing: Cell<bool>,
    /// Bumped by each inline attach that takes the chat, so a redial that started before it stops.
    takeovers: Cell<u64>,
    /// The three answers the client resolves from its own settings rather than the wire. The daemon
    /// reads the same files, so the values agree without a round trip.
    local: Local,
    trust_override: Option<bool>,
    mirror: RefCell<Mirror>,
    /// The daemon's `provider/id` model selector from the last refresh that succeeded, `None` when
    /// that refresh named no provider. A fresh session opens on it, so a bad adopt never sets it.
    selector: RefCell<Option<String>>,
    /// The transcript views this client is drawing. A `mirror` request asks only for these, so a
    /// view that is not on screen costs no bytes and no decode.
    wants: Cell<MirrorParts>,
    /// The attach window the first mirror after an attach asks for. `mirror_line` sends it and
    /// clears it, so only that mirror carries a budget.
    next_mirror_budget: Cell<Option<usize>>,
    /// The session and generation the mirror was built from. A status naming another session, or a
    /// generation this client did not adopt, means the daemon moved the conversation under it.
    attached: RefCell<Attached>,
    /// A turn the last attach snapshot found running: one another client started, or the turn the
    /// next daemon resumed after a handover cut this chat's own. It started before this chat
    /// subscribed, so no `TurnStarted` will announce it; the idle wait hands it back once to be
    /// followed.
    joined_mid_turn: Cell<bool>,
    /// Set once a rejoin has sent the warning that the daemon is down, so one outage warns once; a
    /// rejoin that ended in a refusal keeps it set. A rejoin that joins clears it.
    warned_outage: Cell<bool>,
    /// When the current outage's first lost dial was, so the reattach wait runs from the outage and a cancelled
    /// rejoin does not restart it. It also marks that the close was already woken (`Idle::AskClosed`),
    /// so later idle waits hold. A rejoin that joins clears it.
    outage_started: Cell<Option<Instant>>,
    /// Notices this client raises itself (a reconnect while a session opens, a busy daemon, a failed
    /// open). `take_warnings` drains them. A daemon session-wide warning goes to `warning_sink` instead, so
    /// the chat shows it at once. A rejoin's notice is in `rejoined`, which the chat draws.
    warnings: RefCell<Vec<String>>,
    /// Where a daemon session-wide warning goes, so the idle chat shows it at once. Without one,
    /// the warning is dropped.
    warning_sink: RefCell<Option<UnboundedSender<String>>>,
    /// The change note this process already printed, so a later rejoin does not repeat it.
    shown_change_note: RefCell<Option<String>>,
    /// The daemon this connection reached, from its status. A rejoin compares it with the one it had: another
    /// daemon is a restart, the same is a reconnect.
    daemon: RefCell<Option<DaemonId>>,
    /// What the last rejoin left for the chat to draw, taken by the caller that drew the rejoin.
    rejoined: RefCell<Option<Rejoin>>,
    /// The number the next submission id is minted from. A submission the daemon accepted carries
    /// it back on `submitted`, so the row the user drew is retired by id.
    next_submission: RefCell<u64>,
    /// Submissions the daemon echoed and no caller has claimed yet: the client id and the text the
    /// user message landed as.
    landed: RefCell<Vec<(String, String)>>,
    /// Broadcasts a `!` bash run read and did not handle; the next idle or turn read takes them first, in arrival order.
    parked: RefCell<VecDeque<frank_rpc::host::Broadcast>>,
    /// `Some` after a switch, while queued broadcasts can repeat what the new mirror holds; `true`
    /// while the message the stream is on is such a repeat, so its updates are dropped.
    replayed: Cell<Option<bool>>,
    /// The picker the daemon's asks go to, `None` when no picker is attached.
    ask_sink: RefCell<Option<AskSender>>,
    /// The asks the picker holds, by the daemon's number for each. Another client answering one
    /// settles it, and the daemon's `ask_closed` drops that ask's waiter so the picker sees its
    /// reply closed.
    open_asks: RefCell<HashMap<u64, OpenAsk>>,
    /// Where a `/btw` side question's end goes. A question answers through the session's
    /// broadcast, so the scene's turn loop and its idle loop read it here rather than from a reply.
    btw_sink: RefCell<Option<UnboundedSender<BtwOutcome>>>,
    /// Where another client's change to the session's queues goes, so this scene draws the same
    /// queued rows. The turn loop reads it beside the agent events.
    queue_sink: RefCell<Option<UnboundedSender<QueuedMessages>>>,
    /// Where the daemon's `RefreshBuild` goes, so the chat restarts onto the installed build.
    build_sink: RefCell<Option<UnboundedSender<()>>>,
    /// Where the daemon's `LookChanged` goes, so a studio write reaches the chat before its next look poll.
    look_sink: RefCell<Option<UnboundedSender<()>>>,
    /// The running build's sha, sent with `attach` so the daemon knows which build this chat runs.
    build: Option<&'static str>,
    /// Answers the picker gave, under the ask number each one answers, on their way to the daemon.
    answered_tx: UnboundedSender<(u64, Vec<Answer>)>,
    answered_rx: tokio::sync::Mutex<UnboundedReceiver<(u64, Vec<Answer>)>>,
    /// How to start the daemon again, `None` where the chat has no daemon of its own to start.
    relaunch: Option<Relaunch>,
    /// The peer machine's daemon this chat is attached to, `None` on the local daemon.
    peer: RefCell<Option<Peer>>,
    /// The local session id the chat left behind when it attached to a peer, so `/attach local`
    /// returns to it.
    home: RefCell<Option<String>>,
    /// The request this chat was opened with, which a fresh session after a cut connection keeps
    /// its launch flags from. `None` for a chat attached without one.
    launch: Option<OpenRequest>,
    /// The daemon's capabilities from the last hello this chat answered, `None` before one.
    capabilities: RefCell<Option<Capabilities>>,
    /// The minor the daemon on this connection named at its hello, 0 before one.
    daemon_minor: Cell<u32>,
    /// Whether the feed subscription on this connection asks the daemon for the process list (the Devices tab).
    process_list: Cell<bool>,
    /// The lanes whose reply text that subscription carries.
    viewed: RefCell<BTreeSet<String>>,
    /// How many characters of the end of every other lane's it carries (`Subscribe.reply_chars`).
    reply_chars: Cell<usize>,
}

/// A pick in flight: the daemon switching the session and building the mirror on a task of its own,
/// so the chat's loop keeps drawing and reading keys while it runs.
pub struct SwitchJob(tokio::task::JoinHandle<Result<Switched>>);

/// An open ask's closer, and the task that waits on the picker's reply until it closes.
type OpenAsk = (
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
);

/// What a finished pick answers with: the mirror the task read, and the session the daemon named
/// when the file it was asked for is a session it already runs.
pub struct Switched {
    mirror: Result<Box<Mirror>>,
    session: Option<String>,
}

/// Where the connection to the daemon stands. `Reconnecting` is the time a rejoin runs. `Down` is a
/// rejoin still redialling after its reattach wait; the chat stays up while it dials. A closed
/// connection is read off the connection itself, so it is never recorded twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Attached,
    Reconnecting,
    Down,
}

/// Starts one background redial of a cut connection. The loop calls this on every pass, and the task
/// it spawns runs `rejoin`, which publishes the link through `link` and warns once past the reattach
/// wait. Nothing here waits, so the caller never waits on a dial. It needs a `LocalSet`: the task
/// holds a clone of the chat, which is not `Send`.
pub fn start_redial(chat: &RemoteChat) {
    if !chat.cut() || chat.attached.borrow().session.is_none() || chat.redialing.replace(true) {
        return;
    }
    let task = Rc::clone(chat);
    // The count is read now, so an attach that takes the chat before this task first runs still supersedes it.
    let takeover = chat.takeovers.get();
    tokio::task::spawn_local(async move {
        let joined = task.rejoin_from(takeover).await;
        task.redialing.set(false);
        // A refused rejoin leaves the link cut, and the loop's next redial is spaced by the settings pause.
        // The warning goes once per outage: `warned_outage` stays set until a rejoin joins.
        if let Err(error) = joined
            && !task.warned_outage.replace(true)
        {
            task.send_warning(format!("rejoining the daemon: {error:#}"));
        }
    });
}

impl ChatInner {
    /// The pause the chat waits before its first redial of an outage: `daemon.redialPauseMs`.
    pub fn redial_pause(&self) -> Duration {
        self.local.redial_pause
    }
    /// The longest pause between two redials: `daemon.redialMaxPauseMs`.
    pub fn redial_cap(&self) -> Duration {
        self.local.redial_cap
    }
}

/// The peer machine's daemon this chat is attached to, when it is not the local one. The token
/// is sent in the hello and never printed, logged or stored anywhere else.
#[derive(Debug, Clone)]
pub struct Peer {
    /// The machine's name, as its `[machines.<name>]` row names it.
    pub name: String,
    /// The `ip:port` the peer daemon answers TCP on.
    pub addr: String,
    /// That machine's host token, read from the file its row's `tokenFile` names.
    pub token: String,
}

/// What a chat needs to start the daemon again after it lost its own.
pub struct Relaunch {
    pub paths: frank_rpc::daemon::DaemonPaths,
    pub limits: frank_rpc::daemon::Limits,
    pub timeout: Duration,
    pub auto_start: bool,
    pub runtime: Arc<dyn crate::env::ChatRuntime>,
}

/// The session a connection is attached to and the generation of the snapshot its mirror came
/// from.
#[derive(Debug, Default)]
struct Attached {
    session: Option<String>,
    generation: u64,
}

/// What the client answers from settings instead of from the daemon.
#[derive(Debug, Clone)]
pub struct Local {
    pub panel: frank_settings::panel::PanelSettings,
    pub reload: frank_settings::Reload,
    pub branch_summary: frank_settings::session::BranchSummarySettings,
    pub chars_per_token: u64,
    /// The built-in slash command names this client answers itself, sent with each `mirror`.
    pub builtin: Vec<&'static str>,
    /// How long a chat whose daemon went away dials for another before it shows the link as down:
    /// twice `daemon.startTimeoutMs`, one start of its own and one for a replacement's. The dial
    /// goes on after that; it never gives up.
    pub reattach_wait: Duration,
    /// The pause before a cut chat's next try at the daemon, doubled per try: `daemon.redialPauseMs`.
    pub redial_pause: Duration,
    /// The longest such pause: `daemon.redialMaxPauseMs`.
    pub redial_cap: Duration,
    /// How long a chat's first mirror retries while the daemon refuses it as busy:
    /// `daemon.attachRetrySecs`.
    pub attach_retry: Duration,
    /// How long an open waits for a daemon after its connection is cut: `daemon.startTimeoutMs`.
    pub open_wait: Duration,
    /// The attach window's byte budget the chat asks for: `rpc.attachMaxBytes`. The daemon's
    /// `window_budget` decides what it grants.
    pub attach_max_bytes: usize,
    /// The depth each queue of the connection's host is bounded by: `daemon.subscriberQueueDepth`.
    pub subscriber_queue_depth: usize,
}

/// The daemon a connection reached, from `daemon status`: its pid, its build, and when its process started.
/// The start stamp is captured once per process, so a daemon that re-execs in place, keeping its pid and
/// build, is another daemon. `0` is a daemon that omitted the stamp, which means unknown.
#[derive(Debug, Clone, PartialEq)]
struct DaemonId {
    pid: u32,
    build: String,
    started_unix_ms: u64,
}

/// What a rejoin leaves for the chat to draw: the change note the update wrote, whether the daemon is another
/// process or build than the one the chat had, whether an Esc pressed during the rejoin stopped the daemon's
/// turn once the connection was back, and whether the daemon still runs a turn (the attach snapshot's
/// `status.turn`), which decides the in-flight calls of the turn the rejoin cut.
#[derive(Debug, Clone, PartialEq)]
pub struct Rejoin {
    pub note: Option<String>,
    pub restarted: bool,
    pub stopped: bool,
    pub running: bool,
}

/// What the mirror holds. Every field but `queued` comes from the daemon's `mirror` reply, so the reader
/// has one place to ask where a value came from.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Mirror {
    #[serde(default)]
    session: SessionRow,
    #[serde(default)]
    model: ModelRow,
    #[serde(default)]
    thinking: ThinkingRow,
    context_window: Option<u64>,
    chain: Option<String>,
    #[serde(default)]
    messages: Vec<Message>,
    /// Where `messages` starts in the transcript: the messages before it are not loaded here.
    #[serde(default)]
    window: TranscriptWindow,
    /// The same for `entries`.
    #[serde(default)]
    entries_window: TranscriptWindow,
    /// The branch's entries that are not messages: the compactions, the goal, the labels and the
    /// other controls a pick replays without the transcript.
    #[serde(default)]
    control: Vec<SessionEntry>,
    /// The branch's `task` and `todo` tool results, which the rosters fold.
    #[serde(default)]
    roster: Vec<Message>,
    /// The branch's messages, windowed like `messages`. `branch_window` says where they start.
    #[serde(default)]
    branch_messages: Vec<Message>,
    #[serde(default, rename = "branchWindow")]
    branch_window: TranscriptWindow,
    #[serde(default)]
    entries: Vec<SessionEntry>,
    #[serde(default)]
    fork_messages: Vec<ForkRow>,
    leaf_id: Option<String>,
    /// Earliest timestamp among the branch's context heads, read by the daemon from its loaded
    /// session. Absent from an older daemon, whose client reads the session file instead.
    #[serde(default)]
    branch_floor_ms: Option<i64>,
    last_call: Option<Call>,
    #[serde(default)]
    jobs: Vec<JobRow>,
    #[serde(default)]
    running_jobs: usize,
    /// Running child agents and plain background jobs, services excluded. Absent from an older
    /// daemon: read as 0.
    #[serde(default)]
    running_work: usize,
    /// When this mirror arrived. `skip`: the wire carries no time; the client stamps it, so a
    /// job's elapsed seconds never crosses a clock boundary between the two machines.
    #[serde(skip)]
    received: Option<Instant>,
    /// The queued steers and follow-ups the attach snapshot carried, oldest first; `None` until an
    /// attach sets it; a refresh keeps it; the draw takes it once (`take_queued`).
    #[serde(skip)]
    queued: Option<(Vec<String>, Vec<String>)>,
    #[serde(default)]
    extension_commands: Vec<ExtensionRow>,
    #[serde(default)]
    models: Vec<ChoiceRow>,
    #[serde(default)]
    catalog: Vec<ChoiceRow>,
    /// The daemon's left-out `models.toml` rows. Absent from an older daemon: read as none.
    #[serde(default)]
    skipped_models: Vec<SkippedChoice>,
    #[serde(default)]
    model_roles: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    seat_roles: Vec<String>,
    session_dir: Option<PathBuf>,
    #[serde(default)]
    hooks: Vec<frank_panel_wire::HookInfo>,
    extensions: Option<frank_panel_wire::ExtensionsView>,
    #[serde(default)]
    thinking_levels: Vec<String>,
    #[serde(default)]
    magic_words: Vec<String>,
    default_model: Option<ChoiceRow>,
    #[serde(default)]
    plan: bool,
    #[serde(default)]
    advisor: bool,
    #[serde(default)]
    goal: GoalRow,
    #[serde(default)]
    vibe: bool,
    #[serde(default)]
    fast_mode: bool,
    #[serde(default)]
    templates: Vec<TemplateRow>,
    #[serde(default)]
    skills: Vec<ExtensionRow>,
    receipt: Option<PromptReceipt>,
}

/// The goal bounds the daemon's settings hold.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoalRow {
    max_rounds: u32,
    max_turns: u32,
    /// Absent from a daemon older than `goal.maxTokens`, which had no cap: read as 0.
    #[serde(default)]
    max_tokens: u64,
    /// Absent from a daemon older than `goal.maxIdleRounds`: read as 0, so the idle end is off.
    #[serde(default)]
    max_idle_rounds: u32,
    done_check: String,
    done_check_timeout_secs: u64,
    #[serde(default)]
    background_wait_secs: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionRow {
    id: Option<String>,
    file: Option<PathBuf>,
    name: Option<String>,
    approval_session: Option<String>,
    parent_session: Option<String>,
    leaf_seq: Option<usize>,
    #[serde(default)]
    tombstones: Vec<Tombstone>,
}

/// A session file line the store skipped, as the mirror carries it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Tombstone {
    pub line: usize,
    pub reason: String,
}

#[derive(Debug, Default, Deserialize)]
struct ModelRow {
    provider: String,
    id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThinkingRow {
    reasoning: bool,
    level: String,
    #[serde(default)]
    cache_notes: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForkRow {
    id: String,
    text: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobRow {
    id: String,
    command: String,
    /// `job` or `service`; a daemon older than the field sends none.
    #[serde(default)]
    kind: String,
    mode: Option<String>,
    running: bool,
    exit_code: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    output_path: PathBuf,
    wall_secs: f64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExtensionRow {
    name: String,
    #[serde(default)]
    description: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TemplateRow {
    name: String,
    #[serde(default)]
    description: String,
    argument_hint: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChoiceRow {
    pub provider: String,
    pub id: String,
    /// A catalog row carries its display name; `defaultModel` names the row it starts on.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub window_tokens: u64,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default)]
    pub cost: Rates,
    #[serde(default)]
    pub input: Vec<InputModality>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub accounts: Vec<String>,
}

/// How a chat opens: the daemon socket, and what the daemon should open or attach.
pub struct Connect {
    pub socket: PathBuf,
    pub open: OpenRequest,
}

/// A `/resume` row off the wire.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListingRow {
    path: String,
    id: String,
    name: Option<String>,
    first_message: String,
    message_count: usize,
    activity_ms: u64,
    created_ms: u64,
    project: String,
    kind: String,
    #[serde(default)]
    is_lane: bool,
}
