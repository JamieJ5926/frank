//! The chat loop. One task drives the terminal, the keys and the agent turn. The agent is not `Send`,
//! so a turn is awaited inside the loop, never spawned.

use std::cell::Cell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::remote::{Idle, Link, RemoteChat as Chat, SwitchJob};
use anyhow::{Context, Result, bail};
use frank_config::app::AppDoc;
use frank_headless::run::expand_chat_mentions;
use frank_settings::fx::FxPresetsSettings;
use frank_settings::{
    self, Settings,
    chat::BusyEnter,
};
use frank_tools_lanes::tools::ask::AskRequest;
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::protocol::MirrorParts;
use frank_tui::autocomplete::CombinedAutocompleteProvider;
use frank_tui::fx::{CardLoop, FxSurface};
use frank_tui::osc::{ProgramStatus, ProgramStatusReporter};
use frank_tui_chat::chat::footer::PoolCounts;
use frank_tui_chat::chat::{Look, Viewport};
use frank_types::BuildId;
use frank_panel_wire::{
    DeviceInfo, MachineInfo, PanelState, PoolVerdict, PoolView, SessionPhase, SessionRowView,
};
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use tokio::sync::mpsc;
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;

use super::bash;
use super::cmd_info;
use super::cmd_model;
use super::cmd_session;
use super::cmd_tree;
use super::commands::catchup;
use super::commands::entries;
use super::commands::thinking::ThinkingLevels;
use super::input;
use super::journal_watch::JournalWatch;
use super::look_watch::LookFiles;
use super::loop_mode::{ActiveLoop, LoopLimits};
use super::prefs::ChatPrefs;
use super::quit_confirm::QuitConfirm;
use super::refresh;
use super::state::{ChatState, Overlay, PanelLimits, Pick, ScanDone, TreeMove, digest};
use frank_runtime::goal::Goal;

use feed::Feed;
use frank_tui::terminal;
mod agent_cancel;
mod ask;
mod btw;
pub(crate) mod clock;
pub(crate) mod feed;
mod first_start;
mod git_watch;
mod goaling;
mod held_lines;
mod home;
mod idle_frame;
mod hide_thinking;
pub(crate) mod keys;
mod looping;
mod models_cache;
mod notice;
pub mod sidebar_feed;
pub(crate) mod panel;
mod parts;
mod plan;
pub(crate) mod popup_keys;
mod reload;
mod render;
mod restart;
pub(crate) mod slash;
pub(crate) mod stall;
mod starting;
mod startup;
mod tabs;
mod tails;
mod theme;
mod trace;
mod tree;
mod tsp_events;
mod redial;
mod wake;

pub(in crate::app) use clock::{due_at, frame_timer};
pub(in crate::app) use idle_frame::fx_deadline;
pub(in crate::app) use git_watch::read_status;
use git_watch::{GitWatch, git_done};
use held_lines::Held;
use models_cache::ModelsCache;
use restart::{Cause, Probe, Why, probe_done, restart_ready};
pub use startup::run_chat;
pub(in crate::app) use trace::start_trace;
use trace::tracing;
pub(in crate) use tree::Hold;
pub(in crate) use wake::Next;
pub(crate) use wake::Flow;
pub(in crate::app) use wake::{Prompt, Waiting, copy_done, info_done};
use wake::{PeerPollDone, Woken, feed_next, info_url, providers_done, switch_done, usage_done};

/// The top bar's pool counts from the daemon feed's pool view. With no tally (an older daemon) there
/// are no counts and no pill. `None` verdict is the daemon's unset refill verdict.
fn pool_counts(pool: &PoolView) -> Option<PoolCounts> {
    Some(PoolCounts {
        running: frank_rpc::running::from_wire(pool.tally.as_ref()?),
        verdict: match &pool.verdict {
            None => None,
            Some(PoolVerdict::Go) => Some(Ok(())),
            Some(PoolVerdict::Hold { reason }) => Some(Err(reason.clone())),
        },
    })
}

