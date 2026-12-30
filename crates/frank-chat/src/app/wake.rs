use super::super::remote::{SwitchJob, Switched};
use super::*;
use anyhow::Result;

use super::super::cmd_info;
use super::super::cmd_settings;
use super::super::state::{Pick, ScanDone};
use super::feed::{Feed, Latest};
use super::restart::{ProbeResult, Why};
use frank_settings::msg::MsgSettings;
use frank_rpc::commands::approvals::ApprovalRow;
use frank_tui_chat::chat::GitStatus;
use frank_types::Message;
use frank_panel_wire::ProviderInfo;
use ratatui::crossterm::event::Event;
use tokio::sync::mpsc;
use tokio::task::{JoinError, JoinHandle};

/// Resolves with the newest feed the task left in the slot. It waits for one, so it never ends.
pub(in crate::app) async fn feed_next(feed: &Latest) -> Option<Feed> {
    Some(feed.take().await)
}
/// Resolves when the Providers tab's credential read ends. With no read running it resolves to
/// `None`, which disables its select branch.
pub(in crate::app) async fn providers_done(
    task: &mut Option<JoinHandle<Result<Vec<ProviderInfo>>>>,
) -> Option<Result<Result<Vec<ProviderInfo>>, JoinError>> {
    Some(task.as_mut()?.await)
}
/// Resolves when the Models tab's token totals land. With no read running it resolves to `None`,
/// which disables its select branch.
pub(in crate::app) async fn usage_done(
    task: &mut Option<JoinHandle<Result<std::collections::BTreeMap<String, u64>>>>,
) -> Option<Result<Result<std::collections::BTreeMap<String, u64>>, JoinError>> {
    Some(task.as_mut()?.await)
}
/// Resolves when the /copy write ends, with its result. With no copy running it resolves to `None`,
/// which disables its select branch.
pub(in crate::app) async fn copy_done(
    task: &mut Option<JoinHandle<Result<(), String>>>,
) -> Option<Result<Result<(), String>, JoinError>> {
    Some(task.as_mut()?.await)
}
/// Resolves when a pick's switch ends, with the mirror it answers. With no pick in flight it resolves
/// to `None`, which disables its select branch.
pub(in crate::app) async fn switch_done(
    job: &mut Option<SwitchJob>,
) -> Option<Result<Switched>> {
    Some(job.as_mut()?.done().await)
}
/// Resolves when the info report ends, with its result. With no report running it resolves to
/// `None`, which disables its select branch.
pub(in crate::app) async fn info_done(
    task: &mut Option<JoinHandle<cmd_info::Output>>,
) -> Option<Result<cmd_info::Output, JoinError>> {
    Some(task.as_mut()?.await)
}
/// Resolves with the next sign-in URL a `/login` sends. With no login running it resolves to `None`.
pub(in crate::app) async fn info_url(
    urls: &mut Option<mpsc::UnboundedReceiver<String>>,
) -> Option<String> {
    urls.as_mut()?.recv().await
}
/// What a key press asks the loop to do.
pub(crate) enum Flow {
    Continue,
    ReloadSettings(Box<cmd_settings::Saved>),
    Send,
    FollowUp,
    Steer,
    Promote,
    Dequeue,
    Interrupt,
    /// `app.chat.editor` (`ctrl+g`): the loop opens the external editor on the input draft.
    Editor,
    /// The same key in a focused lane tile: the loop opens the external editor on the tile's draft.
    LaneEditor(String),
    Choose(Pick, String),
    SaveDefault(Pick, String),
    Tree(String),
    /// The label key in the `/tree` browser: row id and the label it already carries.
    TreeLabel(String, Option<String>),
    /// Esc in the custom `/tree` summary prompt: back to the three choices.
    TreeBack,
    /// The `/home` view's `n` key: starts a new session the way `/new` does.
    HomeNew,
    /// Esc in the `/tree` label prompt: back to the browser, which writes nothing.
    TreeLabelBack,
    /// Esc in the `/tree` summary choices: back to the tree browser, which moves nothing.
    TreeBrowse,
    Quit,
    /// The view is at its top and a scroll key or wheel turn asked for older messages. The idle
    /// loop and the turn loop load the page. The tree, bash and extension loops ignore it: the daemon
    /// does not answer a page request while they run.
    LoadEarlier,
    /// Repaints the chat in the theme a `/theme` cursor row names, without writing anything.
    Preview(String),
    /// Repaints the chat in the theme the settings name, undoing a preview.
    RestoreTheme,
    /// Enter on `/plan-review`: leave plan mode and run the plan.
    ExecutePlan,
    /// Enter on a row of the `/home` view: follows that session, as `/resume` does.
    HomeAttach(String),
}
/// What waits for the reply to end and runs on the idle loop, in arrival order.
pub(in crate::app) enum Waiting {
    /// A built-in command line. `stopped` is set when the reply was stopped to run it, so the run notes the stop.
    Command { line: String, stopped: bool },
    /// A choice that moves the chat, or a model turn it starts (`run_choice_now`). `stopped` names the command
    /// whose stop of the reply the chat notes once the choice has run.
    Choice {
        flow: Flow,
        stopped: Option<&'static str>,
    },
}
/// How a turn ended.
#[derive(PartialEq, Eq)]
pub(in crate) enum Next {
    Idle,
    Quit,
}
/// What one background poll of a peer daemon's approvals found, for the chat loop to apply.
pub(in crate::app) struct PeerPollDone {
    /// The daemon the poll asked (`RemoteChat::approval_owner`), which its answer is bound to.
    pub(in crate::app) owner: Option<String>,
    /// Verdicts the daemon accepted, so the chat drops them from its queue.
    pub(in crate::app) accepted: Vec<(String, bool)>,
    /// The tickets the daemon last listed, when a call answered.
    pub(in crate::app) tickets: Option<Vec<ApprovalRow>>,
    /// Resolve failures to warn about, one per verdict.
    pub(in crate::app) warnings: Vec<String>,
    /// The List failure, warned once until a poll succeeds.
    pub(in crate::app) list_error: Option<String>,
}

/// What the idle loop woke for: a key press, or the notices a background job left for a wake turn.
pub(in crate::app) enum Woken {
    Key(Option<Event>),
    Notices(Vec<Message>),
    /// An agent event arrived with no turn running: a child's settle after its spawn turn ended.
    ChildEvent(Box<frank_types::AgentEvent>),
    /// A cut connection's redial deadline passed: start the background redial.
    Redial,
    /// The daemon moved this chat's conversation to the named session or generation.
    Replaced(String),
    /// Another client started a turn on this session while the chat sat idle.
    Followed,
    /// The daemon closed the question on this idle chat's picker.
    AskClosed,
    /// A `/btw` side question ended, beside the turn or the idle chat that was running.
    Btw(frank_rpc::protocol::BtwOutcome),
    /// An `@` file lookup finished on its worker thread.
    Scanned(ScanDone),
    /// A library warning line sent to the chat's warning sink while the chat owns the screen.
    SinkWarning(String),
    /// A Ctrl+V clipboard read finished on its blocking thread.
    Pasted(Result<crate::state::Clipboard, String>),
    /// The active `/loop` is due for its next run, or has reached its duration cap.
    Loop,
    /// The approval journal is due to be read for held calls.
    ApprovalPoll,
    /// A background poll of a peer daemon's approval tickets ended.
    PeerApprovals(Result<PeerPollDone, JoinError>),
    /// A requested /restart is waiting and its poll is due.
    Restart,
    /// The watch of the installed binary is due to poll.
    Poll,
    /// The hub is due to be read for mail the root has not shown yet.
    Hub,
    /// The settings and theme files are due to be looked at for an edit.
    LookPoll,
    /// The running `task` children's transcripts are due to be read for the lines they gained.
    TailPoll,
    /// A probe ended, with the reason it ran.
    Probed(Why, Result<ProbeResult, JoinError>),
    /// The git status is due to be read again.
    GitDue,
    /// A git status read ended.
    GitRead(Result<Option<GitStatus>, JoinError>),
    /// A Providers tab credential read ended.
    ProvidersRead(Result<Result<Vec<ProviderInfo>>, JoinError>),
    /// The Models tab's token totals landed.
    UsageRead(Result<Result<std::collections::BTreeMap<String, u64>>, JoinError>),
    /// A message from the daemon feed.
    Feed(Feed),
    /// A /copy ended.
    Copied(Result<Result<(), String>, JoinError>),
    /// An info report ended.
    InfoDone(Result<cmd_info::Output, JoinError>),
    /// A pick's switch and its mirror landed.
    Switched(Result<Switched>),
    /// A `/login` reached a sign-in URL.
    InfoUrl(String),
}
impl Woken {
    /// The arm that woke the loop, for the start trace.
    pub(in crate::app) fn label(&self) -> &'static str {
        match self {
            Woken::Key(_) => "key",
            Woken::Notices(_) => "notices",
            Woken::ChildEvent(_) => "child event",
            Woken::Replaced(_) => "replaced",
            Woken::Followed => "followed",
            Woken::AskClosed => "ask closed",
            Woken::Btw(_) => "btw",
            Woken::Scanned(_) => "scanned",
            Woken::SinkWarning(_) => "sink warning",
            Woken::Pasted(_) => "pasted",
            Woken::Loop => "loop",
            Woken::ApprovalPoll => "approval poll",
            Woken::PeerApprovals(_) => "peer approvals",
            Woken::Restart => "restart",
            Woken::Poll => "watch poll",
            Woken::Redial => "redial",
            Woken::Hub => "hub",
            Woken::LookPoll => "look poll",
            Woken::TailPoll => "task tail",
            Woken::Probed(..) => "probed",
            Woken::GitDue => "git due",
            Woken::GitRead(_) => "git read",
            Woken::ProvidersRead(_) => "providers read",
            Woken::UsageRead(_) => "usage read",
            Woken::Feed(_) => "feed",
            Woken::Copied(_) => "copied",
            Woken::InfoDone(_) => "info done",
            Woken::Switched(_) => "switched",
            Woken::InfoUrl(_) => "info url",
        }
    }
}
/// What a turn runs on: the text the user typed or Frank generated (with where it came from), or a
/// wake the daemon started for a background job's notices, which this chat only follows.
pub(in crate::app) enum Prompt {
    Text(
        String,
        Vec<frank_types::ImageContent>,
        frank_types::hook::PromptSource,
    ),
    Notice(Vec<Message>),
}