/// One chat session. The turn future borrows `chat`, so the session awaits it here, never spawns it.
pub(in crate) struct Ui<'a> {
    pub(in crate) app: &'a AppDoc,
    pub(in crate) agent_dir: &'a Path,
    /// Owned, so `apply_theme` can replace them after a `/settings` theme pick.
    pub(in crate) prefs: ChatPrefs,
    pub(in crate) look: Look,
    /// Owned, so a `/reload` can replace its command table in place.
    provider: CombinedAutocompleteProvider,
    pub(in crate) cancel: &'a CancellationToken,
    /// The process is ending: the chat detaches instead of cancelling the turn.
    leaving: &'a CancellationToken,
    /// Set when the chat quits while a reply runs, so the exit says the daemon keeps it.
    reply_kept: &'a Cell<bool>,
    pub(in crate) state: ChatState,
    /// The chat handle, for the session dir the sidebar's Recent rows list.
    pub(in crate) chat: Chat,
    asks: mpsc::UnboundedReceiver<AskRequest>,
    /// How often the approval journal is read for held calls, from `approvals.pollMs`.
    pub(in crate) approvals_poll: Duration,
    /// How often the approval journal is read while this chat is idle, from `approvals.idlePollMs`.
    pub(in crate) approvals_idle_poll: Duration,
    /// How long the editor's keyboard-protocol query waits, from `chat.keyboardQueryTimeoutMs`.
    keyboard_query_timeout: Duration,
    /// Whether the startup probe asks for the TSP native surface, from `chat.nativeSurface`.
    native_surface: bool,
    /// Set when a Tern event submits the composer. The idle loop takes it as the Enter a typed Enter is.
    tern_submit: bool,
    /// Tern events the drain holds, in wire order: an edit waits here for its marker key, with the events after it.
    tern_held: VecDeque<frank_tui::tsp_flow::TspEvent>,
    /// Set when a Tern `earlier` action asks for the older page. `render` starts the load, since only it has the chat.
    tern_earlier: bool,
    /// Whether the chat reports its run state to the terminal with OSC 7501, from `chat.programStatus`.
    program_status: ProgramStatusReporter,
    /// The settled status of the last turn: Done, Error after a failed turn, Idle after an interrupted
    /// one. It shows when no ask, approval or turn holds the status.
    program_settled: ProgramStatus,
    /// The largest run of unbracketed keys one paste may hold, from `tui.keyBurstMaxBytes`.
    key_burst_max_bytes: usize,
    /// The most characters a typed burst may hold before it becomes one paste, from
    /// `tui.pasteMarkerChars`.
    paste_marker_chars: usize,
    /// When the approval journal is read next. A stored deadline, like `hub_at`. `None` while the chat is
    /// idle and `journal` is open: the watch wakes the loop on each change instead.
    approval_at: Option<tokio::time::Instant>,
    /// The approval journal's directory watch, opened at startup and again after /reload; it covers a
    /// missing directory through its nearest existing ancestor. `None` only when it cannot be watched at
    /// all, and then `approval_at` keeps its timer.
    journal: Option<JournalWatch>,
    /// Whether the last read of the approval journal failed, so the failure shows once.
    approval_warned: bool,
    /// The background poll of a peer daemon's approval tickets, while one is in flight.
    peer_poll: Option<JoinHandle<PeerPollDone>>,
    pub(in crate) thinking_levels: ThinkingLevels,
    /// The mirror stamp the popup's command table was built from.
    commands_stamp: Option<std::time::Instant>,
    pub(in crate) terminal: terminal::Tui,
    /// How often a job or the open panel takes a snapshot.
    sample: Duration,
    /// `chat.stallMs`: a loop turn whose slowest phase exceeds this writes one `stall` line.
    stall_ms: u64,
    /// `chat.layoutLogPerMinute`: the cap on `hud geometry` and `terminal size` lines in chat.log
    /// per minute. `0` writes none.
    layout_log_per_minute: u64,
    /// Phases of the turn in progress. `render` flushes them into one stall line.
    phase_input_ms: u128,
    phase_daemon_ms: u128,
    phase_layout_ms: u128,
    phase_paint_ms: u128,
    /// Event kind for the turn in progress. Empty means the flush names `render`.
    stall_event: String,
    /// Set while a caller will flush after `render`, so one turn writes one stall line.
    hold_stall: bool,
    /// What the last spinner or activity frame drew: the glyph indexes, the status row's frame, the busy
    /// seconds, the retry wait and an open ask. A tick whose key is unchanged draws nothing.
    last_tick_key: Option<(u32, u32, u32, i64, bool, bool)>,
    /// When the last snapshot was taken, and the phase it saw.
    panel_last: Option<(Instant, SessionPhase)>,
    /// The mode, selected tab and column tab the last snapshot was taken for: a change publishes at once.
    panel_shown: Option<panel::PanelShown>,
    /// The Settings tab's rows, kept between snapshots. A reopen or tab change refreshes them.
    settings_rows: Option<Vec<frank_panel_wire::SettingView>>,
    /// Whether the last snapshot showed a job running.
    jobs_running: bool,
    /// Whether the sample gate held the last daemon feed document. A held document is drawn at the
    /// next sample, so an idle chat never keeps the rows of a document it has already received.
    feed_held: bool,
    /// The last snapshot. The in-terminal panel draws from it.
    document: Option<PanelState>,
    /// The last machine reading the daemon feed carried, shown by the machine tab.
    machine: Option<MachineInfo>,
    /// The Models tab's catalog and role rows, and when they were read.
    models: ModelsCache,
    /// The last devices the daemon feed carried, shown by the devices tab.
    devices: Option<Vec<DeviceInfo>>,
    /// The Agents tab's where-it-runs counts, from the daemon's lanes and the build slot's `wait.log`.
    where_runs: Option<frank_panel_wire::WhereRuns>,
    /// The daemon's whole lane roster, carried by the same feed document: every lane every session
    /// holds, a `frank lane spawn` lane included, which the chat's own lane tree never carries.
    daemon_lanes: Vec<frank_panel_wire::LaneInfo>,
    /// The daemon's registered root chats, carried by the same feed document. Each is an Agents row of its own.
    daemon_roots: Vec<frank_panel_wire::SessionRowView>,
    /// The daemon's waiting turns, lane admission waits and build-slot waiters, carried by the same
    /// feed document. The chat's own steering and follow-ups are not here: the chat draws those.
    daemon_queue: Vec<frank_panel_wire::QueueItemView>,
    /// The daemon feed the chat selects on. It runs whenever the chat does.
    feed: Arc<feed::Latest>,
    /// The profile name the daemon reports, received once it is read. `None` before the report starts and after it lands.
    profile: Option<tokio::sync::oneshot::Receiver<String>>,
    /// The panel's listen address, log, agent folder and probe timeout, until the first frame starts the probe.
    panel_start: Option<(String, PathBuf, PathBuf, Duration)>,
    /// The panel probe, run on a blocking thread; its notice or warning lands when it ends.
    panel_task: Option<JoinHandle<Result<String, String>>>,
    /// The clipboard write a /copy started, on a blocking thread.
    pub(in crate) copy_task: Option<JoinHandle<Result<(), String>>>,
    /// A `/resume` pick in flight: the daemon switching the session and building its mirror, which
    /// runs beside the loop so keys pressed during it are answered.
    switching: Option<SwitchJob>,
    /// The session tabs the last frame drew, as (rect, session id), in drawing order. A tab press or
    /// tab key reads them.
    tab_places: Vec<(Rect, String)>,
    /// What waits for the reply to end: built-in lines that stop or queue behind it, and choices that
    /// move the chat. The idle loop runs them in order, never as steering.
    waiting: VecDeque<Waiting>,
    /// The lines waiting for the link, in the order they were typed: a line sent while a compaction
    /// held the chat, one held while the link was down, and one a draining daemon refused. One queue
    /// keeps that order, kept by each line's `line` number; a second queue would send a later refusal
    /// before an earlier held line.
    held: Vec<Held>,
    /// The number the last line sent took, from `line_seq`. A line a drain refuses goes back into
    /// `held` at this number, so the refusal's late arrival does not reorder it.
    line_seq: u64,
    /// The number of the line the turn now starting sends, taken from `line_seq` when the line is
    /// committed to a turn and read by the drain refusal path.
    sending_line: Option<u64>,
    /// When a refused line may go out again: the redial pause after its last refusal, so a draining daemon is not asked at once.
    resend_at: Option<std::time::Instant>,
    /// Set once a drain's refusal has drawn its status line, so a drain that refuses the same line again
    /// draws no second one. Cleared when nothing is held for the next image.
    drain_noted: bool,
    settings_reload_pending: bool,
    /// Set when a turn follow was left for a mid-turn `/restart`. A restart that then fails or is
    /// cancelled leaves the daemon turn running, so the next pass rejoins the session and follows
    /// it again; a restart that execs never returns to clear it.
    refollow: bool,
    /// The `/mcp`, `/accounts`, `/usage`, `/seats` or `/login` report running on a task.
    pub(in crate) info_task: Option<JoinHandle<cmd_info::Output>>,
    /// The end of every `/btw` side question the daemon answers. A question runs beside the turn,
    /// so its answer arrives here rather than as the reply to a command.
    btw: mpsc::UnboundedReceiver<frank_rpc::protocol::BtwOutcome>,
    /// The answers of the `@` file lookups that run off the UI thread.
    scan: mpsc::UnboundedReceiver<ScanDone>,
    /// The library warning lines the chat's warning sink receives while it owns the screen.
    warnings: mpsc::UnboundedReceiver<String>,
    /// The sender a Ctrl+V clipboard read sends its result on, from its blocking thread.
    paste_tx: mpsc::UnboundedSender<Result<crate::state::Clipboard, String>>,
    /// The clipboard reads a Ctrl+V started, received by the idle loop and the turn loop.
    paste: mpsc::UnboundedReceiver<Result<crate::state::Clipboard, String>>,
    /// Another client's change to the session's queues, which the turn loop draws as this scene's
    /// own queued rows.
    queue: mpsc::UnboundedReceiver<super::remote::QueuedMessages>,
    /// The daemon's `RefreshBuild`: a restart onto the installed build, the same probe the watch runs.
    build_refresh: mpsc::UnboundedReceiver<()>,
    /// The daemon's look-reload: apply the look now instead of at the next `chat.lookPollMs` tick.
    look_wake: mpsc::UnboundedReceiver<()>,
    /// The sign-in URLs the running `/login` sends.
    pub(in crate) info_urls: Option<mpsc::UnboundedReceiver<String>>,
    /// The sender of the lines a running `/login` waits for: a composer line goes here, not to the chat.
    pub(in crate) info_paste: Option<mpsc::UnboundedSender<String>>,
    /// The `--session-dir` the chat runs with, which `/usage` reads as `frank usage` does.
    pub(in crate) session_dir: Option<PathBuf>,
    /// The panel's size limits, from `[panel]`.
    limits: PanelLimits,
    /// The side panel tabs the settings name, as registry ids, in strip order.
    panel_tabs: Vec<String>,
    /// The `panel.tabGroups` the settings name, read at start with `panel_tabs`.
    panel_tab_groups: Vec<usize>,
    /// Where the machine's gate records live, from `[gate]`: the Gates tab reads them.
    gate: frank_settings::gate::GateSettings,
    /// The loaded settings snapshot at start, borrowed from the startup `Setup`: the Gates tab
    /// reads its `gate.root`/`gate.slotDir` effective values (home-derived when `gate.home` is set)
    /// from it through `frank_settings::gate::derived_value`.
    loaded_settings: &'a Settings,
    /// The settings the chat read at start. The where-it-runs counts read the machine names and
    /// glyphs and `gate.slotDir` from them; those keys apply at a new process.
    settings: Settings,
    /// The footer's git segment, when the footer shows one.
    git: Option<GitWatch>,
    /// The git watch's repo folder and interval, until the first frame has drawn and builds `git`.
    git_start: Option<(PathBuf, Duration)>,
    /// Whether mouse capture is on. It is on for the whole session so the wheel scrolls the chat.
    mouse: bool,
    /// Whether a restart (user `/restart` or watched new build) is pending.
    restart: bool,
    /// Why the pending restart waits. Only read while `restart` is `Some`.
    cause: Cause,
    /// The probe a restart or a watch runs; the loop applies its result when it ends.
    probe: Option<Probe>,
    /// The watch of the installed binary, when `reloadBinary` is on and the running path is known.
    watch: Option<refresh::Watch>,
    /// Whether the update watch starts after the first frame (`binary_reload` is enabled).
    watch_start: bool,
    /// The path this chat started from, read once when `run_chat` starts, or the `current_exe()`
    /// error. `/restart` and a build refresh probe and exec it: an install renames a new file over
    /// it, and on Linux `current_exe()` then names the unlinked file.
    binary: Result<PathBuf, String>,
    /// How often the watch looks at the installed binary.
    poll: Duration,
    /// When the hub is next read for mail the root has not shown. It is a stored deadline, not one
    /// built per pass, so a key arriving first cannot keep pushing the read back.
    hub_at: tokio::time::Instant,
    /// The settings and theme files the look is read from, polled so an edit repaints the chat.
    look_files: LookFiles,
    /// When `look_files` is polled next. A stored deadline, like `hub_at`.
    look_at: tokio::time::Instant,
    /// When the activity segment's next spinner frame is due. Armed and cleared by clock::activity_deadline, so other arms' wakes do not push it back.
    activity_at: Option<Instant>,
    /// The byte budget each poll reads of a running `task` child's transcript; `0` turns the live block off.
    task_tail_bytes: u64,
    /// The least time between two polls of the running task children's transcripts (chat.taskTailPollMs).
    task_tail_poll: Duration,
    /// Whether a running task's card is pinned above the input (chat.pinTaskCard).
    pin_task_card: bool,
    /// Whether the transcript shows the messages this chat's own lanes send each other (chat.agentMessages).
    agent_messages: bool,
    /// When the running `task` children's transcripts are polled next. A stored deadline, like
    /// `look_at`: each poll sets it to the next due time.
    tail_at: tokio::time::Instant,
    /// The running build: the sha the watch compares against, and the version the resumed notice names.
    build: BuildId,
    /// Where a restart writes the snapshot of the chat state that the replacement restores.
    snapshot_dir: PathBuf,
    /// The frame clock's period, one frame per `chat.redrawFps`.
    frame: Duration,
    /// The bounds `chat.loop*` set on a `/loop`.
    loop_limits: LoopLimits,
    /// The one `/loop` that is running, if any. The idle loop waits on its deadline.
    active_loop: Option<ActiveLoop>,
    /// The goal the session works on, if any. A goal round runs through the same turn loop a typed
    /// message does.
    active_goal: Option<Goal>,
    /// Why the goal ended when it ended on something other than a handoff, for its notice.
    goal_reason: Option<String>,
    /// The turns the running goal round may take, and the turns it has taken. `None` outside a goal
    /// round.
    goal_turn_cap: Option<u32>,
    goal_turns: u32,
    /// What the last frame painted of the transcript, which turns a pointer position into a
    /// transcript position. `None` before the first frame and while the tree covers the screen.
    viewport: Option<Viewport>,
    /// The side panel as the last frame laid it out. The mouse hit-tests its rect; keys and pastes read it.
    panel_rect: Option<panel::DrawnPanel>,
    /// The last widget frame before any effect painted over it: an effect-only frame starts from it.
    frame_copy: Option<ratatui::buffer::Buffer>,
    /// Set by a resize event, cleared by the frame that wipes the screen for it. Every cell of the
    /// old frame is suspect once the terminal changes size, so that frame starts from a cleared
    /// screen rather than from whatever ratatui still believes the terminal holds.
    pub(in crate) resized: bool,
    /// Whether the left button is down on a selection, so a drag moves its head.
    selecting: bool,
    /// Whether the clipboard write running is a selection, which reports its own notice.
    pub(in crate) copying_selection: bool,
    /// The drag selection's copy confirmation and when it stops showing on the status row.
    pub(in crate) copy_flash: Option<(String, Instant)>,
    /// The child-view message the status row shows while a child is open, and when it stops showing.
    pub(in crate) child_flash: Option<(String, Instant)>,
    /// The first press of the quit key, waiting for its second.
    quit: QuitConfirm,
    /// The daemon the Agents tab's cancel key asks, the one the panel feed reads.
    pub(in crate) daemon: DaemonPaths,
    /// The lane the cancel key has asked about and is waiting on a second press for. Any other key
    /// clears it, so a confirm never outlives the row it was asked about.
    cancel_pending: Option<String>,
    /// The fx presets the ask picker's preview card resolves its preset from, as the settings last set them.
    fx_presets: FxPresetsSettings,
    /// The frame period of the preview card's loop, from `panel.fxFrameMs`.
    preview_frame: Duration,
    /// `panel.motion`. Off leaves the preview card still, the same master switch as every other effect.
    preview_motion: bool,
    /// The preview card's loop while the open ask shows a preview.
    preview_loop: Option<(String, CardLoop)>,
    /// One loop per pending tool card, keyed by card id: each plays the `fx.toolRunning` preset over
    /// the card's rows.
    running_loops: Vec<(String, CardLoop)>,
}

/// Resolves with the profile name once the daemon reports it. With no report pending it resolves to
/// `None`, which disables its select branch; a report that fails clears the receiver without a name.
async fn profile_landed(
    rx: &mut Option<tokio::sync::oneshot::Receiver<String>>,
) -> Option<String> {
    let name = rx.as_mut()?.await.ok();
    *rx = None;
    name
}

/// Resolves when the approval journal changes. With no watch open it resolves to `None`, which disables
/// its select branch.
async fn journal_changed(journal: &mut Option<JournalWatch>) -> Option<()> {
    journal.as_mut()?.changed().await;
    Some(())
}

impl Ui<'_> {
    /// Starts the work the first frame does not need: the git watch, the update watch, the daemon feed,
    /// the profile report and the panel probe. Each one's result lands in the loop, so keys are read
    /// while they run.
    fn start_after_first_frame(&mut self, chat: &Chat) {
        if let Some((cwd, every)) = self.git_start.take() {
            self.git = Some(GitWatch::new(cwd, every));
        }
        if std::mem::take(&mut self.watch_start) {
            self.watch = self.binary.clone().ok().and_then(refresh::Watch::start);
        }
        feed::subscribe(
            self.feed.clone(),
            self.settings
                .get::<frank_settings::daemon::DaemonSettings>()
                .clone(),
            frank_daemon_control::limits::limits(&self.settings, self.agent_dir),
            self.agent_dir,
            chat.is_outside(),
        );
        // A failed report leaves the profile name unset, as it always did.
        let (profile_tx, profile_rx) = tokio::sync::oneshot::channel();
        self.profile = Some(profile_rx);
        let report = chat.clone();
        tokio::task::spawn_local(async move {
            if let Ok(report) = report.profile_report().await {
                let _ = profile_tx.send(report.name);
            }
        });
        if let Some((listen, log, agent_dir, timeout)) = self.panel_start.take() {
            let build = frank_types::build_id().sha;
            self.panel_task = Some(tokio::task::spawn_blocking(move || {
                frank_panel_spawn::ensure(&listen, &log, &agent_dir, timeout, build)
            }));
        }
    }

    /// Shows the panel's start: its URL as a row notice beside the last history row, or why it did not
    /// start as a warning. A panicked probe re-raises, as the probe did when it ran on the loop.
    fn panel_started(&mut self, joined: Result<Result<String, String>, JoinError>) {
        match joined {
            Ok(Ok(url)) => {
                let notice = frank_fmt::text::fill(
                    &self.state.texts().panel_url_notice,
                    &[("url", &url)],
                );
                self.state.push_row_notice(notice);
            }
            Ok(Err(error)) => {
                self.state.push_warning(format!("warning: side panel not started: {error} (set panel.enabled = false to turn it off)"));
            }
            Err(error) => {
                if let Ok(panic) = error.try_into_panic() {
                    std::panic::resume_unwind(panic);
                }
            }
        }
    }

    /// Applies the daemon feed's session rows to the top bar's tabs. `rows` are the feed's `sessions`, or
    /// none when the feed carries none; the chat's own tab stays either way.
    fn apply_tabs(&mut self, chat: &Chat, rows: Vec<SessionRowView>) {
        let cwd = std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default();
        let current = chat.session_id().unwrap_or_default();
        self.state.set_tab_rows(
            rows,
            &cwd,
            &current,
            self.prefs.topbar_tab_scope,
            self.prefs.topbar_tab_count,
        );
    }

    async fn run(
        &mut self,
        chat: &mut Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<()> {
        let enter_at = std::time::Instant::now();
        frank_tui::terminal::arm_suspend().context("arming the SIGTSTP handler")?;
        self.sync_mouse(true);
        start_trace("run: mouse", enter_at);
        self.arm_notice();
        // The hub is read on a timer even while nothing else happens, so a pass that found no new mail goes back to waiting without drawing.
        let mut repaint = true;
        // The first pass draws before the panel is published, so the input line is live at once.
        let mut first_frame = true;
        // A draw skipped for waiting input stays owed: the pass that drains the queue may need none.
        let mut owed = false;
        // Child and task-tail wakes coalesce into one draw a frame later; only a child's draw may publish the panel, and only once per sample.
        let mut idle_frame = idle_frame::IdleFrame::default();
        // The redial deadline of a cut connection; it outlives the passes that other wakes make.
        let mut redial_at: Option<tokio::time::Instant> = None;
        // The pause the next redial waits: the settings' start pause, doubled by each redial up to its cap, and
        // reset once the link is up.
        let mut redial_wait = chat.redial_pause();
        // When the idle loop last drew a live effect's frame: the next frame waits one redraw period from here, not from the pass.
        let mut fx_drawn = std::time::Instant::now();
        let mut pass_label = "start";
        let mut pass_at = std::time::Instant::now();
        let mut session_noted = false;
        // The daemon reload a `/settings` pick started, and the picks whose notice waits for it.
        let mut reload_job: Option<JoinHandle<ReloadOutcome>> = None;
        let mut reload_picks: Vec<super::cmd_settings::Cycle> = Vec::new();
        // The settings a pick loaded, for the `/settings` rows to read once its frame is drawn.
        let mut rows_due: Option<Box<frank_runtime::runtime::setup::Setup>> = None;
        // The session tabs start from the feed the chat already holds, so the current tab shows at once.
        let rows = chat
            .feed()
            .as_deref()
            .and_then(|state| state.sessions.clone())
            .unwrap_or_default();
        self.apply_tabs(chat, rows);
        loop {
            if !session_noted && let Some(id) = chat.session_id() {
                session_noted = true;
                let _ = frank_machine::process_log::write_line(&format!(
                    "frank pid {}: session {id}",
                    std::process::id()
                ));
            }
            if tracing() {
                start_trace(&format!("pass {pass_label}"), pass_at);
            }
            self.sync_parts(chat).await;
            if std::mem::take(&mut self.settings_reload_pending) {
                self.run_command(chat, entries::Command::Reload, "", keys)
                    .await?;
            }
            // After the first frame: the panel's first publish and the program status, then the work the
            // frame does not need. This runs before a held line, which can run a whole turn and spend the pass.
            if std::mem::take(&mut first_frame) {
                self.publish_panel(chat, false);
                start_trace("run: first publish", enter_at);
                self.publish_program_status();
                self.render(chat)?;
                owed = false;
                self.start_after_first_frame(chat);
            }
            // A line held for the link or for a compaction runs here, before anything else the pass
            // would do, and a turn it leads into spends the pass.
            if let Some(next) = self.send_held(chat, keys).await? {
                if next == Next::Quit {
                    return Ok(());
                }
                continue;
            }
            if self.run_waiting(chat, keys).await? {
                return Ok(());
            }
            // A restart does not wait on daemon-owned background jobs (they survive the chat exec
            // and deliver their results when the resumed chat reconnects); the draft and queues
            // travel in the snapshot. It waits while a picker or the settings list is open, since
            // the exec would save that list's filter text as the draft.
            let picking = matches!(
                self.state.overlay,
                Overlay::Pick { .. }
                    | Overlay::Settings(_)
                    | Overlay::Studio(_)
                    | Overlay::Annotate(_)
            );
            // The exec replaces this process image, so a report's MCP supervisor never reaches its
            // stop order. Its servers would outlive the exec, so the restart waits for the report.
            // A held line runs one per pass, before this gate, so the exec waits until every held line has run.
            if restart_ready(
                self.restart,
                picking,
                self.info_task.is_some(),
                self.held.is_empty(),
                self.waiting.is_empty(),
            ) {
                self.advance_restart(chat).await?;
            }
            // A mid-turn restart that failed or was cancelled left the daemon turn streaming with
            // no follow reading it. Reattaching adopts the snapshot, which marks the running turn
            // for the idle wait to hand back as a follow. The live connection stays: the daemon
            // never died, so the daemon-died rejoin's warning and connection swap would both be
            // wrong here.
            // A switch in flight, or one still queued behind the reply, owns the session: the follow waits for it.
            self.refollow_running(chat).await;
            // Every line the last reply held has run by here, so the chat now waits on the user.
            self.notice_settled(chat);
            // Input already waiting is applied first and drawn once: a flick's wheel events
            // arrive faster than a frame is drawn, so a frame per event falls behind the wheel.
            // The waiting event's own pass draws, so no change goes unpainted.
            owed |= repaint;
            if owed && keys.is_empty() {
                self.render(chat)?;
                owed = false;
            }
            if let Some(setup) = rows_due.take() {
                self.refresh_settings_rows(&setup);
                // The rows changed after the frame above, and the wait below draws nothing by itself. With
                // input waiting, the next pass draws.
                if keys.is_empty() {
                    self.render(chat)?;
                }
            }
            repaint = true;
            let hub = frank_tools_lanes::msg::shared();
            let overlay_open = matches!(
                self.state.overlay,
                Overlay::Pick { .. }
                    | Overlay::Tree { .. }
                    | Overlay::Home(_)
                    | Overlay::Settings(_)
                    | Overlay::PlanReview(_)
                    | Overlay::Studio(_)
                    | Overlay::Annotate(_)
            );
            let Some(idle) = self
                .wait_idle(
                    chat,
                    keys,
                    &mut reload_job,
                    &mut reload_picks,
                    &mut redial_at,
                    &mut redial_wait,
                    &mut idle_frame,
                    &mut fx_drawn,
                    hub.is_some(),
                    overlay_open,
                )
                .await?
            else {
                return Ok(());
            };
            // A rejoin refills the mirror: the table is current before the woken event is handled.
            self.refresh_commands_on_new_mirror(chat);
            pass_label = idle.label();
            pass_at = std::time::Instant::now();
            let event = match idle {
                Woken::Key(event) => event,
                idle => {
                    if self
                        .woken(
                            chat,
                            keys,
                            idle,
                            hub,
                            overlay_open,
                            &mut repaint,
                            &mut redial_at,
                            &mut redial_wait,
                            &mut idle_frame,
                        )
                        .await?
                        == Next::Quit
                    {
                        return Ok(());
                    }
                    continue;
                }
            };
            if self
                .key_pass(
                    chat,
                    keys,
                    event,
                    &mut reload_job,
                    &mut reload_picks,
                    &mut rows_due,
                )
                .await?
                == Next::Quit
            {
                return Ok(());
            }
        }
    }

    /// Handles one terminal event of a pass: a key runs its action, and a choice or a settings reload runs
    /// beside it. Next::Idle continues the pass; Next::Quit ends the chat.
    async fn key_pass(
        &mut self,
        chat: &mut Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
        event: Option<Event>,
        reload_job: &mut Option<JoinHandle<ReloadOutcome>>,
        reload_picks: &mut Vec<super::cmd_settings::Cycle>,
        rows_due: &mut Option<Box<frank_runtime::runtime::setup::Setup>>,
    ) -> Result<Next> {
        let Some(event) = event else {
            // A hung-up tty is an end of input, not a failure: the close gets its bound below.
            if terminal::tty_fd().is_some_and(super::hangup::gone) {
                return Ok(Next::Quit);
            }
            bail!("the terminal input closed");
        };
        let input_at = std::time::Instant::now();
        let key = match event {
            Event::Key(key) => key,
            Event::Paste(text) => {
                self.paste(&text);
                self.start_session_search(chat);
                self.finish_input(input_at, "paste");
                return Ok(Next::Idle);
            }
            Event::Mouse(mouse) => {
                let (_, flow) = self.wheel_turn(chat, mouse);
                if matches!(flow, Flow::LoadEarlier) {
                    self.start_load_earlier(chat);
                }
                self.finish_input(input_at, "mouse");
                return Ok(Next::Idle);
            }
            // The next frame clears the screen and repaints at the new size; this pass draws it.
            Event::Resize(..) => {
                self.resized = true;
                self.finish_input(input_at, "resize");
                return Ok(Next::Idle);
            }
            _ => {
                self.finish_input(input_at, "input");
                return Ok(Next::Idle);
            }
        };
        if std::env::var_os("FRANK_START_TRACE").is_some() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            eprintln!("[start] key take 0ms {now}");
        }
        let key_at = std::time::Instant::now();
        let flow = {
            let _key_phase = frank_chat_remote::rpc_wait::enter_key_phase();
            self.on_key(chat, &key).await
        };
        self.publish_program_status();
        start_trace("on_key", key_at);
        self.phase_input_ms = stall::elapsed_ms(key_at);
        self.stall_event = "key".to_owned();
        self.flush_stall();
        // A `$` line opens the editor on the draft instead of sending it. The `/tree`
        // custom-summary prompt takes any text, so a lone `$` there is the instructions.
        if matches!(flow, Flow::Send | Flow::FollowUp | Flow::Steer)
            && !self.state.tree_custom_pending()
            && !self.state.tree_label_pending()
            && input::opens_editor(&self.state.input.expanded())
        {
            self.open_editor(chat, keys, "")?;
            return Ok(Next::Idle);
        }
        // `app.chat.editor` opens the editor on the draft the input already holds.
        if matches!(flow, Flow::Editor) {
            let draft = self.state.input.expanded();
            self.open_editor(chat, keys, &draft)?;
            return Ok(Next::Idle);
        }
        if let Flow::LaneEditor(draft) = &flow {
            self.open_lane_editor(chat, keys, draft)?;
            return Ok(Next::Idle);
        }
        // The picker choices and browser moves run the same way here and beside a reply.
        let Some(flow) = self.act_on_choice(chat, flow).await else {
            return Ok(Next::Idle);
        };
        match flow {
            // The screen is drawn from the written file at once; its directory is flushed and the
            // daemon reloads beside the loop, and the notice waits for both, so no key reads as
            // saved or applied before it is.
            Flow::ReloadSettings(saved) => {
                let super::cmd_settings::Saved {
                    cycle,
                    setup,
                    flush,
                } = *saved;
                let flushed = tokio::task::spawn_blocking(move || flush.run());
                // The page's rows follow the written file even when this chat cannot apply the load.
                let applied = setup.and_then(|setup| {
                    let applied = self.apply_setup(&setup);
                    *rows_due = Some(setup);
                    applied
                });
                match applied {
                    Ok(()) => {
                        // apply_theme only marks the registry stale; publish now so this pass paints the new design.
                        self.publish_panel(chat, true);
                        reload_picks.push(cycle);
                    }
                    Err(error) => self.state.push_error(format!(
                        "{} = {} was written, but this chat could not reload the settings, so it still draws the old value: {error:#}",
                        cycle.id, cycle.value,
                    )),
                }
                // A reload already running may have read the file before this pick: run another after it.
                let before = reload_job.take();
                let daemon = std::rc::Rc::clone(chat);
                *reload_job = Some(tokio::task::spawn_local(async move {
                    // The reload below reads everything the earlier one did, and reports its own
                    // error. A flush the earlier one failed is still this job's to report.
                    let mut unflushed = match before {
                        Some(before) => before.await.ok().and_then(|(error, _)| error),
                        None => None,
                    };
                    if let Err(error) = flushed
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|done| done)
                    {
                        unflushed = Some(error);
                    }
                    (unflushed, daemon.reload::<serde_json::Value>().await)
                }));
            }
            Flow::Send
                if self.state.tree_custom_pending()
                    && bash::parse(self.state.input.expanded().trim()).is_none() =>
            {
                if self.tree_instructions(chat, keys).await? == Next::Quit {
                    return Ok(Next::Quit);
                }
            }
            Flow::Send
                if self.state.tree_label_pending()
                    && bash::parse(self.state.input.expanded().trim()).is_none() =>
            {
                if self.tree_label(chat).await? == Next::Quit {
                    return Ok(Next::Quit);
                }
            }
            flow @ (Flow::Send | Flow::FollowUp | Flow::Steer) => {
                return self
                    .send_line(chat, keys, flow, reload_job, reload_picks)
                    .await;
            }
            flow @ (Flow::Choose(..)
            | Flow::Tree(_)
            | Flow::HomeNew
            | Flow::ExecutePlan
            | Flow::HomeAttach(_)) => {
                if self.run_choice_now(chat, flow, keys).await? == Next::Quit {
                    return Ok(Next::Quit);
                }
            }
            // `act_on_choice` takes these above, and returns nothing for them, so they never reach this match.
            Flow::Preview(_)
            | Flow::RestoreTheme
            | Flow::TreeBack
            | Flow::TreeBrowse
            | Flow::TreeLabel(..)
            | Flow::TreeLabelBack
            | Flow::SaveDefault(..) => {
                unreachable!(
                    "act_on_choice takes the browser, theme and save-default choices before the match"
                )
            }
            Flow::Quit => return Ok(Next::Quit),
            Flow::Dequeue => self.dequeue_with_notice(chat).await,
            Flow::Interrupt if self.restart => self.cancel_restart(),
            // The card is the only thing an interrupt can act on with no turn running.
            Flow::Interrupt if self.state.btw.is_some() => self.cancel_btw(chat).await,
            // Esc on the idle picker drops it locally. The question stays open at the daemon and is raised again on attach.
            Flow::Interrupt if self.state.ask.is_some() => self.state.clear_asks(),
            // The page is fetched beside the loop and lands on a later turn (`load_landed`).
            Flow::LoadEarlier => self.start_load_earlier(chat),
            Flow::Promote => self.start_promote(chat),
            Flow::Continue | Flow::Editor | Flow::LaneEditor(_) | Flow::Interrupt => {}
        }
        Ok(Next::Idle)
    }

    /// Runs a typed line: a command, a bash line, an extension command, or a prompt sent to the daemon, queued
    /// onto a running turn. Next::Idle continues the pass; Next::Quit ends the chat.
    async fn send_line(
        &mut self,
        chat: &mut Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
        flow: Flow,
        reload_job: &mut Option<JoinHandle<ReloadOutcome>>,
        reload_picks: &mut Vec<super::cmd_settings::Cycle>,
    ) -> Result<Next> {
        // A line sent after a pick runs under the reloaded settings.
        if let Some(job) = reload_job.take() {
            let joined = job.await;
            self.settings_reload_landed(chat, joined, reload_picks);
        }
        let typed = self.state.input.expanded();
        // An empty Enter over an answered side question writes its answer into the transcript.
        if matches!(flow, Flow::Send) && typed.trim().is_empty() && self.state.open_btw_answer() {
            self.state.input.take();
            return Ok(Next::Idle);
        }
        if let Some(line) = bash::parse(typed.trim()) {
            bash::start(&mut self.state, &typed);
            if self.bash_run(chat, line, keys).await? == Next::Quit {
                return Ok(Next::Quit);
            }
            return Ok(Next::Idle);
        }
        // Commands run without a User entry, as pi's builtins do.
        if let Some((command, rest)) = entries::parse(typed.trim()) {
            self.state.input.take();
            if self.run_command(chat, command, rest, keys).await? == Next::Quit {
                return Ok(Next::Quit);
            }
            return Ok(Next::Idle);
        }
        // An extension command runs only when no built-in took the line: resolve_commands
        // already dropped a clash, so the two tables cannot both match.
        if typed.trim().starts_with('/') {
            let ext = chat.extension_commands(&entries::names());
            if let Some((name, args)) = entries::parse_extension(typed.trim(), &ext) {
                self.state.input.take();
                if self.extension_command(chat, name, args, keys).await? == Next::Quit {
                    return Ok(Next::Quit);
                }
                return Ok(Next::Idle);
            }
        }
        if let Some(line) = self.unknown_slash(chat, typed.trim()) {
            self.state.push_error(line);
            return Ok(Next::Idle);
        }
        if self.paste_to_info(&typed) {
            return Ok(Next::Idle);
        }
        // The daemon may hold a turn this chat has not seen (after an exec restart), and
        // it refuses a plain prompt during one. A typed line queues onto that turn instead.
        // While the link is down, or reconnecting and so bound to no session yet, the line is held
        // in `held`, which the idle loop sends once the link reads attached.
        if !typed.trim().is_empty() && (chat.is_cut() || chat.link() != Link::Attached) {
            self.hold_typed();
            return Ok(Next::Idle);
        }
        // A probe that meets a cut link keeps the line in the input, as the check above does, and the chat stays up.
        let streaming = if typed.trim().is_empty() {
            false
        } else {
            match chat.is_streaming().await {
                Ok(streaming) => streaming,
                Err(error) => {
                    self.state.push_warning(format!("{error:#}"));
                    return Ok(Next::Idle);
                }
            }
        };
        // The probe's answer can precede a cut; nothing yields before the send reads the link, so
        // checking here keeps the typed line in the input rather than dropping it into a failed turn.
        if !typed.trim().is_empty() && chat.is_cut() {
            self.state.push_warning(
                "the daemon is down; the line stays in the input until it answers".to_owned(),
            );
            return Ok(Next::Idle);
        }
        if streaming {
            let kind = match flow {
                Flow::Steer => BusyEnter::Force,
                Flow::FollowUp => BusyEnter::FollowUp,
                _ => self.prefs.busy_enter,
            };
            self.queue_input(chat, kind).await;
            // The typed line rides the daemon's running turn, so follow that turn to its end
            // as a reattach does; a bare continue leaves the queued row and the reply undrawn.
            self.state.follow_foreign_turn();
            if self.turn(chat, Prompt::Notice(Vec::new()), keys).await? == Next::Quit {
                return Ok(Next::Quit);
            }
            return Ok(Next::Idle);
        }
        let Some((text, images)) = self.state.submit() else {
            return Ok(Next::Idle);
        };
        if let Some(on) =
            frank_runtime::runtime::orchestrate_send(&text, &self.prefs.orchestrate_prompt)
        {
            self.state.set_orchestrated(on);
        }
        // `submit` just pushed the message, so it is the newest row. The line takes the next
        // number, which a drain refusal uses to put it back in typed order.
        self.state.fx_on_newest(FxSurface::NewMessage);
        self.state.attach_pasted_images(&images);
        self.sending_line = Some(self.next_line());
        let attached = expand_chat_mentions(
            &text,
            self.prefs.folder_mention_max_entries,
            &self.prefs.read,
            self.prefs.tools,
        );
        let mut images = images;
        images.extend(attached.images);
        if self
            .turn(
                chat,
                Prompt::Text(
                    attached.text,
                    images,
                    frank_types::hook::PromptSource::Interactive,
                ),
                keys,
            )
            .await?
            == Next::Quit
        {
            return Ok(Next::Quit);
        }
        Ok(Next::Idle)
    }

    /// Runs the first held line a probe could not send, when no line is held ahead of it. True when it quits the chat.
    async fn run_waiting(
        &mut self,
        chat: &mut Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<bool> {
        // A held line the probe could not send keeps its place: what waits for the reply waits for it
        // too, so it never switches or execs the session out from under it.
        if self.held.is_empty()
            && let Some(next) = self.waiting.pop_front()
        {
            return Ok(match next {
                Waiting::Command { line, stopped } => {
                    let (command, rest) = entries::parse(&line)
                        .expect("a held command line parses as a built-in");
                    let quit = self.run_command(chat, command, rest, keys).await? == Next::Quit;
                    // The stop is noted after the command: running it can rebuild the transcript, which
                    // drops the rows drawn before it.
                    if stopped {
                        let notice = frank_fmt::text::fill(
                            &self.state.texts().stops_reply_notice,
                            &[("command", line.as_str())],
                        );
                        self.state.push_notice(notice);
                    }
                    quit
                }
                Waiting::Choice { flow, stopped } => {
                    let quit = self.run_choice_now(chat, flow, keys).await? == Next::Quit;
                    // The stop is noted after the choice: a tree move or a fork can rebuild the transcript.
                    if let Some(command) = stopped {
                        let notice = frank_fmt::text::fill(
                            &self.state.texts().stops_reply_notice,
                            &[("command", command)],
                        );
                        self.state.push_notice(notice);
                    }
                    quit
                }
            });
        }
        Ok(false)
    }

    /// Reattaches a mid-turn restart's running turn once it is safe to follow it.
    async fn refollow_running(&mut self, chat: &mut Chat) {
        // A mid-turn restart that failed or was cancelled left the daemon turn streaming with
        // no follow reading it. Reattaching adopts the snapshot, which marks the running turn
        // for the idle wait to hand back as a follow. The live connection stays: the daemon
        // never died, so the daemon-died rejoin's warning and connection swap would both be
        // wrong here.
        // A switch in flight, or one still queued behind the reply, owns the session: the follow waits for it.
        if self.refollow
            && !self.restart
            && self.switching.is_none()
            && !self.switch_waits()
            && !chat.is_cut()
        {
            self.refollow = false;
            if let Some(session) = chat.session_id()
                && let Err(error) = chat.reattach(&session).await
            {
                self.state
                    .push_warning(format!("rejoining the running turn: {error:#}"));
            }
            self.draw_taken_rejoin(chat);
        }
    }

    /// The deadlines one idle wait sleeps on, read at the top of each of its turns: the panel, git, loop and effect
    /// deadlines, and whether the watch poll is armed. It also keeps the activity and redial clocks, which other
    /// wakes do not re-arm.
    fn idle_deadlines(
        &mut self,
        chat: &mut Chat,
        fx_drawn: Instant,
        redial_at: &mut Option<tokio::time::Instant>,
        redial_wait: &mut Duration,
    ) -> (Option<Instant>, Option<Instant>, Option<Instant>, Option<Instant>, bool) {
        let deadline = self.panel_deadline();
        let git_at = self.git.as_ref().and_then(GitWatch::deadline);
        let loop_at = self.active_loop.as_ref().map(ActiveLoop::deadline);
        let fx_at = idle_frame::fx_deadline(self.state.sidebar.next_tick(), &self.running_loops);
        let preview_at = self
            .preview_loop
            .as_ref()
            .map(|(_, card)| card.next_tick(Instant::now()));
        let fx_at = [fx_at, preview_at].into_iter().flatten().min();
        // An idle live effect draws no faster than `chat.redrawFps`, as the turn loop does (its fx tick only
        // marks the screen dirty for the frame tick).
        let fx_at = fx_at.map(|at| at.max(fx_drawn + self.frame));
        // The activity segment's next frame, or its label's next rotation under `panel.motion` off. Kept across passes, so a 250 ms look poll or a key does not push it back. Idle, it draws only while live background work exists; a daemon build row draws but does not earn a 250 ms wake, one second suffices.
        self.activity_at = clock::activity_deadline(
            self.activity_at,
            self.state.has_activities(),
            clock::activity_period(&self.look, self.prefs.static_tick).max(clock::ONE_SECOND),
        );
        let poll_watch = self.watch.is_some() && !self.restart && self.probe.is_none();
        // A cut connection gets its redial on its own deadline, which other wakes do not re-arm.
        redial::redial_deadline(redial_at, chat.is_cut(), tokio::time::Instant::now(), *redial_wait);
        if !chat.is_cut() {
            *redial_wait = chat.redial_pause();
        }
        (deadline, git_at, loop_at, fx_at, poll_watch)
    }

    /// A panel publish that is due now, drawn at once.
    fn publish_deadline(
        &mut self,
        chat: &mut Chat,
        idle_frame: &mut idle_frame::IdleFrame,
    ) -> Result<()> {
        self.publish_panel(chat, true);
        idle_frame.on_deadline_publish();
        self.render(chat)
    }

    /// The idle frame's deadline: publishes the panel when its sample or a phase change is due, then draws.
    fn idle_frame_draw(
        &mut self,
        chat: &mut Chat,
        idle_frame: &mut idle_frame::IdleFrame,
        fx_drawn: &mut Instant,
    ) -> Result<()> {
        // Shown/phase changes publish at once, as `panel_due_now` (panel.rs) would.
        let changed = self.panel_shown != Some(self.panel_shown_now())
            || self
                .panel_last
                .is_some_and(|(_, last)| last != self.state.panel_session().phase);
        let last = self.panel_last.map(|(at, _)| at);
        let before_panel = self.panel_last;
        let was_pending = idle_frame.pending_publish();
        match idle_frame.on_draw(Instant::now(), last, self.sample, changed) {
            idle_frame::IdleDraw::PublishNow => self.publish_panel(chat, false),
            // Held for the deadline: `feed_held` arms `panel_deadline` at last+sample, so the held state is not stranded.
            idle_frame::IdleDraw::HeldForDeadline => self.feed_held = true,
            idle_frame::IdleDraw::RenderOnly => {}
        }
        if was_pending && !idle_frame.pending_publish() {
            if idle_frame::published_since(self.panel_last, before_panel) {
                idle_frame.on_snapshot_published();
            } else {
                idle_frame.on_publish_rejected();
                self.feed_held = true;
            }
        }
        self.render(chat)?; // A tail that grew draws a frame too: cap counts it, so the two never double the rate.
        *fx_drawn = std::time::Instant::now();
        Ok(())
    }

    /// A watched build's refresh: the watch path records the new fingerprint before it probes, so a probe that
    /// the daemon or a rejoin starts takes the same path.
    fn build_refreshed(&mut self) {
        // The watch path records the new fingerprint in `check_watch` before it
        // probes, and `probe_finished` accepts it, so `watched_build_moved` sees the
        // file the probe read. A refresh the daemon pushed, or a rejoin that found the
        // daemon on another build, probes without that step, and the stale fingerprint
        // would drop the swap. `observe` only marks it pending: accepting it here would
        // commit the base before the probe ends, and a cancel could not undo that.
        if let Some(watch) = self.watch.as_mut() {
            watch.observe();
        }
        match self.binary.clone() {
            Ok(exe) => self.spawn_probe(Why::Watch, exe),
            Err(reason) => self.watch_cannot_run(reason),
        }
    }

    /// The idle wait of a pass: it sleeps until a key or a background wake, and returns what woke it. None when
    /// the cancel token fires first.
    #[allow(clippy::too_many_arguments)]
    async fn wait_idle(
        &mut self,
        chat: &mut Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
        reload_job: &mut Option<JoinHandle<ReloadOutcome>>,
        reload_picks: &mut Vec<super::cmd_settings::Cycle>,
        redial_at: &mut Option<tokio::time::Instant>,
        redial_wait: &mut Duration,
        idle_frame: &mut idle_frame::IdleFrame,
        fx_drawn: &mut Instant,
        hub_on: bool,
        overlay_open: bool,
    ) -> Result<Option<Woken>> {
        let cancel = self.cancel;
        // Absolute deadlines, built once per pass: a sleep built inside the inner loop restarts from zero on every panel tick.
        let poll_at = tokio::time::Instant::now() + self.poll;
        let restart_at = tokio::time::Instant::now() + self.prefs.restart_poll;
        let wait_at = std::time::Instant::now();
        let idle = loop {
            if std::mem::take(&mut self.tern_submit) {
                break Woken::Key(Some(Event::Key(KeyEvent::new(
                    KeyCode::Enter,
                    KeyModifiers::NONE,
                ))));
            }
            let (deadline, git_at, loop_at, fx_at, poll_watch) =
                self.idle_deadlines(chat, *fx_drawn, redial_at, redial_wait);
            tokio::select! {
                event = keys.recv() => break Woken::Key(event),
                // A held call waits on its verdict in the journal, so its row is read on a timer.
                _ = tokio::time::sleep_until(self.approval_at.unwrap_or_else(tokio::time::Instant::now)), if self.approval_at.is_some() => break Woken::ApprovalPoll,
                Some(()) = journal_changed(&mut self.journal) => break Woken::ApprovalPoll,
                Some(joined) = session_job(&mut self.peer_poll) => break Woken::PeerApprovals(joined),
                // A wake turn under an open picker, tree or plan review overlay would drop it, so notices wait until it closes.
                idle = chat.next_completion(), if !overlay_open && self.switching.is_none() => break match idle {
                    Idle::Wake(messages) => Woken::Notices(messages),
                    Idle::Event(event) => Woken::ChildEvent(event),
                    Idle::Replaced(session) => Woken::Replaced(session),
                    Idle::Followed => Woken::Followed,
                    Idle::AskClosed => Woken::AskClosed,
                },
                // A question the daemon raises while no turn runs opens its picker here, as a turn's ask does.
                Some(req) = self.asks.recv() => {
                    self.state.push_ask(req);
                    self.publish_program_status();
                    self.render(chat)?;
                    continue;
                }
                // A loop run under an open overlay would drop it, so it waits like a wake. A pending restart starts no new turn.
                () = due_at(loop_at), if !overlay_open && !self.restart && self.switching.is_none() => break Woken::Loop,
                _ = tokio::time::sleep_until(restart_at), if self.restart => break Woken::Restart,
                _ = tokio::time::sleep_until(poll_at), if poll_watch => break Woken::Poll,
                _ = tokio::time::sleep_until(redial_at.unwrap_or(poll_at)), if redial_at.is_some() => break Woken::Redial,
                _ = tokio::time::sleep_until(self.hub_at), if hub_on => break Woken::Hub,
                _ = tokio::time::sleep_until(self.look_at) => break Woken::LookPoll,
                _ = tokio::time::sleep_until(self.tail_at), if self.task_tail_bytes > 0 && self.state.task_tails_live() => break Woken::TailPoll,
                Some((why, joined)) = probe_done(&mut self.probe) => break Woken::Probed(why, joined),
                Some(joined) = git_done(&mut self.git) => break Woken::GitRead(joined),
                Some(name) = profile_landed(&mut self.profile), if self.profile.is_some() => {
                    self.state.set_profile(name);
                    self.render(chat)?;
                    continue;
                }
                Some(joined) = session_job(&mut self.panel_task) => {
                    self.panel_task = None;
                    self.panel_started(joined);
                    self.render(chat)?;
                    continue;
                }
                Some(joined) = providers_done(self.state.providers.task()) => break Woken::ProvidersRead(joined),
                Some(joined) = usage_done(self.models.usage.task()) => break Woken::UsageRead(joined),
                Some(feed) = feed_next(&self.feed) => break Woken::Feed(feed),
                Some(outcome) = self.btw.recv() => break Woken::Btw(outcome),
                Some(done) = self.scan.recv() => break Woken::Scanned(done),
                Some(line) = self.warnings.recv() => break Woken::SinkWarning(line),
                Some(()) = self.build_refresh.recv(), if !self.restart && self.probe.is_none() => {
                    self.build_refreshed();
                    continue;
                }
                Some(()) = self.look_wake.recv() => {
                    // Drawn here: this arm stays in the wait, where clearing `repaint` would
                    // drop the next event's draw.
                    if self.poll_look(chat) {
                        self.render(chat)?;
                    }
                    continue;
                }
                Some(done) = self.paste.recv() => break Woken::Pasted(done),
                Some(joined) = copy_done(&mut self.copy_task) => break Woken::Copied(joined),
                Some(joined) = switch_done(&mut self.switching) => break Woken::Switched(joined),
                // The `/resume` picker's jobs run beside the loop too; each answer is handled here.
                Some(joined) = session_job(&mut self.state.session_pick.search_job) => {
                    self.session_search_landed(chat, joined);
                    self.render(chat)?;
                    continue;
                }
                Some(joined) = session_job(&mut self.state.load_job) => {
                    self.load_landed(chat, joined);
                    self.render(chat)?;
                    continue;
                }
                Some((key, joined)) = keyed_job(&mut self.state.session_pick.preview_job) => {
                    self.session_preview_landed(chat, key, joined);
                    self.render(chat)?;
                    continue;
                }
                Some(joined) = session_job(&mut self.state.session_pick.rename_job) => {
                    self.state.session_pick.rename_job = None;
                    cmd_session::finish_rename(chat, &mut self.state, joined, self.look.picker_max_visible).await;
                    self.render(chat)?;
                    continue;
                }
                Some(joined) = session_job(&mut self.state.session_pick.delete_job) => {
                    self.state.session_pick.delete_job = None;
                    cmd_session::finish_delete(chat, &mut self.state, joined, self.look.picker_max_visible).await;
                    self.render(chat)?;
                    continue;
                }
                Some(joined) = session_job(reload_job) => {
                    *reload_job = None;
                    self.settings_reload_landed(chat, joined, reload_picks);
                    self.render(chat)?;
                    continue;
                }
                // The off-loop key jobs land here too, as they land beside a reply in
                // `panel.rs`'s turn loop: a cycle, promote or dequeue pressed on an idle
                // chat completes without waiting for the next turn.
                Some(joined) = session_job(&mut self.state.follow_job) => {
                    self.follow_landed(joined);
                    self.render(chat)?;
                    continue;
                }
                Some(joined) = session_job(&mut self.state.promote_job) => {
                    self.promote_landed(joined);
                    self.render(chat)?;
                    continue;
                }
                Some(joined) = session_job(&mut self.state.clear_job) => {
                    self.clear_landed(joined);
                    self.render(chat)?;
                    continue;
                }
                Some(joined) = session_job(&mut self.state.model_job) => {
                    cmd_model::model_cycle_landed(chat, &mut self.state, joined);
                    self.sync_model_view(chat);
                    self.render(chat)?;
                    continue;
                }
                Some(joined) = session_job(&mut self.state.thinking_job) => {
                    cmd_model::thinking_cycle_landed(&mut self.state, joined);
                    self.sync_model_view(chat);
                    self.render(chat)?;
                    continue;
                }
                Some(joined) = info_done(&mut self.info_task) => break Woken::InfoDone(joined),
                Some(url) = info_url(&mut self.info_urls) => break Woken::InfoUrl(url),
                _ = cancel.cancelled() => return Ok(None),
                () = due_at(git_at) => break Woken::GitDue,
                () = due_at(deadline) => self.publish_deadline(chat, idle_frame)?,
                // The first session list, or changed panel settings, landed: no other event would draw them on an idle chat.
                () = panel::publish_inputs_landed() => self.publish_deadline(chat, idle_frame)?,
                () = due_at(fx_at) => {
                    self.render_fx(chat)?;
                    *fx_drawn = std::time::Instant::now();
                }
                // A full render: `render_fx` keeps the old widget frame and would not draw a lane chat's new text.
                () = crate::tab_mode::lane_view::frame_wanted(*fx_drawn + self.frame) => {
                    self.render(chat)?;
                    *fx_drawn = std::time::Instant::now();
                }
                () = due_at(idle_frame.due_at()) => self.idle_frame_draw(chat, idle_frame, fx_drawn)?,
                () = frank_tui::tsp::inbound_ready() => self.render(chat)?,
                () = due_at(self.activity_at) => {
                    self.activity_at = None;
                    if clock::animated(&self.look) {
                        self.state.advance_activity_spinner();
                    }
                    self.render(chat)?;
                }
                () = due_at(self.quit.deadline()) => {
                    self.quit.clear();
                    self.render(chat)?;
                }
                () = due_at(self.copy_flash.as_ref().map(|(_, until)| *until)) => {
                    self.copy_flash = None;
                    self.render(chat)?;
                }
                () = due_at(self.child_flash.as_ref().map(|(_, until)| *until)) => {
                    self.child_flash = None;
                    self.render(chat)?;
                }
            }
        };
        if tracing() {
            start_trace(&format!("wait {}", idle.label()), wait_at);
        }
        Ok(Some(idle))
    }

    /// Handles a wake other than a key: each one does its work here, and the pass goes on (Next::Idle) or the
    /// chat quits (Next::Quit).
    #[allow(clippy::too_many_arguments)]
    async fn woken(
        &mut self,
        chat: &mut Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
        idle: Woken,
        hub: Option<std::sync::Arc<frank_tools_lanes::msg::Hub>>,
        overlay_open: bool,
        repaint: &mut bool,
        redial_at: &mut Option<tokio::time::Instant>,
        redial_wait: &mut Duration,
        idle_frame: &mut idle_frame::IdleFrame,
    ) -> Result<Next> {
        match idle {
            Woken::Key(_) => unreachable!("the pass loop takes keys before the other wakes"),
            Woken::ChildEvent(event) => {
                if self.woken_child_event(event).await {
                    idle_frame.on_child_wake(Instant::now(), self.frame);
                }
                *repaint = false;
                return Ok(Next::Idle);
            }
            Woken::Replaced(session) => {
                if self.woken_replaced(chat, keys, session).await? == Next::Quit {
                    return Ok(Next::Quit);
                }
                return Ok(Next::Idle);
            }
            Woken::AskClosed => {
                self.woken_ask_closed(chat).await?;
                return Ok(Next::Idle);
            }
            Woken::Followed => {
                if self.woken_followed(chat, keys).await? == Next::Quit {
                    return Ok(Next::Quit);
                }
                return Ok(Next::Idle);
            }
            Woken::Notices(messages) => {
                if self.woken_notices(chat, keys, messages).await? == Next::Quit {
                    return Ok(Next::Quit);
                }
                return Ok(Next::Idle);
            }
            Woken::Loop => {
                if self.loop_run(chat, keys).await? == Next::Quit {
                    return Ok(Next::Quit);
                }
                return Ok(Next::Idle);
            }
            Woken::ApprovalPoll => {
                *repaint = self.poll_approvals(chat);
                self.publish_program_status();
                return Ok(Next::Idle);
            }
            Woken::PeerApprovals(done) => {
                *repaint = self.peer_poll_landed(chat, done);
                self.publish_program_status();
                return Ok(Next::Idle);
            }
            Woken::Restart => return Ok(Next::Idle),
            Woken::Redial => {
                *redial_at = None;
                *redial_wait = (*redial_wait * 2).min(chat.redial_cap());
                crate::remote::start_redial(chat);
                self.draw_taken_rejoin(chat);
                return Ok(Next::Idle);
            }
            Woken::Poll => {
                self.woken_poll();
                return Ok(Next::Idle);
            }
            Woken::LookPoll => {
                *repaint = self.poll_look(chat);
                return Ok(Next::Idle);
            }
            Woken::TailPoll => {
                if self.woken_tail_poll().await {
                    idle_frame.on_tail_poll(Instant::now(), self.frame);
                }
                *repaint = false;
                return Ok(Next::Idle);
            }
            Woken::Hub => {
                // An outside chat's turns run in this process, so no daemon wake reaches it: the
                // idle `next_completion` select cannot run a notice one process sent, so the hub
                // tick polls it alone. `next_completion`'s first `take` claims anything pending and
                // returns synchronously; a poll that finds no wake pends at `settled`, which a send
                // from another process never bumps, so a zero timeout keeps exactly one poll per tick
                // and drops cleanly. Under an open overlay the poll is skipped whole, as the idle
                // select is gated, so the notices stay pending for the idle path.
                if chat.is_outside() && !overlay_open && self.switching.is_none() {
                    match tokio::time::timeout(Duration::ZERO, chat.next_completion()).await {
                        Ok(Idle::Wake(messages)) if !messages.is_empty() => {
                            *repaint = self.woken_hub(hub.as_deref()).await;
                            if self.woken_notices(chat, keys, messages).await? == Next::Quit {
                                return Ok(Next::Quit);
                            }
                            return Ok(Next::Idle);
                        }
                        _ => {}
                    }
                }
                *repaint = self.woken_hub(hub.as_deref()).await;
                return Ok(Next::Idle);
            }
            Woken::Probed(why, joined) => {
                self.probe_finished(why, joined);
                return Ok(Next::Idle);
            }
            Woken::GitDue => {
                self.git_start();
                return Ok(Next::Idle);
            }
            Woken::GitRead(joined) => {
                self.git_finish(joined);
                return Ok(Next::Idle);
            }
            Woken::Feed(Feed::State(state)) => {
                self.woken_feed_state(chat, state);
                if feed::catch_up(self, chat, keys, overlay_open, hub.is_some()).await? == Some(Next::Quit) {
                    return Ok(Next::Quit);
                }
                return Ok(Next::Idle);
            }
            Woken::Btw(outcome) => {
                self.woken_btw(outcome);
                return Ok(Next::Idle);
            }
            Woken::Scanned(done) => {
                self.woken_scanned(done);
                return Ok(Next::Idle);
            }
            Woken::SinkWarning(line) => {
                self.woken_sink_warning(line);
                return Ok(Next::Idle);
            }
            Woken::Pasted(done) => {
                self.paste_finished(done);
                return Ok(Next::Idle);
            }
            Woken::Feed(Feed::Unavailable(reason)) => {
                self.woken_feed_unavailable(reason);
                return Ok(Next::Idle);
            }
            Woken::ProvidersRead(joined) => {
                self.woken_providers_read(joined).await;
                return Ok(Next::Idle);
            }
            Woken::UsageRead(joined) => {
                self.woken_usage_read(chat, joined).await?;
                return Ok(Next::Idle);
            }
            Woken::Copied(joined) => {
                self.copy_finished(joined);
                return Ok(Next::Idle);
            }
            Woken::Switched(switched) => {
                self.woken_switched(chat, switched).await;
                return Ok(Next::Idle);
            }
            Woken::InfoDone(joined) => {
                self.info_finished(joined);
                return Ok(Next::Idle);
            }
            Woken::InfoUrl(url) => {
                self.woken_info_url(url);
                return Ok(Next::Idle);
            }
        }
    }
}