impl Ui<'_> {
    pub(super) async fn woken_child_event(&mut self, event: Box<frank_types::AgentEvent>) -> bool {
        let started = std::time::Instant::now();
        stall::inject_event_block();
        let kind = stall::agent_kind(&event);
        // `true` when a child settled or a `task` card moved; the idle loop draws it one frame
        // later and publishes it.
        let moved = self.state.note_idle_event(&event);
        self.phase_daemon_ms = stall::elapsed_ms(started);
        kind.clone_into(&mut self.stall_event);
        self.hold_stall = false;
        self.flush_stall();
        moved
    }

    pub(super) async fn woken_replaced(
        &mut self,
        chat: &mut Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
        session: String,
    ) -> Result<Next> {
        // A reattach may adopt another mirror, so a page fetched for the old one is dropped.
        self.state.drop_load();
        let next = self.reattach_idle(chat, &session, keys).await;
        self.draw_taken_rejoin(chat);
        next
    }

    pub(super) fn woken_poll(&mut self) {
        self.check_watch();
    }

    pub(super) fn woken_btw(&mut self, outcome: frank_rpc::protocol::BtwOutcome) {
        self.state.finish_btw(&outcome);
    }

    pub(super) fn woken_scanned(&mut self, done: ScanDone) {
        self.state.finish_scan(done, self.look.select_max_visible);
    }

    pub(super) fn woken_sink_warning(&mut self, line: String) {
        self.state.push_warning(line);
    }

    pub(super) fn woken_feed_unavailable(&mut self, reason: String) {
        self.state
            .push_warning(format!("panel: daemon unavailable: {reason}"));
    }

    pub(super) fn woken_info_url(&mut self, url: String) {
        self.state.push_row_notice(url);
    }

    pub(super) async fn woken_ask_closed(&mut self, chat: &Chat) -> Result<()> {
        self.state.drop_closed_ask();
        self.publish_program_status();
        self.render(chat)
    }

    pub(super) async fn woken_followed(
        &mut self,
        chat: &mut Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        self.state.follow_foreign_turn();
        self.turn(chat, Prompt::Notice(Vec::new()), keys).await
    }

    pub(super) async fn woken_notices(
        &mut self,
        chat: &mut Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
        messages: Vec<frank_types::Message>,
    ) -> Result<Next> {
        self.state.push_wake_messages(&messages);
        self.turn(chat, Prompt::Notice(messages), keys).await
    }

    pub(super) async fn woken_tail_poll(&mut self) -> bool {
        self.poll_task_tails()
    }

    pub(super) async fn woken_hub(&mut self, hub: Option<&frank_tools_lanes::msg::Hub>) -> bool {
        // Only new mail takes a pass: the read runs on a timer, so an idle chat would
        // otherwise draw the whole frame on every one.
        self.hub_at = tokio::time::Instant::now() + self.prefs.hub_poll;
        hub.is_some_and(|hub| self.state.poll_hub(hub) > 0)
    }

    /// Every loop that draws the panel, idle or busy, publishes a daemon document through here.
    pub(super) fn apply_feed_state(&mut self, chat: &Chat, mut state: Box<PanelState>) {
        let started = std::time::Instant::now();
        // Home's ACCOUNTS balance line reads the sidebar's balances, which the plan-limit read on
        // the metrics index publishes from its own thread; a later feed message shows a new read.
        let seat_hold_secs = chat.panel_settings().usage_seat_hold_secs;
        // Home's ACCOUNTS block reads the plan-limit rows: a daemon feed that carries none falls
        // back to the chat's own read, the same way the panel document does.
        super::sidebar_feed::usage::fill_plan_rows(&mut state, self.agent_dir, seat_hold_secs);
        super::sidebar_feed::home::publish(&state, chat.panel_settings().waiting_view);
        self.state.set_pool(state.pool.as_ref().and_then(super::pool_counts));
        let root = &self.loaded_settings.get::<MsgSettings>().root_name;
        self.state.poll_agent_messages(
            chat.session_id().as_deref(),
            root,
            &state,
            self.agent_messages,
        );
        self.machine = state.machine.take();
        self.devices = state.devices.take();
        self.daemon_lanes = state.lanes.take().unwrap_or_default();
        self.daemon_roots = super::sidebar_feed::agents::root_sessions(
            state.sessions.as_deref().unwrap_or_default(),
        );
        self.where_runs = frank_lane_commands::where_runs::of_lanes(
            &self.settings,
            self.agent_dir,
            &self.daemon_lanes,
        );
        self.daemon_queue = state.queue.take().unwrap_or_default();
        // The top bar's tabs are drawn from the same rows, whichever loop the feed arrives in.
        let rows = state.sessions.take().unwrap_or_default();
        self.apply_tabs(chat, rows);
        self.feed_held = true;
        self.publish_panel(chat, false);
        self.phase_daemon_ms = stall::elapsed_ms(started);
        "feed".clone_into(&mut self.stall_event);
        self.hold_stall = false;
        self.flush_stall();
    }

    pub(super) fn woken_feed_state(&mut self, chat: &Chat, state: Box<PanelState>) {
        self.apply_feed_state(chat, state);
    }

    pub(super) async fn woken_providers_read(
        &mut self,
        joined: Result<Result<Vec<frank_panel_wire::ProviderInfo>>, tokio::task::JoinError>,
    ) {
        if let Some(text) = self.state.providers.finish(joined) {
            self.state.push_warning(text);
        }
        self.panel_shown = None;
    }

    pub(super) async fn woken_usage_read(
        &mut self,
        chat: &Chat,
        joined: Result<Result<std::collections::BTreeMap<String, u64>>, tokio::task::JoinError>,
    ) -> Result<()> {
        let note = self.models.usage.finish(joined);
        // The catalog rows carry the totals this read landed, so the pull that draws
        // them is due again now. A failed read leaves them out and its message stands.
        if note.is_none() {
            self.models.at = None;
        }
        self.models_note(note);
        self.publish_panel(chat, true);
        self.render(chat)
    }

    pub(super) async fn woken_switched(
        &mut self,
        chat: &Chat,
        switched: Result<super::super::remote::Switched>,
    ) {
        self.switching = None;
        let loaded = cmd_session::finish_choose(chat, &mut self.state, switched).await;
        // A switch that loaded moved the chat off the session the reply's follow was left on.
        if loaded {
            self.refollow = false;
        }
        digest::draw_pending(&mut self.state);
        if loaded {
            self.settle_extensions(chat);
            self.sync_model_view(chat);
        }
    }
}