impl Ui<'_> {
    /// The picker choices and browser moves a reply loop and the idle loop both act on, so a choice made
    /// during a reply does what it does on an idle chat. Returns the flow it leaves for the caller: a fork,
    /// a tree move, a new session, a plan run, a `/home` attach, or a pick that moves the chat, which the
    /// caller runs once the reply has returned.
    async fn act_on_choice(&mut self, chat: &Chat, flow: Flow) -> Option<Flow> {
        match flow {
            Flow::Choose(Pick::Login, value) => {
                if let Some(info) = cmd_info::choose_login(self.agent_dir, &mut self.state, &value) {
                    self.start_info(chat, info);
                }
                self.sync_model_view(chat);
            }
            Flow::Choose(Pick::Theme, name) => {
                self.choose_theme(&name, chat);
                self.sync_model_view(chat);
            }
            Flow::Choose(pick @ (Pick::Model | Pick::Thinking), value) => {
                cmd_model::choose(chat, &mut self.state, pick, &value).await;
                self.sync_model_view(chat);
            }
            Flow::Preview(name) => self.preview_theme(&name),
            Flow::RestoreTheme => self.restore_theme(),
            Flow::TreeBack => {
                cmd_tree::back_to_choices(&mut self.state, self.look.picker_max_visible);
                self.sync_model_view(chat);
            }
            Flow::TreeBrowse => {
                chat.want_parts(MirrorParts {
                    tree: true,
                    ..MirrorParts::BASE
                });
                if let Err(error) = chat.refresh().await {
                    self.state.push_error(format!("{error:#}"));
                }
                cmd_tree::open(chat, &mut self.state);
                self.sync_model_view(chat);
            }
            Flow::TreeLabel(id, label) => {
                cmd_tree::open_label(&mut self.state, &id, label.as_deref());
                self.sync_model_view(chat);
            }
            Flow::TreeLabelBack => {
                let focus = match self.state.tree_move.take() {
                    Some(TreeMove::Label(id)) => Some(id),
                    _ => None,
                };
                self.state.take_input_text();
                cmd_tree::open_at(chat, &mut self.state, focus.as_deref());
                self.sync_model_view(chat);
            }
            Flow::SaveDefault(pick, value) => {
                cmd_model::save_default(chat, &mut self.state, pick, &value).await;
                self.sync_model_view(chat);
            }
            other => return Some(other),
        }
        None
    }

    /// A choice that moves the chat, run on an idle chat: a fork or tree move, a new session, a plan run, a
    /// `/home` attach, or a pick that changes the chat's profile or daemon. A reply loop queues it until the
    /// reply has returned, and the idle loop reaches it through here.
    async fn run_choice_now(
        &mut self,
        chat: &mut Chat,
        flow: Flow,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        match flow {
            Flow::Choose(Pick::Session, session) | Flow::HomeAttach(session) => {
                self.start_switch(chat, &session);
            }
            Flow::Choose(Pick::Fork, id) => {
                cmd_session::fork(chat, &mut self.state, &id).await;
                self.sync_model_view(chat);
            }
            Flow::Choose(Pick::BranchSummary, choice) => {
                return self.tree_choice(chat, &choice, keys).await;
            }
            Flow::Choose(Pick::Catchup, value) => {
                catchup::choose(&self.daemon, &mut self.state, &value).await;
            }
            Flow::Choose(pick, value) => {
                cmd_model::choose(chat, &mut self.state, pick, &value).await;
                self.sync_model_view(chat);
            }
            Flow::Tree(id) => {
                self.tree_start(chat, &id).await;
                self.sync_model_view(chat);
            }
            Flow::HomeNew => {
                let next = self
                    .run_command(chat, entries::Command::New, "", keys)
                    .await?;
                if next == Next::Quit {
                    return Ok(next);
                }
                self.sync_model_view(chat);
            }
            Flow::ExecutePlan => return self.execute_plan(chat, keys).await,
            _ => unreachable!("only the choices act_on_choice leaves reach run_choice_now"),
        }
        Ok(Next::Idle)
    }

    /// Starts the switch to `session`, the one job every switch runs: `/resume`, `/home` and a tab.
    /// The idle loop awaits it (`switch_done`); a reply or a hold asks for it through `queue_choice`, so the
    /// switch never starts while a loop still follows the session it leaves.
    fn start_switch(&mut self, chat: &Chat, session: &str) {
        self.switching = cmd_session::choose(chat, &mut self.state, session);
        if self.switching.is_none() {
            digest::draw_pending(&mut self.state);
        }
    }

    fn flush_stall(&mut self) {
        let event = if self.stall_event.is_empty() {
            "render"
        } else {
            self.stall_event.as_str()
        };
        let phases = stall::Phases {
            input_ms: self.phase_input_ms,
            daemon_ms: self.phase_daemon_ms,
            layout_ms: self.phase_layout_ms,
            paint_ms: self.phase_paint_ms,
        };
        stall::commit(self.stall_ms, self.daemon_lanes.len(), event, phases);
        stall::clear_key_sub();
        self.phase_input_ms = 0;
        self.phase_daemon_ms = 0;
        self.phase_layout_ms = 0;
        self.phase_paint_ms = 0;
        self.stall_event.clear();
    }

    fn finish_input(&mut self, started: std::time::Instant, kind: &str) {
        let nested = self.phase_layout_ms.saturating_add(self.phase_paint_ms);
        self.phase_input_ms = stall::elapsed_ms(started).saturating_sub(nested);
        self.stall_event = kind.to_owned();
        self.hold_stall = false;
        self.flush_stall();
    }

    /// Starts the body search for the `/resume` picker's query, unless one runs.
    pub(super) fn start_session_search(&mut self, chat: &Chat) {
        if let Some(job) = cmd_session::search_body(chat, &mut self.state) {
            self.state.session_pick.search_job = Some(job);
            // The list was built before the search flag was set; rebuild it so the empty row reads as searching.
            self.state.sync_pick(self.look.picker_max_visible);
        }
    }

    /// Starts the preview of the highlighted `/resume` row, unless one runs or it is cached.
    pub(super) fn start_preview(&mut self, chat: &Chat) {
        if self.state.session_pick.preview_job.is_some() {
            return;
        }
        self.state.session_pick.preview_job = cmd_session::preview_highlighted(chat, &mut self.state);
    }

    /// Reads the open `/settings` page's rows from `setup`, the load a pick made.
    fn refresh_settings_rows(&mut self, setup: &frank_runtime::runtime::setup::Setup) {
        if let Overlay::Settings(picker) = &mut self.state.overlay
            && let Err(error) = picker.refresh(setup)
        {
            self.state.push_error(format!("{error:#}"));
        }
    }

    /// The flush and daemon reload of one or more `/settings` picks ended: their notices show, or
    /// the error.
    fn settings_reload_landed(
        &mut self,
        chat: &Chat,
        joined: Result<ReloadOutcome, JoinError>,
        picks: &mut Vec<super::cmd_settings::Cycle>,
    ) {
        let reply = joined
            .map_err(anyhow::Error::from)
            .and_then(|(unflushed, reply)| {
                if let Some(error) = unflushed {
                    picks.clear();
                    self.state
                        .push_error(format!("written, but not flushed to disk: {error:#}"));
                }
                reply
            });
        match reply {
            Ok(_) => {
                self.refresh_commands(chat);
                if let Err(error) = self.apply_approvals(chat.trust_override()) {
                    self.state.push_error(format!("{error:#}"));
                }
                self.publish_panel(chat, true);
                for cycle in picks.drain(..) {
                    self.state.push_notice(cycle.notice());
                }
            }
            Err(error) => {
                picks.clear();
                self.state
                    .push_error(format!("saved, but reload failed: {error:#}"));
            }
        }
    }

    /// The body search ended: its rows show, the next search starts when the box moved on, and the highlighted row's preview follows the matches.
    fn session_search_landed(
        &mut self,
        chat: &Chat,
        joined: Result<Result<super::remote::SessionSearchReply>, JoinError>,
    ) {
        self.state.session_pick.search_job = None;
        let next = cmd_session::finish_search(chat, &mut self.state, joined, self.look.picker_max_visible);
        self.state.session_pick.search_job = next;
        self.start_preview(chat);
    }

    /// A preview ended under its cache key. A failed preview is not asked again, so the loop cannot
    /// retry it forever; a good one lets the next highlighted row ask.
    fn session_preview_landed(
        &mut self,
        chat: &Chat,
        key: String,
        joined: Result<Result<super::remote::SessionPreviewReply>, JoinError>,
    ) {
        self.state.session_pick.preview_job = None;
        let answered = matches!(joined, Ok(Ok(_)));
        cmd_session::finish_preview(&mut self.state, key, joined);
        if answered {
            self.start_preview(chat);
        }
    }
}

/// What a `/settings` pick's job ends with: the directory flush that failed, if one did, and the
/// daemon's reload.
type ReloadOutcome = (Option<anyhow::Error>, Result<serde_json::Value>);

/// Whether `apply_theme` alone draws the new value of `id`, so a pick of it applies before the
/// daemon reloads. The daemon reads `chat.orchestratePrompt` too, so a pick of it waits.
fn screen_key(id: &str) -> bool {
    ["chat.", "panel.", "fx.", "fxPresets."]
        .iter()
        .any(|prefix| id.starts_with(prefix))
        && id != "chat.orchestratePrompt"
        && frank_settings::lookup(id)
            .is_some_and(|meta| meta.apply == frank_config::meta::Apply::Live)
}

/// Resolves when a `/resume` picker job ends, with its answer. With no job running it resolves to
/// `None`, which disables its select branch.
async fn session_job<T>(job: &mut Option<JoinHandle<T>>) -> Option<Result<T, JoinError>> {
    Some(job.as_mut()?.await)
}

/// Resolves when the `/resume` preview ends, with the cache key it is stored under. With no preview
/// running it resolves to `None`, which disables its select branch.
async fn keyed_job<T>(
    job: &mut Option<(String, JoinHandle<T>)>,
) -> Option<(String, Result<T, JoinError>)> {
    let (key, handle) = job.as_mut()?;
    Some((key.clone(), handle.await))
}
