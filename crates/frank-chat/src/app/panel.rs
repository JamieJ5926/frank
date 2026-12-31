mod panel_inbox;
pub(super) mod roles_overview;
mod setup_cache;
pub(super) use panel_inbox::take_answered;
pub(super) use setup_cache::{drop_panel_setup, panel_setup, publish_inputs_landed};
use std::collections::BTreeMap;
use std::path::Path;
use std::pin::pin;
use std::time::{Duration, Instant};

use super::super::commands::entries::{self, Command, Timing};
use super::super::look_map;
use crate::child_nav::{self, ChildOp, ChildRef, agent_lane};
use crate::keys::key_id;
use crate::remote::RemoteChat as Chat;
use anyhow::{Result, bail};
use frank_lanes::children::ChildStatus;
use frank_archive::metrics;
use frank_chat_remote::remote::DAEMON_DRAINING;
use frank_runtime::panel::{self, CatalogModel, PanelInputs};
use frank_runtime::runtime::setup::{ROOT_ROLE, Setup, listing, load_rules};
use frank_sidebar::models_roles_view::RoleSave;
use frank_rpc::port::{CompactError, ModelChoice};
use frank_settings::{
    self,
    chat::BusyEnter,
    metrics::MetricsSettings,
    panel::{PanelAgentsScope, PanelDesign, PanelTab},
};
use frank_tools::jobs::job_views;
use frank_tools_lanes::tools::task::panel::subagent_views;
use frank_panel::tabs::agents::row_target;
use frank_panel::tabs::agents::subscribe::{AgentsView, Selected};
use frank_panel::tabs::models::roles_edit_table;
use frank_tui::fx::FxSurface;
use frank_tui::osc::{BlockedKind, ProgramStatus};
use frank_tui::sink::TtyOut;
use frank_tui_chat::chat::panel::{
    body_rect, chat_area, clamp_cols, divider_col, is_stacked, panel_area, strip_y, tab_at,
    wide_panel_cols,
};
use frank_tui_chat::chat::{FooterData, GitStatus, IssueShape, Look, PanelMode, PanelView, PendingRows, Selection, Viewport};
use frank_tui_chat::chat::screen::{ChromeOverlays, ask_reserve, chrome_rows};
use frank_types::AgentEvent;
use frank_types::InputModality;
use frank_types::LaneState;
use frank_panel_wire::{FileRowView, LaneInfo, LaneTier, PanelState, SessionPhase};
use frank_fmt::text::fill;
use ratatui::crossterm::event::DisableMouseCapture;
use ratatui::crossterm::event::EnableMouseCapture;
use ratatui::crossterm::event::Event;
use ratatui::crossterm::event::MouseButton;
use ratatui::crossterm::event::MouseEvent;
use ratatui::crossterm::event::MouseEventKind;
use ratatui::crossterm::event::{KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::layout::{Position, Rect, Size};
use tokio::sync::mpsc;
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;

use super::wake::PeerPollDone;
use super::{Flow, Hold, Next, Prompt, Waiting, read_status};
use crate::keymap::Action;
use crate::state::{ChatState, ChildMark, Overlay, composer::Message, thinking_label};
use frank_rpc::commands::approvals::{ApprovalRow, ApprovalsCall};

/// Sends `verdicts` to the daemon `chat`'s connection reaches, oldest first; returns the verdicts
/// it accepted, the last list it saw, and one warning per failed verdict.
async fn send_peer_verdicts(
    chat: &Chat,
    verdicts: Vec<(String, bool)>,
) -> (Vec<(String, bool)>, Option<Vec<ApprovalRow>>, Vec<String>) {
    let mut accepted = Vec::new();
    let mut listed = None;
    let mut warnings = Vec::new();
    for (ticket, approve) in verdicts {
        let call = ApprovalsCall::Resolve { ticket: ticket.clone(), approve };
        match chat.approvals(call).await {
            Ok(tickets) => {
                accepted.push((ticket, approve));
                listed = Some(tickets);
            }
            Err(error) => warnings.push(format!("approval {ticket}: {error:#}")),
        }
    }
    (accepted, listed, warnings)
}

/// One background poll of a peer daemon's approvals: sends the queued verdicts on `caller`, then
/// lists the daemon's pending tickets when none was accepted. The caller stays on the connection it
/// came from, so a poll never reaches a daemon the chat attached to while it ran.
async fn peer_poll(
    caller: frank_rpc::host::Caller,
    owner: Option<String>,
    verdicts: Vec<(String, bool)>,
) -> PeerPollDone {
    let mut accepted = Vec::new();
    let mut listed = None;
    let mut warnings = Vec::new();
    for (ticket, approve) in verdicts {
        let call = ApprovalsCall::Resolve { ticket: ticket.clone(), approve };
        match crate::remote::approvals_on(&caller, call).await {
            Ok(tickets) => {
                accepted.push((ticket, approve));
                listed = Some(tickets);
            }
            Err(error) => warnings.push(format!("approval {ticket}: {error:#}")),
        }
    }
    let mut list_error = None;
    if listed.is_none() {
        match crate::remote::approvals_on(&caller, ApprovalsCall::List).await {
            Ok(tickets) => listed = Some(tickets),
            Err(error) => list_error = Some(format!("{error:#}")),
        }
    }
    PeerPollDone {
        owner,
        accepted,
        tickets: listed,
        warnings,
        list_error,
    }
}

/// Whether the panel paints rows under its tab strip. Strip paints only the strip, so a tab's keys
/// have nothing to act on there.
pub(super) fn paints_rows(mode: PanelMode) -> bool {
    matches!(mode, PanelMode::Docked | PanelMode::Popup)
}

/// The terminal size, panel mode, tab and ask picker (`Some(editor open)`) a panel was laid out for.
pub(super) type ColumnStamp = (Size, PanelMode, usize, Option<bool>);

/// What the side panel shows: its mode, the selected registry tab, and the column's own strip
/// index while the column paints. The column keeps its own index for tabs the registry
/// has no entry for (Proxy, Gates, Units, IRC), so the selection alone misses a switch there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PanelShown {
    mode: PanelMode,
    selected: usize,
    column: Option<usize>,
}

/// The last frame's panel: its stamp and the rect it painted.
pub(super) type DrawnPanel = (ColumnStamp, Option<Rect>);

/// What a click on an Agents row does: a role heading toggles, an agent row opens the lane it names.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AgentsClick<'a> {
    Role(&'a str),
    Lane(&'a str),
}

/// The decision `agents_click` applies to row `index`. Pure, so the test drives the lane choice without
/// a whole chat `Ui`.
pub(super) fn agents_click_target<'a>(
    document: &'a PanelState,
    view: &AgentsView,
    cap: usize,
    index: usize,
) -> Option<AgentsClick<'a>> {
    match row_target(document, view, cap, index)? {
        Selected::Role(role) => Some(AgentsClick::Role(role)),
        Selected::Agent(agent) => Some(AgentsClick::Lane(agent_lane(agent))),
    }
}

/// A left press on the jump cue goes to the latest row. A press on the scrollbar column moves
/// the view to the bar's fraction. Returns whether either took the press.
pub(crate) fn transcript_press(state: &mut ChatState, viewport: &Viewport, mouse: &MouseEvent) -> bool {
    let point = Position::new(mouse.column, mouse.row);
    let on_cue = viewport.cue.is_some_and(|cue| cue.contains(point))
        && !viewport
            .covered
            .is_some_and(|covered| covered.contains(point));
    if on_cue {
        state.scroll.go_bottom();
        return true;
    }
    if let Some((row, answer)) = viewport.answer
        && row.contains(point)
        && !viewport.covered.is_some_and(|covered| covered.contains(point))
        && let Some(&top) = viewport.tops.get(answer)
    {
        state.scroll.set_offset(top);
        return true;
    }
    let pressed = bar_scroll(state, viewport, mouse);
    state.sidebar.bar_grab = pressed;
    pressed
}

/// Whether the pointer is on the scrollbar column, on the transcript rows it runs beside.
fn bar_hit(viewport: &Viewport, mouse: &MouseEvent) -> bool {
    viewport.bar == Some(mouse.column)
        && mouse.row >= viewport.area.y
        && mouse.row < viewport.area.bottom()
        && viewport.area.height > 1
}

/// Puts the transcript at the bar's fraction. A held press keeps scrolling in any column and
/// clamps to the top or the bottom when the pointer is above or below the rows.
pub(crate) fn bar_scroll(state: &mut ChatState, viewport: &Viewport, mouse: &MouseEvent) -> bool {
    if !state.sidebar.bar_grab && !bar_hit(viewport, mouse) {
        return false;
    }
    let span = usize::from(viewport.area.height.saturating_sub(1));
    if span == 0 {
        return false;
    }
    let row = usize::from(mouse.row.saturating_sub(viewport.area.y)).min(span);
    let offset = row * state.scroll.max_top() / span;
    state.scroll.set_offset(offset);
    true
}

/// A left press on transcript text starts a selection there. A press on the rows the transcript
/// did not paint or on a card over it starts nothing. Returns whether a selection started.
pub(crate) fn select_press(state: &mut ChatState, viewport: &Viewport, mouse: &MouseEvent) -> bool {
    let Some(at) = viewport.point_at(mouse.column, mouse.row) else {
        return false;
    };
    state.selection = Some(Selection::start(at, viewport.generation));
    true
}

/// A drag with the left button down on a selection moves the selection's head to the pointer.
/// A pointer above or below the transcript also scrolls it one row, so the drag reaches text
/// out of view.
pub(crate) fn select_drag(state: &mut ChatState, viewport: &Viewport, mouse: &MouseEvent) {
    let Some(selection) = state.selection.as_mut() else {
        return;
    };
    if let Some(head) = viewport.point_near(mouse.column, mouse.row) {
        selection.head = head;
    }
    if mouse.row < viewport.area.y {
        state.scroll.line_up(1);
    } else if mouse.row >= viewport.area.y.saturating_add(viewport.area.height) {
        state.scroll.line_down(1);
    }
}

/// Ends a selection's drag. True when the selection covers text, which stays painted for the
/// caller to copy; a click that covered nothing clears it.
pub(crate) fn select_release(state: &mut ChatState) -> bool {
    match state.selection {
        Some(selection) if !selection.is_empty() => true,
        _ => {
            state.selection = None;
            false
        }
    }
}

impl super::Ui<'_> {
    /// The side panel state a snapshot or frame is keyed on: the mode, the selected registry tab,
    /// and the column's strip index while the column paints.
    pub(super) fn panel_shown_now(&self) -> PanelShown {
        PanelShown {
            mode: self.state.sidebar.mode,
            selected: self.state.sidebar.selected(),
            column: paints_rows(self.state.sidebar.mode).then(frank_sidebar::active),
        }
    }

    /// The next side panel tick: one sample after the last snapshot, while a job runs, a read-only
    /// session is shown or a daemon feed document waits behind the sample gate. `None` when none of
    /// them needs one. The idle loop asks this after each paint, so a load the paint asked for starts here.
    pub(super) fn panel_deadline(&self) -> Option<Instant> {
        self.load_opened_inbox_item();
        let (at, _) = self.panel_last?;
        if self.panel_shown != Some(self.panel_shown_now()) {
            return Some(Instant::now());
        }
        (self.jobs_running || self.feed_held || self.state.read_only_path().is_some())
            .then(|| at + self.sample)
    }

    /// Whether anything a spinner or activity frame draws moved since the last call. The footer and status
    /// glyphs, the busy seconds, the retry wait and an open ask are what a tick changes on screen.
    pub(super) fn tick_changed(&mut self) -> bool {
        // The glyph an index shows, or `u32::MAX` when nothing draws one, so "no glyph" is its own key.
        fn glyph(frames: &[String], index: usize) -> u32 {
            if frames.is_empty() {
                u32::MAX
            } else {
                (index % frames.len()) as u32
            }
        }
        let busy = self.state.busy_elapsed();
        let footer = match busy {
            Some(_) => glyph(&self.look.footer.spinner_frames, self.state.spinner_frame()),
            None => u32::MAX,
        };
        let status = busy.map_or(u32::MAX, |elapsed| {
            super::clock::phase_frame(elapsed, &self.look, self.state.busy_phase()) as u32
        });
        // The activity slot draws from `activity_spinner_frames`, the Lanes/Landing/Build segments
        // from the footer frames at the same counter, and the topbar beat from the counter halved:
        // all three must move the key or their flips wait for an unrelated event to paint.
        let activity = if self.state.has_activities() {
            let a = glyph(&self.look.footer.activity_spinner_frames, self.state.activity_frame());
            let f = glyph(&self.look.footer.spinner_frames, self.state.activity_frame());
            let beat = ((self.state.activity_frame() / 2) % 2) as u32;
            (a.wrapping_mul(1_000_003) ^ f.wrapping_mul(1_009) ^ beat) % (u32::MAX - 1)
        } else {
            u32::MAX
        };
        let key = (
            footer,
            status,
            activity,
            busy.map_or(-1, |elapsed| elapsed.as_secs() as i64),
            self.state.retry_waiting(),
            self.state.ask.is_some(),
        );
        let changed = self.last_tick_key != Some(key); self.last_tick_key = Some(key);
        changed
    }

    /// Whether `publish_panel` would take a snapshot now, without taking one. The hold loops
    /// publish on a visible tick change, but a change the sample gate rejects must not be
    /// stranded: the next tick after the interval still publishes even though the tick key
    /// no longer moves. A snapshot is due at most once per `panel.sampleMs` in every phase, and at
    /// once on a phase or shown-tab change.
    pub(super) fn panel_due_now(&self) -> bool {
        let phase = self.state.panel_session().phase;
        let shown = self.panel_shown_now();
        self.panel_shown != Some(shown)
            || match self.panel_last {
                None => true,
                Some((at, last)) => last != phase || at.elapsed() >= self.sample,
            }
    }

    /// Takes a side panel snapshot when one is due: at most one per `panel.sampleMs` in every phase.
    /// A phase or shown-tab change publishes at once, and so does `force`, for a model, level or
    /// session change the panel must show without a wait. Spinner ticks repaint without rebuilding
    /// the snapshot. The snapshot goes to the server when one runs, and to the in-terminal panel
    /// always.
    pub(super) fn publish_panel(&mut self, chat: &Chat, force: bool) {
        let trace_at = std::time::Instant::now(); let session = self.state.panel_session();
        let phase = session.phase;
        // The sync may move the selection, so `shown` is read after it.
        self.sync_sidebar_selection();
        // The prefs save persists selection changes (a stepped HUD tab) the due gate would drop
        // on a pre-due quit; it early-returns when the snapshot is unchanged, so it stays ungated.
        self.save_panel_prefs(chat);
        self.sync_report_session(chat);
        let shown = self.panel_shown_now();
        // The device cache is the meter strip's only source and each feed carries its readings, so it is
        // written on every publish, not behind the due gate below.
        super::sidebar_feed::devices::publish(self);
        let due = force || self.panel_due_now();
        if !due {
            return;
        }
        if let Some(file) = chat.session_file()
            && let Some(dir) = file.parent()
        {
            child_nav::warm(dir);
        }
        // Only a snapshot that is taken reads the open child's file and writes the panel's settings.
        if self.state.read_only_path().is_some() {
            self.state.refresh_read_only();
        }
        let panel_settings = chat.panel_settings();
        frank_sidebar::set_agents_playbook_tag(panel_settings.agents_playbook_tag);
        frank_sidebar::set_agents_group_by_playbook(panel_settings.agents_group_by_playbook);
        frank_sidebar::set_agents_scope_all(panel_settings.agents_scope == PanelAgentsScope::All);
        super::sidebar_feed::home::record_unreachable_grace(self.loaded_settings);
        self.panel_last = Some((Instant::now(), phase));
        // Every publish builds from the latest feed state, so this one draws any document the gate held.
        self.feed_held = false; let turned = self.panel_shown != Some(shown);
        self.panel_shown = Some(shown); self.refresh_models(chat);
        super::start_trace("panel: models", trace_at);
        let (reasoning, level) = chat.thinking(); let jobs = chat.job_summaries();
        super::start_trace("panel: jobs", trace_at);
        self.jobs_running = jobs.iter().any(|job| job.running);
        let on_settings = self
            .state
            .panel_shows(PanelTab::Settings.id(), &self.limits.hud_tabs);
        if on_settings && (turned || self.settings_rows.is_none()) {
            // The sections flatten in Category::ALL order, so the rows group the way `frank config show` does.
            let loaded = Setup::load(chat.trust_override()).and_then(|setup| {
                Ok(listing::sections(&setup)?
                    .into_iter()
                    .flat_map(|(_, rows)| rows)
                    .collect())
            });
            if let Ok(rows) = loaded {
                self.settings_rows = Some(rows);
            }
        }
        // The column's strip picks the tab, and v2's sidebar selection does not follow it, so the
        // listing is read while the column shows Sessions. The read opens each session file, which
        // is why it runs on this tick and not on a frame.
        if self
            .state
            .panel_shows(PanelTab::Sessions.id(), &self.limits.hud_tabs)
            || self.state.sidebar.mode.open()
                && frank_sidebar::active_tab().eq_ignore_ascii_case(PanelTab::Sessions.id())
        {
            self.state
                .panel_sessions_refresh(chat.session_dir().as_deref(), self.sample);
            super::start_trace("panel: sessions", trace_at);
        }
        super::start_trace("panel: pre window", trace_at);
        let (usage, detail) = self.state.panel_window(
            || chat.tree(),
            chat.session_id(),
            panel_settings.usage_window_days,
            Duration::from_millis(panel_settings.detail_refresh_ms.max(1)),
        );
        super::start_trace("panel: window", trace_at);
        let (steering, follow_up) = self.state.panel_queue();
        let extensions = chat.extensions_view();
        let default_model = chat
            .default_model()
            .map(|(provider, id)| (provider.to_owned(), id.to_owned()));
        let lanes = self.panel_lanes(chat);
        // The chat's own session is the one live session this process knows; the daemon's feed lays its
        // Units section over this document, with every loaded session.
        let live_sessions: Vec<String> = chat.session_id().into_iter().collect();
        let todos = self.state.panel_todos();
        let job_infos = job_views(&jobs);
        let subagents = subagent_views(self.state.panel_subagents());
        super::start_trace("panel: lanes+views", trace_at);
        // The configured rules the Config page's Rules section lists: the same pool a run loads.
        let cached = panel_setup(self.agent_dir, chat.trust_override());
        let rules_unread;
        let rules = match &cached {
            Ok(held) => held.rules.as_slice(),
            Err(_) => {
                rules_unread = panel::rule_views(&load_rules(self.agent_dir, None, &mut Vec::new()));
                rules_unread.as_slice()
            }
        };
        let inputs = PanelInputs {
            protocol: format!("frank-rpc/{}", frank_rpc::protocol::PROTOCOL_VERSION),
            session_id: chat.session_id(),
            session_name: chat.session_name(),
            session,
            last_event_ms: self.state.panel_last_event_ms(),
            model_id: chat.model_id(),
            provider: Some(chat.provider()),
            thinking_level: reasoning
                .then_some(level)
                .and_then(thinking_label)
                .map(str::to_owned),
            window_tokens: chat.context_window(),
            chars_per_token: chat.chars_per_token(),
            last_reply: self.state.panel_last_reply(),
            todos: &todos,
            // The daemon's document lays its asks section over this one in `over_feed`: the live asks
            // belong to the daemon's chat, not to this client.
            asks: &[],
            jobs: &job_infos,
            subagents: &subagents,
            settings: if on_settings {
                self.settings_rows.clone()
            } else {
                None
            },
            sessions: self.state.panel_sessions(),
            steering,
            follow_up,
            sessions_shown: chat.panel_settings().sessions_shown,
            extensions: extensions.as_ref(),
            rules: Some(rules),
            usage: Some(&usage),
            detail: Some(&detail),
            usage_rows: panel_settings.usage_rows,
            providers: self.state.panel_providers(&self.limits.hud_tabs),
            catalog: &self.models.catalog,
            roles: &self.models.roles,
            files: &self.models.files.rows,
            default_model,
            models_show_usage: chat.panel_settings().models_show_usage,
            lanes: &lanes,
            live_sessions: &live_sessions,
            devices: &[],
            // The chat owns no agents section; the feed's rows are laid over this document below.
            agents: &[],
        };
        let local = panel::snapshot(&inputs);
        super::start_trace("panel: snapshot", trace_at);
        let mut document = {
            let feed = chat.feed();
            match feed.as_deref() {
                Some(feed) => local.over_feed(feed),
                None => local,
            }
        };
        // The usage section is built without the names; the usage feed job publishes them.
        if let Some(usage) = document.usage.as_mut() {
            usage.account_names = frank_sidebar::account_names();
        }
        // The Config tab's provider rows are drawn from these: what the document lacks takes the chat's
        // own read, the same way a daemon feed does in `apply_feed_state`.
        super::sidebar_feed::usage::fill_plan_rows(
            &mut document,
            self.agent_dir,
            panel_settings.usage_seat_hold_secs,
        );
        document.hooks = chat.hooks();
        self.state
            .sidebar
            .sync_document(&self.panel_tabs, document.extensions.as_ref());
        document.machine = self.machine.clone();
        document.where_runs = self.where_runs.clone();
        document.devices = self.devices.clone();
        // Asks the Providers tab for a credential read when that tab is selected, at most once per
        // `panel.providersProbeSecs`. The read runs on a blocking thread; the chat loop awaits it.
        if self
            .state
            .panel_shows(PanelTab::Providers.id(), &self.limits.hud_tabs)
        {
            let every = Duration::from_secs(chat.panel_settings().providers_probe_secs);
            match &cached {
                Ok(held) => self.state.providers.start(
                    self.agent_dir,
                    &held.setup.loaded.settings,
                    &chat.provider(),
                    &chat.model_id(),
                    every,
                ),
                Err(cause) => self
                    .state
                    .push_error(format!("the settings could not be read: {cause:#}")),
            }
        }
        self.document = Some(document);
        if self.feed_sidebar(chat) {
            self.state.sidebar.fx_trigger(FxSurface::NewRow, None);
        }
        super::start_trace("panel: feed", trace_at);
        super::start_trace("panel: total", trace_at);
    }

    /// Whether the Models tab is the one on screen.
    fn models_tab_open(&self) -> bool {
        self.state.sidebar.mode.open() && self.state.sidebar.selected_id() == PanelTab::Models.id()
    }

    /// The Models tab's rows: the catalog with its windows and token totals, and the `modelRoles`
    /// rows. Read on the first publish even with the tab closed, then at most every `MODELS_REFRESH`
    /// while the tab stays open. The token totals are read only while the tab is open, the first time
    /// at once. So a finished turn's tokens arrive without the publish path parsing
    /// `models.toml` or querying the metrics index on every tick. A save clears the stamp, so the
    /// next publish rereads, and so does a pull that failed or a setup found stale. A read that fails
    /// publishes no row taken
    /// from it and leaves the message `models_note` draws, so a broken file is never shown as the
    /// rows of the pull before it.
    fn refresh_models(&mut self, chat: &Chat) {
        // A walk found the held setup stale: the rows pulled from it are old, however recent.
        if setup_cache::take_stale_landed() {
            self.models.at = None;
        }
        // The first publish reads even with the tab closed, so the document carries the models
        // section before anyone opens the tab. The stamp then keeps closed publishes from reading.
        if !self.models_tab_open() && self.models.at.is_some() {
            return;
        }
        let stale = self
            .models
            .at
            .is_none_or(|at| at.elapsed() >= MODELS_REFRESH);
        let totals_unread = self.models_tab_open() && !self.models.totals_asked;
        if !stale && !totals_unread {
            return;
        }
        let models_at = Instant::now();
        let Ok(rows) = chat.catalog_models() else {
            return;
        };
        super::start_trace("models: catalog", models_at);
        self.models.at = Some(Instant::now());
        // A role the tab just wrote dropped the held setup, so it shows its new model at once.
        // The role rows, the file rows and the token totals all come from it, so a layer Frank
        // cannot read publishes none of them: the catalog is the only row the tab has read, and the
        // rows of the last pull beside a token total of zero would read as settings that loaded.
        let mut error = None;
        let held = match panel_setup(self.agent_dir, chat.trust_override()) {
            Ok(held) => Some(held),
            Err(cause) => {
                error = Some(format!("the settings could not be read: {cause:#}"));
                None
            }
        };
        let setup = held.as_ref().map(|held| &*held.setup);
        super::start_trace("models: setup", models_at);
        // The token totals come from the metrics index, read-only: the writer owns catching the
        // index up on every session journal, and the rows below do not need a catch-up. Only the
        // open tab draws them, so a chat that starts with the tab closed reads none. The read runs
        // on a blocking thread and lands on a later publish, which redraws the rows it changes.
        self.models.totals_asked |= self.models_tab_open();
        if self.models_tab_open()
            && setup
                .as_ref()
                .is_some_and(|setup| setup.loaded.settings.get::<MetricsSettings>().enabled)
        {
            let trust = chat.trust_override();
            self.models.usage.start(MODELS_REFRESH, move || {
                model_usage(&Setup::load(trust)?)
            });
        }
        let usage = self.models.usage.totals();
        super::start_trace("models: usage", models_at);
        match &setup {
            Some(setup) => {
                self.models.roles = roles_overview::role_rows(
                    &setup.loaded.settings.model_roles,
                    &chat.seat_roles(),
                    &rows,
                );
                self.read_files(setup);
            }
            None => {
                self.models.roles.clear(); self.models.files = FileCache::default();
            }
        }
        super::start_trace("models: roles+files", models_at);
        self.models.catalog = catalog_rows(&rows, usage.as_ref());
        super::start_trace("models: catalog rows", models_at);
        self.models_note(error);
    }

    /// Records the message this pull owes, or clears the one a pull that landed replaced. It is drawn
    /// under the tab's table and said once in the transcript, so a settings file Frank cannot read
    /// reads as the failure it is. A pull that failed is due again at the next one, so the rows and
    /// the message go as soon as the file reads, and the same failure is said once, not on every pull.
    pub(super) fn models_note(&mut self, error: Option<String>) {
        let Some(text) = error else {
            let Some(text) = self.models.error.take() else {
                return;
            };
            // A save's own failure is not a pull's to clear.
            let mut editor = roles_edit_table::editor();
            if editor.error.as_deref() == Some(text.as_str()) {
                editor.error = None;
            }
            return;
        };
        self.models.at = None;
        if self.models.error.as_deref() == Some(text.as_str()) {
            return;
        }
        roles_edit_table::editor().error = Some(text.clone());
        self.state.push_warning(format!("models: {text}")); self.models.error = Some(text);
    }

    /// The file rows and the paths a save writes, read once with the role rows. The loader's
    /// diagnostics are dropped: the tab draws the rows it can read and never fails the pull.
    fn read_files(&mut self, setup: &Setup) {
        let mut diagnostics = Vec::new();
        let roles: Vec<_> = frank_loader::scan(&setup.role_roots(), &mut diagnostics)
            .into_iter()
            .filter_map(Result::ok)
            .collect();
        let selected = setup.selected_profile();
        let playbooks = selected.playbooks(&mut diagnostics);
        self.models.files = FileCache {
            rows: frank_panel::tabs::models::role_layers::file_rows(
                &roles,
                &playbooks,
                Some(&selected.profile),
            ),
        };
    }

    /// Reads the approval journal for held calls and schedules the next read. A journal that cannot
    /// be read is reported once, not on every read. A peer daemon is asked on a task beside the
    /// loop, so a silent peer never holds keys or redraw. Returns whether a row was added.
    pub(super) fn poll_approvals(&mut self, chat: &Chat) -> bool {
        let owner = chat.approval_owner();
        let remote = chat.peer_name().is_some();
        self.state.approvals_remote = remote;
        self.state.drop_peer_verdicts_not_for(owner.as_deref());
        if remote {
            if self.peer_poll.is_none() {
                let verdicts = self.state.peer_verdicts_for(owner.as_deref());
                match chat.approvals_caller() {
                    Ok(caller) => {
                        self.peer_poll = Some(tokio::spawn(peer_poll(caller, owner, verdicts)));
                    }
                    Err(error) => {
                        let done = PeerPollDone {
                            owner,
                            accepted: Vec::new(),
                            tickets: None,
                            warnings: Vec::new(),
                            list_error: Some(format!("{error:#}")),
                        };
                        return self.peer_poll_landed(chat, Ok(done));
                    }
                }
            }
            self.approval_at = None;
            return false;
        }
        let dropped = self.state.drop_settled_approvals();
        let read = self
            .state
            .poll_approvals(chat.approval_session().as_deref());
        // A turn running here or a ticket this read found keeps the active period. Idle, an open journal
        // watch wakes the loop on each change, so no timer is armed; without a watch the idle period applies.
        let active = matches!(read, Ok(true)) || self.state.busy_elapsed().is_some();
        self.approval_at = if active {
            Some(tokio::time::Instant::now() + self.approvals_poll)
        } else if self.journal.is_some() {
            None
        } else {
            Some(tokio::time::Instant::now() + self.approvals_idle_poll)
        };
        match read {
            Ok(added) => {
                self.approval_warned = false;
                dropped || added
            }
            Err(error) => {
                if !self.approval_warned {
                    self.state
                        .push_warning(format!("approval journal: {error}"));
                }
                self.approval_warned = true;
                dropped
            }
        }
    }

    /// Applies a background peer approval poll: drops the verdicts the daemon accepted, shows its
    /// tickets when it still answers for the chat's daemon, warns, and arms the next poll. Returns
    /// whether a row changed.
    pub(super) fn peer_poll_landed(&mut self, chat: &Chat, done: Result<PeerPollDone, JoinError>) -> bool {
        self.peer_poll = None;
        let done = match done {
            Ok(done) => done,
            Err(error) => {
                self.arm_peer_poll_next(self.state.busy_elapsed().is_some());
                if !self.approval_warned {
                    self.state
                        .push_warning(format!("approval journal: {error}"));
                    self.approval_warned = true;
                }
                return false;
            }
        };
        for (ticket, _) in &done.accepted {
            self.state.remove_peer_verdict(ticket, done.owner.as_deref());
        }
        if done.owner != chat.approval_owner() {
            // The chat moved to another daemon while the poll ran; its tickets belong to the one it left.
            self.approval_at = Some(tokio::time::Instant::now());
            return false;
        }
        for warning in done.warnings {
            self.state.push_warning(warning);
        }
        let added = match done.tickets {
            Some(tickets) => {
                self.approval_warned = false;
                self.state.apply_peer_tickets(&tickets, done.owner)
            }
            None => {
                if let Some(error) = done.list_error
                    && !self.approval_warned
                {
                    self.state
                        .push_warning(format!("approval journal: {error}"));
                }
                self.approval_warned = true;
                false
            }
        };
        self.arm_peer_poll_next(added || self.state.busy_elapsed().is_some());
        added
    }

    /// Arms the next peer approval poll: the active period after a ticket or during a turn, else
    /// the idle period.
    fn arm_peer_poll_next(&mut self, active: bool) {
        self.approval_at = Some(
            tokio::time::Instant::now()
                + if active { self.approvals_poll } else { self.approvals_idle_poll },
        );
    }

    /// Sends every verdict answered on the prompts `chat`'s daemon showed and not sent yet. A verdict
    /// stays queued until its Resolve succeeds, so a failed send loses no answer. Returns the list
    /// the last accepted verdict left, if one was accepted.
    pub(in crate) async fn flush_peer_verdicts(&mut self, chat: &Chat) -> Option<Vec<ApprovalRow>> {
        let owner = chat.approval_owner();
        self.state.drop_peer_verdicts_not_for(owner.as_deref());
        let verdicts = self.state.peer_verdicts_for(owner.as_deref());
        let (accepted, listed, warnings) = send_peer_verdicts(chat, verdicts).await;
        for (ticket, _) in accepted {
            self.state.remove_peer_verdict(&ticket, owner.as_deref());
        }
        for warning in warnings {
            self.state.push_warning(warning);
        }
        listed
    }

    /// Reads the next approval poll now, so a chat that just moved to another daemon, or back, reads its
    /// tickets from the right place and re-arms the timer.
    pub(in crate) fn arm_approval_poll(&mut self) {
        self.approval_at = Some(tokio::time::Instant::now());
    }

    /// Reports the run state as OSC 7501: blocked while an ask or an approval waits on the user,
    /// else working while a turn runs, else the settled status of the last turn.
    pub(super) fn publish_program_status(&mut self) {
        // The open picker shows its question at `index`; a queued request opens at its first.
        let open = self
            .state
            .ask
            .as_ref()
            .map(|prompt| (&prompt.request, prompt.index))
            .or_else(|| self.state.asks.front().map(|request| (request, 0)));
        let status = if let Some((request, index)) = open {
            ProgramStatus::Blocked {
                kind: BlockedKind::Question,
                msg: request
                    .questions
                    .get(index)
                    .or_else(|| request.questions.first())
                    .map(|question| question.question.clone())
                    .unwrap_or_default(),
            }
        } else if let Some(tool_name) = self
            .state
            .approval
            .as_ref()
            .map(|prompt| prompt.view(0).tool_name.to_owned())
            .or_else(|| {
                self.state
                    .approvals
                    .front()
                    .map(|notice| notice.tool_name.clone())
            })
        {
            ProgramStatus::Blocked {
                kind: BlockedKind::Permission,
                msg: tool_name,
            }
        } else if self.state.busy_elapsed().is_some() {
            ProgramStatus::Working
        } else {
            self.program_settled.clone()
        };
        // An answer went back and the next turn has not begun: no `done` goes out in between, so the
        // terminal keeps its last report. A picker, an approval or a running turn clears the hold.
        if matches!(
            status,
            ProgramStatus::Blocked { .. } | ProgramStatus::Working
        ) {
            self.state.answer_sent = false;
        } else if self.state.answer_sent {
            return;
        }
        // A status report never fails a turn, so its write result is dropped.
        let _ = self.program_status.publish(&status);
    }

    /// Hands one agent event to the state, noting first the id the daemon echoed for the user
    /// message it carries, so the queued row that message belongs to is retired by id. Counts the
    /// event into the running goal round's turn budget too: a round past its bound is cut here,
    /// where a reply's own `Esc` cuts it.
    fn apply_agent_event(&mut self, chat: &Chat, event: AgentEvent, token: &CancellationToken) {
        let started = std::time::Instant::now(); super::stall::inject_event_block();
        let kind = super::stall::agent_kind(&event);
        let turn = self.goal_event(&event);
        if let AgentEvent::MessageStart {
            message: frank_types::Message::User(user),
        } = &event
        {
            let text = crate::state::user_text(&user.content);
            if let Some(client_id) = chat.take_landed(&text) {
                self.state.note_landed(client_id, text);
            }
        }
        self.state.apply(event);
        self.phase_daemon_ms = super::stall::elapsed_ms(started);
        self.stall_event = kind.to_owned(); self.flush_stall();
        let Some(cap) = self.goal_turn_cap else {
            return;
        };
        if !turn || token.is_cancelled() {
            return;
        }
        self.goal_turns += 1;
        if self.goal_turns < cap {
            return;
        }
        token.cancel();
        let notice = fill(
            &self.app.text_table.tui.goal.turn_limit_notice,
            &[("turns", &cap.to_string())],
        );
        self.state.push_notice(notice);
    }

    /// Queues the typed input onto the running reply as `kind`: a follow-up the model takes when it
    /// would stop, or a steering message it takes before its next call. Empty input queues nothing.
    /// Returns whether the daemon took the line: a refused queue gives the text back when it lands.
    /// A steer or follow-up runs off the key loop: it returns at once, with the daemon's answer landed
    /// later by `steer_landed` or `follow_landed`. While one is in flight, a further key of the same
    /// kind keeps its text in the box.
    pub(super) async fn queue_input(&mut self, chat: &Chat, kind: BusyEnter) -> bool {
        if kind != BusyEnter::FollowUp && self.state.steer_job.is_some() {
            if !self.state.input.expanded().trim().is_empty() {
                self.state.steer_waiting = Some(kind);
            }
            return false;
        }
        if kind == BusyEnter::FollowUp && self.state.follow_job.is_some() {
            return false;
        }
        let Some((text, images)) = self.state.take_message() else {
            return false;
        };
        self.state.persist_prompt(&text);
        let attached = frank_headless::run::expand_chat_mentions(
            &text,
            self.prefs.folder_mention_max_entries,
            &self.prefs.read,
            self.prefs.tools,
        );
        let sent = attached.text;
        let message = Message::from_images(&text, images.clone());
        let mut images = images;
        images.extend(attached.images);
        if kind != BusyEnter::FollowUp {
            self.state.steer_sent = Some(message);
            self.state.steer_job = Some(chat.begin_steer(&sent, images, kind == BusyEnter::Force));
        } else {
            self.state.follow_sent = Some(message);
            self.state.follow_job = Some(chat.begin_follow_up_images(&sent, images));
        }
        true
    }

    /// Queues `text` and its pictures onto the running reply as `kind`, without touching the input
    /// box. A refused send returns its message and the caller keeps the line.
    pub(super) async fn queue_text(
        &mut self,
        chat: &Chat,
        text: &str,
        images: Vec<frank_types::ImageContent>,
        kind: BusyEnter,
    ) -> Result<(), String> {
        let attached = frank_headless::run::expand_chat_mentions(
            text,
            self.prefs.folder_mention_max_entries,
            &self.prefs.read,
            self.prefs.tools,
        );
        let sent = attached.text;
        let kept = images.clone();
        let mut images = images;
        images.extend(attached.images);
        let queued = match kind {
            BusyEnter::Steer | BusyEnter::Force => chat
                .steer_images(&sent, images, kind == BusyEnter::Force)
                .await
                .map(|(client_id, text, id)| self.state.queue_steer(client_id, text, id, kept)),
            BusyEnter::FollowUp => chat
                .follow_up_images(&sent, images)
                .await
                .map(|(text, id)| self.state.queue_follow_up(text, id, kept)),
        };
        queued.map_err(|error| format!("{error:#}"))
    }

    /// Lands the steer whose job ended: its queued row on success, or its text and pictures back in the
    /// box with the error. `resend` is set where the key loop is live: then a press that waited on this
    /// steer is sent now. The turn end passes `false`, so that press stays in the box.
    pub(super) async fn steer_landed(
        &mut self,
        chat: &Chat,
        joined: Result<anyhow::Result<(String, String, Option<String>)>, tokio::task::JoinError>,
        resend: bool,
    ) {
        self.state.steer_job = None; let sent = self.state.steer_sent.take();
        let waiting = self.state.steer_waiting.take();
        match joined.map_err(anyhow::Error::from).and_then(|landed| landed) {
            Ok((client_id, shown, id)) => {
                let text = sent.as_ref().map(Message::text);
                let images = sent.map(Message::into_images).unwrap_or_default();
                self.state.queue_steer(client_id, shown, id, images);
                if let Some(text) = text
                    && let Some(on) =
                        frank_runtime::runtime::orchestrate_send(&text, &self.prefs.orchestrate_prompt)
                {
                    self.state.set_orchestrated(on);
                }
                if resend
                    && let Some(kind) = waiting
                    && !self.state.input.expanded().trim().is_empty()
                {
                    self.queue_input(chat, kind).await;
                }
            }
            Err(error) => {
                // Text typed while the steer flew goes after the failed one.
                if let Some(message) = sent {
                    self.state.edit_draft(|state| state.put_back(vec![message], "\n"));
                }
                self.state.push_error(format!("{error:#}"));
            }
        }
    }

    /// Lands the follow-up whose job ended: its queued row on success, or its text and pictures back
    /// in the box with the error. The pictures kept for the turn-end resend are the ones that rode
    /// the send.
    pub(super) fn follow_landed(
        &mut self,
        joined: Result<anyhow::Result<(String, Option<String>)>, tokio::task::JoinError>,
    ) {
        self.state.follow_job = None; let sent = self.state.follow_sent.take();
        match joined.map_err(anyhow::Error::from).and_then(|landed| landed) {
            Ok((shown, id)) => {
                let text = sent.as_ref().map(Message::text);
                let images = sent.map(Message::into_images).unwrap_or_default();
                self.state.queue_follow_up(shown, id, images);
                if let Some(text) = text
                    && let Some(on) =
                        frank_runtime::runtime::orchestrate_send(&text, &self.prefs.orchestrate_prompt)
                {
                    self.state.set_orchestrated(on);
                }
            }
            Err(error) => {
                // Both text and pictures give back on failure; what was typed since stays after the failed line.
                if let Some(message) = sent {
                    self.state.edit_draft(|state| {
                        // A box that already holds the failed line is replaced, not doubled.
                        if state.input.expanded() == message.text() {
                            state.input.take();
                        }
                        state.put_back(vec![message], "\n");
                    });
                }
                self.state.push_error(format!("{error:#}"));
            }
        }
    }

    /// Waits out a steer or follow-up whose RPC has not answered yet and lands its row into the
    /// queue. A dequeue or Esc right after the key would otherwise find the queue without it.
    pub(super) async fn settle_queue_jobs(&mut self, chat: &Chat) {
        if let Some(job) = self.state.follow_job.take() {
            self.follow_landed(job.await);
        }
        if let Some(job) = self.state.steer_job.take() {
            self.steer_landed(chat, job.await, false).await;
        }
    }

    /// The promote key: starts the daemon turning its newest follow-up into a steering message beside
    /// the loop, landed by `promote_landed`. A promote already in flight makes a second press do
    /// nothing (today it waited behind the first).
    pub(super) fn start_promote(&mut self, chat: &Chat) {
        if self.state.promote_job.is_some() {
            return;
        }
        self.state.promote_job = Some(chat.begin_promote_follow_up());
    }

    /// Lands the promote whose job ended: the pending rows follow only when the daemon promoted. A
    /// follow-up the model already took has left both, so `false` moves nothing.
    pub(super) fn promote_landed(
        &mut self,
        joined: Result<anyhow::Result<bool>, tokio::task::JoinError>,
    ) {
        self.state.promote_job = None;
        match joined.map_err(anyhow::Error::from).and_then(|landed| landed) {
            Ok(true) => {
                self.state.promote_newest_follow_up();
            }
            Ok(false) => {}
            Err(error) => self.state.push_error(format!("{error:#}")),
        }
    }

    /// Runs one agent turn for `text`, drawing and handling keys until it ends. Agent events,
    /// keys and ticks only change the state and mark the screen dirty; the frame tick draws a
    /// dirty screen at most `chat.redrawFps` times a second, with `panel.motion` off too (motion off only stops the spinner and activity advances) and moves the paced reveal on. A run
    /// that ends with text still held by the reveal keeps ticking until it is all shown, as
    /// jcode defers its stream's `Done` until the backlog drains.
    pub(super) async fn turn(
        &mut self,
        chat: &Chat,
        prompt: Prompt,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        let cancel = self.cancel; let leaving = self.leaving;
        self.state.start_turn();
        // The turn has started, so the hold ends and its `working` report is written by the publish below.
        self.state.answer_sent = false; self.publish_program_status();
        while self.queue.try_recv().is_ok() {}
        let token = cancel.child_token();
        let (agent_tx, mut agent_rx) = mpsc::unbounded_channel::<AgentEvent>();
        let mut on_event = |event: AgentEvent| {
            let _ = agent_tx.send(event);
        };
        // A line a draining daemon refuses is held for the new image, so keep its text, its pictures and
        // the number it was typed with before the send takes them.
        // A goal round's prompt is never held: a refused round stops the goal and `/goal resume` sends it again.
        let held = match &prompt {
            Prompt::Text(_, _, frank_types::hook::PromptSource::Goal) | Prompt::Notice(_) => None,
            Prompt::Text(text, images, source) => {
                Some((text.clone(), images.clone(), self.sending_line.take(), *source))
            }
        };
        let mut run = pin!(async {
            match prompt {
                Prompt::Text(text, images, source) => {
                    chat.send_images_from(source, &text, images, &token, &mut on_event)
                        .await
                }
                Prompt::Notice(messages) => chat.follow_wake(messages, &token, &mut on_event).await,
            }
        });
        let mut interrupted = false;
        // Set when the follow ends because a `/restart` takes over: the daemon turn keeps
        // running, so the tail below leaves its asks and held approvals alive for the
        // replacement's attach.
        let mut restarting = false; let mut switched = false;
        let mut tick = super::frame_timer(super::clock::spinner_tick(
            &self.look,
            self.prefs.static_tick,
        ));
        // Mail arriving mid-turn is the one case the user can answer while the sender still runs, so
        // the transcript card and `/reply` must land here and not only in the idle loop.
        let mut hub_tick = super::frame_timer(self.prefs.hub_poll);
        // A held call's verdict is read on the approval timer for the whole turn, so arm it when the idle
        // loop left it unarmed.
        if self.approval_at.is_none() {
            self.approval_at = Some(tokio::time::Instant::now() + self.approvals_poll);
        }
        // The redraw runs at the frame rate with motion off too: keys and streamed text draw on it.
        // Only the spinner and activity advances below read `animated`.
        let redraw_period = self.frame; let mut redraw = super::frame_timer(redraw_period);
        let mut activity_tick = super::clock::activity_timer(&self.look);
        let mut dirty = true;
        // A panel tab change or wheel turn seen while more input waits publishes or draws once the
        // input queue drains: a click's press and release arrive together, and a burst's last key
        // may change nothing, so no event can rely on the next one to draw.
        let mut panel_publish_pending = false;
        let mut panel_draw_pending = false;
        // When the loop last drew a frame, the effect frame or the full one. An effect's next frame
        // waits one `chat.redrawFps` period from here, as the idle loop's does.
        let mut fx_drawn = std::time::Instant::now();
        // The run's result once it has ended, while the reveal still shows what it streamed.
        let mut ended = None;
        let finished = loop {
            tokio::select! {
                // The run future goes before keys, so a turn's request is sent before keys that
                // waited behind the idle loop's probe turn into queued follow-ups. It is Pending
                // until the turn ends, so keys still come before the frame tick: neither a key
                // burst nor a fast stream can starve the frames. jcode app/turn.rs.
                biased;
                // First, because the turn future sends the daemon a cancel as soon as its token
                // is cancelled: a process that is ending must break before that future is polled.
                _ = leaving.cancelled() => break None,
                result = &mut run, if ended.is_none() => {
                    if let Some(stop) = self.turn_run_done(chat, &mut agent_rx, &token, result, &mut ended, &mut dirty) {
                        break stop;
                    }
                }
                maybe = keys.recv() => {
                    let Some(event) = maybe else {
                        bail!("the terminal input closed");
                    };
                    if let Some(stop) = self
                        .turn_key(
                            chat,
                            keys,
                            event,
                            &token,
                            &mut interrupted,
                            &mut restarting,
                            &mut switched,
                            &mut dirty,
                            &mut panel_publish_pending,
                            &mut panel_draw_pending,
                            &mut fx_drawn,
                        )
                        .await?
                    {
                        break stop;
                    }
                }
                _ = redraw.tick() => {
                    if let Some(stop) = self.turn_frame(
                        chat,
                        &mut ended,
                        &mut dirty,
                        &mut fx_drawn,
                        &mut panel_publish_pending,
                        &mut panel_draw_pending,
                    )? {
                        break stop;
                    }
                }
                state = self.feed.take_state() => { self.apply_feed_state(chat, state); dirty = true; }
                Some(event) = agent_rx.recv() => self.turn_agent_event(chat, event, &mut agent_rx, &token, &mut dirty),
                Some(joined) = super::info_done(&mut self.info_task) => {
                    self.info_finished(joined); dirty = true;
                }
                // A sign-in URL and device code draw while the reply runs, as they do on an idle chat.
                Some(url) = super::info_url(&mut self.info_urls) => {
                    self.woken_info_url(url); dirty = true;
                }
                Some(joined) = super::copy_done(&mut self.copy_task) => {
                    self.copy_finished(joined); dirty = true;
                }
                Some(outcome) = self.btw.recv() => {
                    self.state.finish_btw(&outcome); dirty = true;
                }
                Some(done) = self.scan.recv() => {
                    self.state.finish_scan(done, self.look.select_max_visible);
                    dirty = true;
                }
                Some(done) = self.paste.recv() => {
                    self.paste_finished(done); dirty = true;
                }
                Some(queued) = self.queue.recv() => {
                    self.state.adopt_queue(queued.steers, queued.follow_ups);
                    dirty = true;
                }
                _ = hub_tick.tick() => self.turn_hub(&mut dirty),
                Some(joined) = super::session_job(&mut self.state.load_job) => {
                    self.load_landed(chat, joined); dirty = true;
                }
                Some(joined) = super::session_job(&mut self.state.steer_job) => {
                    self.steer_landed(chat, joined, true).await;
                    dirty = true;
                }
                Some(joined) = super::session_job(&mut self.state.follow_job) => {
                    self.follow_landed(joined); dirty = true;
                }
                Some(joined) = super::session_job(&mut self.state.promote_job) => {
                    self.promote_landed(joined); dirty = true;
                }
                Some(joined) = super::session_job(&mut self.state.clear_job) => {
                    self.clear_landed(joined); dirty = true;
                }
                Some(joined) = super::session_job(&mut self.state.model_job) => {
                    crate::cmd_model::model_cycle_landed(chat, &mut self.state, joined);
                    self.sync_model_view(chat); dirty = true;
                }
                Some(joined) = super::session_job(&mut self.state.thinking_job) => {
                    crate::cmd_model::thinking_cycle_landed(&mut self.state, joined);
                    self.sync_model_view(chat);
                    dirty = true;
                }
                // A cancelled turn takes no new picker: the tool that asked is already stopping.
                Some(req) = self.asks.recv(), if !token.is_cancelled() => {
                    self.state.push_ask(req); self.publish_program_status();
                    dirty = true;
                }
                // A held call waits on its verdict in the journal, so its row is read on a timer.
                _ = tokio::time::sleep_until(self.approval_at.unwrap_or_else(tokio::time::Instant::now)), if self.approval_at.is_some() => {
                    dirty |= self.poll_approvals(chat);
                    self.publish_program_status();
                }
                Some(joined) = super::session_job(&mut self.peer_poll) => {
                    dirty |= self.peer_poll_landed(chat, joined);
                    self.publish_program_status();
                }
                _ = tokio::time::sleep_until(self.look_at) => {
                    dirty |= self.poll_look(chat);
                }
                _ = tick.tick() => self.turn_tick(&mut dirty),
                _ = activity_tick.tick(), if super::clock::animated(&self.look) => self.turn_activity(&mut dirty),
                // The animation's next frame paints the effects over the kept widget frame, as the
                // idle loop's does: a full draw for each one laid the whole transcript out again,
                // which is what a looping preset over a running tool cost. A frame with state to
                // draw is left to the frame tick below.
                () = super::due_at(super::fx_deadline(self.state.sidebar.next_tick(), &self.running_loops)
                    .map(|at| at.max(fx_drawn + redraw_period))), if !dirty => {
                    self.render_fx(chat)?;
                    fx_drawn = std::time::Instant::now();
                }
                _ = cancel.cancelled() => break None,
            }
        };
        self.turn_finish(chat, finished, &mut agent_rx, &token, held, interrupted, restarting, switched)
            .await
    }

    /// Handles one terminal event of a reply: a key runs its action, and a paste, mouse wheel or resize updates the
    /// screen. Some(stop) ends the reply's loop with that value; None keeps it running.
    #[allow(clippy::too_many_arguments)]
    async fn turn_key(
        &mut self,
        chat: &Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
        event: Event,
        token: &CancellationToken,
        interrupted: &mut bool,
        restarting: &mut bool,
        switched: &mut bool,
        dirty: &mut bool,
        panel_publish_pending: &mut bool,
        panel_draw_pending: &mut bool,
        fx_drawn: &mut Instant,
    ) -> Result<Option<Option<Result<Option<frank_rpc::port::CompactionFailed>>>>> {
        let input_at = std::time::Instant::now();
        self.hold_stall = true;
        let input_kind = match &event {
            Event::Key(_) => "key",
            Event::Paste(_) => "paste",
            Event::Mouse(_) => "mouse",
            Event::Resize(..) => "resize",
            _ => "input",
        };
        let mut drawn = false;
        match event {
            Event::Key(key) => {
                let panel_before = (self.panel_shown_now(), self.state.sidebar.hud_selected_index());
                let mut skip = false;
                if let Some(stop) = self
                    .turn_flow(
                        chat,
                        keys,
                        &key,
                        token,
                        interrupted,
                        restarting,
                        dirty,
                        &mut skip,
                    )
                    .await?
                {
                    return Ok(Some(stop));
                }
                if skip {
                    return Ok(None);
                }
                let panel_changed = panel_before != (self.panel_shown_now(), self.state.sidebar.hud_selected_index());
                *panel_publish_pending |= panel_changed;
                *panel_draw_pending |= panel_changed;
            }
            Event::Paste(text) => self.paste(&text),
            Event::Mouse(mouse) => {
                // A wheel turn draws on the event, not on the next frame tick; a burst
                // already waiting in `keys` is applied first and drawn once.
                let panel_before = (self.panel_shown_now(), self.state.sidebar.hud_selected_index());
                let (scrolled, flow) = self.wheel_turn(chat, mouse);
                if matches!(flow, Flow::LoadEarlier) {
                    self.start_load_earlier(chat);
                }
                let panel_changed = panel_before != (self.panel_shown_now(), self.state.sidebar.hud_selected_index());
                *panel_publish_pending |= panel_changed;
                *panel_draw_pending |= scrolled || panel_changed;
            }
            // The frame this pass draws clears first: a reply streaming while the window
            // changes size must not leave the old frame's cells behind it.
            Event::Resize(..) => self.resized = true,
            _ => {}
        }
        // Draw once the queue drains, so a burst or a click's press and release applies intermediate
        // tab changes without drawing them and still lands on the final shown tab at once.
        if keys.is_empty() && (*panel_publish_pending || *panel_draw_pending) {
            if *panel_publish_pending {
                self.publish_panel(chat, false);
            }
            self.render(chat)?;
            *fx_drawn = std::time::Instant::now();
            drawn = true;
            *panel_publish_pending = false;
            *panel_draw_pending = false;
        }
        if *interrupted || token.is_cancelled() {
            self.state.flush_stream();
        }
        self.publish_program_status();
        *dirty = !drawn;
        let nested = self.phase_layout_ms.saturating_add(self.phase_paint_ms);
        self.phase_input_ms = super::stall::elapsed_ms(input_at).saturating_sub(nested);
        self.stall_event = input_kind.to_owned();
        self.hold_stall = false;
        self.flush_stall();
        // A switch this input asked for (a picker, a tab, `/home`) leaves this reply: the idle loop
        // runs it, and the reply keeps running in the daemon under the session the chat leaves.
        if self.switch_waits() {
            // The reply's follow is left for the switch; a switch that is refused puts it back (`refollow`).
            self.refollow = true;
            *switched = true;
            return Ok(Some(Some(Ok(None))));
        }
        Ok(None)
    }

    /// The run future of a reply has finished. Its last events land; the reply ends once the reveal has shown what it
    /// streamed, and until then the result is held. Some(stop) ends the loop with that value.
    fn turn_run_done(
        &mut self,
        chat: &Chat,
        agent_rx: &mut mpsc::UnboundedReceiver<AgentEvent>,
        token: &CancellationToken,
        result: Result<Option<frank_rpc::port::CompactionFailed>>,
        ended: &mut Option<Result<Option<frank_rpc::port::CompactionFailed>>>,
        dirty: &mut bool,
    ) -> Option<Option<Result<Option<frank_rpc::port::CompactionFailed>>>> {
        while let Ok(event) = agent_rx.try_recv() {
            self.apply_agent_event(chat, event, token);
        }
        if token.is_cancelled() {
            self.state.flush_stream();
        }
        if self.state.stream_idle() {
            return Some(Some(result));
        }
        *ended = Some(result);
        *dirty = true;
        None
    }

    /// One event from the run's agent channel, and whatever else is already queued on it.
    fn turn_agent_event(
        &mut self,
        chat: &Chat,
        event: AgentEvent,
        agent_rx: &mut mpsc::UnboundedReceiver<AgentEvent>,
        token: &CancellationToken,
        dirty: &mut bool,
    ) {
        self.apply_agent_event(chat, event, token);
        while let Ok(event) = agent_rx.try_recv() {
            self.apply_agent_event(chat, event, token);
        }
        *dirty = true;
    }

    /// One activity tick of a reply: the activity spinner advances and a change publishes the status.
    fn turn_activity(&mut self, dirty: &mut bool) {
        self.state.advance_activity_spinner();
        *dirty |= self.tick_changed();
    }

    /// One hub poll of a reply: mail from the hub marks the screen dirty.
    fn turn_hub(&mut self, dirty: &mut bool) {
        if let Some(hub) = frank_tools_lanes::msg::shared() {
            *dirty |= self.state.poll_hub(&hub) > 0;
        }
    }

    /// One frame tick of a reply: the stream, the lane views and the task tails are read, and the screen is drawn when
    /// anything changed. Some(stop) ends the loop with that value once the reply has ended and its reveal is shown.
    #[allow(clippy::too_many_arguments)]
    fn turn_frame(
        &mut self,
        chat: &Chat,
        ended: &mut Option<Result<Option<frank_rpc::port::CompactionFailed>>>,
        dirty: &mut bool,
        fx_drawn: &mut Instant,
        panel_publish_pending: &mut bool,
        panel_draw_pending: &mut bool,
    ) -> Result<Option<Option<Result<Option<frank_rpc::port::CompactionFailed>>>>> {
        self.stall_event = "frame".to_owned();
        self.hold_stall = true;
        self.load_opened_inbox_item();
        *dirty |= self.state.stream_frame();
        // A lane chat in the panel is revealing text or has new text to show.
        *dirty |= crate::tab_mode::lane_view::take_frame();
        *dirty |= self.poll_task_tails();
        if ended.is_some() && self.state.stream_idle() {
            self.hold_stall = false;
            self.stall_event.clear();
            return Ok(Some(ended.take()));
        }
        if *dirty {
            self.publish_panel(chat, false);
            self.render(chat)?;
            *fx_drawn = std::time::Instant::now();
            *dirty = false;
            self.hold_stall = false;
            *panel_publish_pending = false;
            *panel_draw_pending = false;
            self.flush_stall();
        } else {
            self.hold_stall = false;
            self.stall_event.clear();
        }
        Ok(None)
    }

    /// One spinner tick of a reply: the spinner and the retry and ask clocks advance, and a change publishes the status.
    fn turn_tick(&mut self, dirty: &mut bool) {
        if super::clock::animated(&self.look) {
            self.state.advance_spinner();
        }
        let changed = self.tick_changed() | self.state.tick_retry() | self.state.drop_closed_ask();
        *dirty |= changed;
        if changed {
            self.publish_program_status();
        }
    }

    /// Runs the action of one key during a reply. Some(stop) ends the loop with that value. `skip` is set when the
    /// key ends its event early, so the loop goes on without the rest of the event's bookkeeping.
    #[allow(clippy::too_many_arguments)]
    async fn turn_flow(
        &mut self,
        chat: &Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
        key: &KeyEvent,
        token: &CancellationToken,
        interrupted: &mut bool,
        restarting: &mut bool,
        dirty: &mut bool,
        skip: &mut bool,
    ) -> Result<Option<Option<Result<Option<frank_rpc::port::CompactionFailed>>>>> {
        let flow = {
            let _key_phase = frank_chat_remote::rpc_wait::enter_key_phase();
            self.on_key(chat, key).await
        };
        match flow {
            Flow::Send if self.refuse_bash() => {}
            Flow::FollowUp | Flow::Steer if self.refuse_bash() => {}
            // The three send keys share one path: a built-in line runs as it does on Enter, whichever key sent it.
            flow @ (Flow::Send | Flow::FollowUp | Flow::Steer) => {
                let typed = self.state.input.expanded();
                if let Some((command, rest)) = entries::parse(typed.trim()) {
                    if command == Command::Restart {
                        // A line held for the reply's end needs an idle session, and the idle loop runs
                        // it before the restart gate: with the turn left streaming it would reach a busy
                        // daemon, or restart the daemon under the reply. So a held line stops the reply
                        // and the turn runs to its end, as the StopsReply arm does; the restart is asked
                        // now and the idle loop's gate execs after the held line. The draft is taken
                        // first, so the queue that interrupt_reply restores to the draft is kept.
                        if !self.waiting.is_empty() {
                            self.state.input.take();
                            if !token.is_cancelled() {
                                *interrupted |= self.interrupt_reply(chat, token).await;
                            }
                            self.refollow = true;
                            self.request_restart();
                            *dirty = true;
                            *skip = true;
                            return Ok(None);
                        }
                        // With no line held, the daemon owns the turn: leaving the follow without
                        // the cancel token keeps it streaming, and the idle loop's restart gate execs
                        // the replacement, whose attach follows the turn the daemon still runs.
                        self.state.input.take();
                        self.refollow = true;
                        self.request_restart();
                        *restarting = true;
                        return Ok(Some(Some(Ok(None))));
                    } else {
                        let timing = self.line_timing(chat, command, rest);
                        if let Some(why) = timing.why() {
                            let _ = frank_machine::process_log::write_line(&format!(
                                "frank: {} is held by the reply: {why}",
                                typed.trim()
                            ));
                        }
                        match timing {
                            Timing::Immediate => {
                                // Taken before the command runs, so a picker it opens keeps the
                                // query it writes into the box; a line the command refused goes back.
                                self.state.input.take();
                                if !self.run_now(chat, command, rest, keys).await? {
                                    self.state.set_input_text(&typed);
                                }
                            }
                            // The reply stops first, as Esc stops it. The idle loop runs the
                            // command once the stopped reply has returned, and notes the stop.
                            // An `/attach` that moves nothing prints its row and stops nothing.
                            Timing::StopsReply { .. } => {
                                self.state.input.take();
                                if command != Command::Attach
                                    || !self.refuse_attach(chat, rest)
                                {
                                    let stopped = !token.is_cancelled()
                                        && self.interrupt_reply(chat, token).await;
                                    *interrupted |= stopped;
                                    self.waiting.push_back(Waiting::Command {
                                        line: typed.trim().to_owned(),
                                        stopped,
                                    });
                                }
                            }
                            Timing::Queues { .. } => {
                                self.state.input.take();
                                let notice = fill(
                                    &self.state.texts().waits_for_reply_notice,
                                    &[("command", typed.trim())],
                                );
                                self.state.push_notice(notice);
                                self.waiting.push_back(Waiting::Command {
                                    line: typed.trim().to_owned(),
                                    stopped: false,
                                });
                            }
                            // Leaves the chat and keeps the reply running in the daemon, as the quit
                            // key does mid-reply (`quit_flow`): the exit says the reply is kept.
                            Timing::Leaves => {
                                self.state.input.take();
                                self.reply_kept.set(true);
                                return Ok(Some(None));
                            }
                        }
                    }
                } else if let Some(line) = self.unknown_slash(chat, typed.trim()) {
                    self.state.push_error(line);
                } else if self.paste_to_info(&typed) {
                } else {
                    let kind = match flow {
                        Flow::FollowUp => BusyEnter::FollowUp,
                        Flow::Steer => BusyEnter::Force,
                        _ => self.prefs.busy_enter,
                    };
                    self.queue_input(chat, kind).await;
                }
            }
            // A side question still running takes the interrupt key; a card
            // that already holds its answer does not, so Esc still stops the
            // reply it sits beside.
            Flow::Interrupt
                if !token.is_cancelled() && self.state.btw_running() =>
            {
                self.cancel_btw(chat).await;
            }
            Flow::Interrupt if !token.is_cancelled() => {
                if self.interrupt_reply(chat, token).await {
                    *interrupted = true;
                }
            }
            Flow::Quit => return Ok(Some(None)),
            Flow::Editor => {
                let draft = self.state.input.expanded();
                self.open_editor(chat, keys, &draft)?;
            }
            Flow::LaneEditor(draft) => self.open_lane_editor(chat, keys, &draft)?,
            // The page is fetched beside the loop, so a burst of page-ups does
            // not hold the frame.
            Flow::LoadEarlier => self.start_load_earlier(chat),
            Flow::Promote => self.start_promote(chat),
            Flow::Dequeue => self.dequeue_with_notice(chat).await,
            Flow::ReloadSettings(saved) => {
                let super::super::cmd_settings::Saved { cycle, setup, flush } = *saved;
                // Mid-reply the status line says `saved` at once, so the flush comes first.
                let flushed = flush.run();
                let drawn = cycle.id == "theme" || super::screen_key(cycle.id);
                match setup.and_then(|setup| {
                    self.refresh_settings_rows(&setup);
                    if drawn {
                        self.apply_setup(&setup)?;
                    }
                    Ok(())
                }) {
                    Ok(()) => {
                        if drawn && flushed.is_ok() {
                            self.state.push_status(cycle.notice());
                        } else if flushed.is_ok() {
                            self.state.push_status(format!("{} = {} (saved; the reload runs when this reply finishes)", cycle.id, cycle.value));
                        }
                    }
                    Err(error) => self.state.push_error(format!("{error:#}")),
                }
                if let Err(error) = flushed {
                    self.state.push_error(format!("{} = {} was written, but not flushed to disk: {error:#}", cycle.id, cycle.value));
                }
                self.settings_reload_pending = true;
            }
            // A model or level pick waits on a daemon that applies it only when the reply ends.
            Flow::Choose(
                pick @ (crate::state::Pick::Model | crate::state::Pick::Thinking),
                value,
            ) if !chat.turn_settings() => {
                let command = match pick {
                    crate::state::Pick::Model => "/model",
                    _ => "/thinking",
                };
                let notice = fill(
                    &self.state.texts().waits_for_reply_notice,
                    &[("command", command)],
                );
                self.state.push_notice(notice);
                self.queue_choice(Flow::Choose(pick, value), None);
            }
            // A picker choice or browser move: the shared handler acts on it here, and a choice
            // that moves the chat waits for the reply to stop or end.
            other => {
                if let Some(flow) = self.act_on_choice(chat, other).await {
                    self.hold_choice(chat, flow, token, interrupted).await;
                }
            }
        }
        Ok(None)
    }

    /// The tail of a reply once its loop has ended: the queue, the waits for steers and follows, the history it
    /// left, and the status it settles to.
    #[allow(clippy::too_many_arguments)]
    async fn turn_finish(
        &mut self,
        chat: &Chat,
        finished: Option<Result<Option<frank_rpc::port::CompactionFailed>>>,
        agent_rx: &mut mpsc::UnboundedReceiver<AgentEvent>,
        token: &CancellationToken,
        held: Option<(String, Vec<frank_types::ImageContent>, Option<u64>, frank_types::hook::PromptSource)>,
        interrupted: bool,
        restarting: bool,
        switched: bool,
    ) -> Result<Next> {
        let Some(result) = finished else {
            token.cancel(); self.drop_asks();
            return Ok(Next::Quit);
        };
        // A rejoin may have handed over the daemon's queue after the loop stopped reading it, and the next
        // turn discards it. Applied before the waits below, it cannot drop a row one of them lands. It lacks
        // what was delivered while the link was down, so those rows go and are not sent again. A switched
        // turn's queue belongs to the session the chat left.
        while let Ok(queued) = self.queue.try_recv() {
            if !switched {
                self.state.adopt_queue(queued.steers, queued.follow_ups);
            }
        }
        // The turn end waits for a steer still in flight before the queue is read, so the steer is not lost.
        if let Some(job) = self.state.steer_job.take() {
            let joined = job.await;
            self.steer_landed(chat, joined, false).await;
        }
        if let Some(job) = self.state.follow_job.take() {
            let joined = job.await;
            self.follow_landed(joined);
        }
        // A dequeue the key started must land before the queue below is read or resent, so the
        // resend and the clear cannot race it; `dequeue` waits out the in-flight job.
        if self.state.clear_job.is_some() {
            self.dequeue(chat).await;
        }
        // A switched turn's events belong to the session the chat left, so they are dropped here.
        while let Ok(event) = agent_rx.try_recv() {
            if !switched {
                self.apply_agent_event(chat, event, &token);
            }
        }
        // An Esc marks the reply the chat left, not the transcript a switch loaded.
        if interrupted && !switched {
            self.state.mark_interrupted();
        }
        // A rejoin during the turn reconciled nothing yet: its mirror draws the notice and the cards it
        // holds. The daemon still running the turn keeps its streamed calls for their events.
        let rejoin = chat.take_rejoined();
        if let Some(rejoin) = &rejoin {
            self.state.draw_rejoin(rejoin, &chat.history());
        }
        self.state
            .end_turn_as(rejoin.as_ref().is_some_and(|rejoin| rejoin.running));
        // A model or level the reply changed is on the session now; the footer and the picker show it.
        self.sync_model_view(chat);
        if self.state.take_history_moved() {
            self.reseed_after_compaction(chat).await;
        }
        // A message queued while the reply ran — during it, or during the compaction that closes
        // it — runs as the next turn, the way old Frank's live turn and pi's queue hand a queued
        // line back. An interrupted turn restores its queue into the input instead, so the lines
        // stay editable there. A switched turn's queue stays with the session it belongs to.
        if switched {
        } else if !token.is_cancelled() && result.is_err() {
            // The daemon still holds what was queued and delivers it with a later turn, so the
            // rows stay and nothing is resent from here.
        } else if interrupted || restarting || self.goal_turn_cap.is_some() {
            self.dequeue(chat).await;
        } else {
            let queued = self.state.own_queued();
            if queued.is_empty() {
                self.dequeue(chat).await;
            } else {
                match chat.clear_queued(queued).await {
                    Ok(dropped) => {
                        // Only what the daemon dropped is held: a message the loop already ran is not sent again.
                        let messages = self.state.take_dropped_queued(&dropped);
                        if !messages.is_empty() {
                            self.hold_message(Message::joined(messages, "\n\n"));
                        }
                    }
                    Err(error) => self.state.push_error(format!("{error:#}")),
                }
            }
        }
        if restarting || switched {
            // The daemon turn still streams: closing its asks reports abort to its tools and
            // denying its held calls kills them, so both stay live for the replacement's attach or
            // for the session the chat left.
        } else {
            // No turn is running, so no call is held: denying the leftovers releases any gate still waiting.
            self.state
                .clear_approvals(chat.approval_session().as_deref());
            self.flush_peer_verdicts(chat).await;
        }
        for warning in chat.take_warnings() {
            self.state.push_warning(warning);
        }
        // The refusal a draining daemon answers a new turn with (`DAEMON_DRAINING` in frank-chat-remote's connection).
        let drained = !token.is_cancelled()
            && match &result {
                Ok(Some(failed)) => failed.to_string().contains(DAEMON_DRAINING),
                Err(error) => format!("{error:#}").contains(DAEMON_DRAINING),
                Ok(None) => false,
            };
        match result {
            // The line was refused, not the turn: hold it for the new image and show one status line.
            _ if drained => {
                self.program_settled = ProgramStatus::Idle;
                // The line goes back in the queue every time, so a drain that refuses it again loses nothing,
                // and the status line is drawn once for the drain rather than once for each refusal, however
                // many lines the drain refuses and however often it refuses the same one.
                if let Some((text, images, line, source)) = held {
                    if !self.drain_noted {
                        self.drain_noted = true;
                        self.state.push_warning(
                            "the daemon is reloading; the line is held and sends when the new image answers"
                                .to_owned(),
                        );
                    }
                    self.resend_line(text, images, line, source);
                }
                // The next try waits the settings pause, so a long drain does not spin the queue.
                self.resend_at = Some(std::time::Instant::now() + chat.redial_pause());
            }
            // An interrupt settles idle even when the turn also failed; a restart or a session switch
            // starts the next turn at once, so it is not done.
            Ok(Some(failed)) => {
                let text = failed.to_string();
                self.program_settled = if interrupted {
                    ProgramStatus::Idle
                } else {
                    ProgramStatus::Error { msg: text.clone() }
                };
                self.state.fail_turn(text);
            }
            Err(error) if !token.is_cancelled() => {
                let text = format!("{error:#}");
                self.program_settled = if interrupted {
                    ProgramStatus::Idle
                } else {
                    ProgramStatus::Error { msg: text.clone() }
                };
                self.state.fail_turn(text);
            }
            _ => {
                self.program_settled =
                    if interrupted || token.is_cancelled() || restarting || switched {
                        ProgramStatus::Idle
                    } else {
                        ProgramStatus::Done
                    };
            }
        }
        self.state.panel_window_invalidate();
        self.publish_panel(chat, true);
        self.publish_program_status();
        Ok(Next::Idle)
    }

    /// The timing of a built-in typed while the reply runs. A daemon without `turn_settings` applies a model,
    /// a level or a fast mode only when the reply ends, so those commands wait for it there.
    pub(super) fn line_timing(&self, chat: &Chat, command: Command, rest: &str) -> Timing {
        // `/goal stop` while a goal round is the reply in flight stops it as Esc does, then runs
        // once it has stopped, so the stop is recorded on an idle session and no further round
        // starts. A restored active goal or one stopped while an ordinary reply runs keeps the
        // command's usual timing, so the unrelated reply is not interrupted.
        if command == Command::Goal
            && rest.trim() == "stop"
            && self.goal_turn_cap.is_some()
            && self
                .active_goal
                .as_ref()
                .is_some_and(|goal| goal.phase.is_active())
        {
            return Timing::StopsReply {
                why: "stopping a goal stops the round its reply is running",
            };
        }
        entries::timing_on(command, rest, chat.turn_settings(), chat.busy_commands())
    }

    /// Runs a built-in beside the reply or on any loop that draws. `false` when the command did not take the line.
    pub(super) async fn run_now(
        &mut self,
        chat: &Chat,
        command: Command,
        rest: &str,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<bool> {
        // Boxed: a goal run reaches the reply loop, which calls this again, so the future must not hold itself.
        let done = self.fetch_branch_view(chat, command).await
            && Box::pin(entries::run_immediate(self, chat, command, rest, keys)).await?;
        // The reply loop never reaches `sync_parts`, so the command's parts would stay on the wire until the reply ends.
        chat.want_parts(self.wanted_parts());
        Ok(done)
    }

    /// Holds a choice the reply loop cannot act on beside the reply. A move, a fork or a new session stops the
    /// reply at its pick, as Esc would, and the chat notes the stop once the move has run. A plan run waits for
    /// the reply to end. A switch leaves the session the reply follows (`queue_choice`).
    async fn hold_choice(
        &mut self,
        chat: &Chat,
        flow: Flow,
        token: &CancellationToken,
        interrupted: &mut bool,
    ) {
        if matches!(flow, Flow::Choose(crate::state::Pick::Session, _) | Flow::HomeAttach(_))
            && self.refuse_switch(chat)
        {
            return;
        }
        let command = match &flow {
            Flow::Choose(crate::state::Pick::Fork, _) => Some("/fork"),
            Flow::Choose(crate::state::Pick::BranchSummary, _) | Flow::Tree(_) => {
                Some("/tree")
            }
            Flow::HomeNew => Some("/new"),
            Flow::HomeAttach(_) | Flow::Choose(..) | Flow::ExecutePlan => None,
            _ => return,
        };
        let stopped = match command {
            Some(_) if !token.is_cancelled() => self.interrupt_reply(chat, token).await,
            _ => false,
        };
        *interrupted |= stopped;
        self.queue_choice(flow, command.filter(|_| stopped));
    }

    /// Refuses a session switch while this process runs a turn: leaving it would drop the reply.
    pub(super) fn refuse_switch(&mut self, chat: &Chat) -> bool {
        let running = chat.outside_turn_running();
        if running {
            self.state
                .push_error("session is busy: switch_session needs an idle session".to_owned());
        }
        running
    }

    /// Queues a choice that moves the chat until the loop holding it returns. `stopped` names the command whose
    /// stop of the reply the chat notes once the choice has run. A switch leaves the session the held loop
    /// follows, so what waited for that session is dropped, and the switch is the next thing that runs.
    pub(super) fn queue_choice(&mut self, flow: Flow, stopped: Option<&'static str>) {
        if matches!(
            flow,
            Flow::Choose(crate::state::Pick::Session, _) | Flow::HomeAttach(_)
        ) {
            self.drop_waiting_on_switch();
        }
        self.waiting.push_back(Waiting::Choice { flow, stopped });
    }

    /// Whether a queued choice is a switch, which the reply loop leaves its follow for.
    pub(super) fn switch_waits(&self) -> bool {
        self.waiting.iter().any(|next| {
            matches!(
                next,
                Waiting::Choice {
                    flow: Flow::Choose(crate::state::Pick::Session, _) | Flow::HomeAttach(_),
                    ..
                }
            )
        })
    }

    /// Drops what waited for the reply the chat left: a line typed during it belonged to that session.
    fn drop_waiting_on_switch(&mut self) {
        for next in std::mem::take(&mut self.waiting) {
            if let Waiting::Command { line, .. } = next {
                self.state
                    .push_notice(format!("{line} was not run: the chat switched sessions."));
            }
        }
    }

    /// Stops the reply the way Esc does: the queue goes back to the input, the token is cancelled
    /// and the open asks and approvals close. The dequeue waits out a clear the dequeue key already
    /// started, so the cancel never races it. Returns `true` when the stop counts as an interrupt;
    /// a retry that was cancelled instead reports its own row and returns `false`.
    async fn interrupt_reply(
        &mut self,
        chat: &Chat,
        token: &tokio_util::sync::CancellationToken,
    ) -> bool {
        // A steer/follow-up sent during a retry backoff whose job has not landed yet is not
        // in the queues the dequeue restores; await it first so it lands there, then goes
        // back to the input with the rest instead of to the session being stopped.
        self.settle_queue_jobs(chat).await;
        self.dequeue(chat).await; token.cancel();
        self.state.clear_asks();
        self.state
            .clear_approvals(chat.approval_session().as_deref());
        self.flush_peer_verdicts(chat).await;
        match self.state.cancel_retry() {
            Some(attempt) => {
                let texts = self.state.texts();
                let row = texts
                    .retry_failed_status
                    .replace("{attempt}", &attempt.to_string())
                    .replace("{reason}", &texts.retry_cancelled_reason);
                self.state.push_error(row);
                false
            }
            None => true,
        }
    }

    /// Draws the rejoin the chat took since it last drew one, for a reattach that ran outside a turn.
    pub(super) fn draw_taken_rejoin(&mut self, chat: &Chat) {
        if let Some(rejoin) = chat.take_rejoined() {
            self.state.draw_rejoin(&rejoin, &chat.history());
        }
    }

    /// Redraws the transcript from the daemon's compacted history after an auto-compaction moved it.
    /// The compaction facts come from the control entries, which every mirror carries, and the replay
    /// draws the compaction's row where its summary sits, so no row is pushed on top of it. A failed
    /// refresh shows its error and keeps the drawn rows.
    async fn reseed_after_compaction(&mut self, chat: &Chat) {
        match chat.refresh_with_window().await {
            Ok(()) => {
                self.state.note_compactions(&chat.control_entries());
                self.state.replace_history_with_floor(
                    &chat.history(),
                    None,
                    chat.earlier_messages(),
                    crate::cmd_session::local_message_floor(chat),
                    chat.history_round(),
                );
                self.state.clear_measured_context();
                self.state.push_last_compaction();
            }
            Err(error) => self.state.push_error(format!("{error:#}")),
        }
    }

    /// `/compact [instructions]`: summarises the session now, drawing and handling keys until it
    /// ends. Interrupt cancels it; the summary and the tokens it replaced show as a notice.
    pub(in crate) async fn compact(
        &mut self,
        chat: &Chat,
        instructions: &str,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        let token = self.cancel.child_token();
        let mut run = pin!(chat.compact(Some(instructions), &token));
        let Some((result, refused)) = self
            .await_run(chat, &token, &mut run, keys, Hold::Compacting)
            .await?
        else {
            return Ok(Next::Quit);
        };
        match result {
            Ok(_) => {
                // A compaction keeps the last reply in the context, so its context size is stale; the
                // footer shows unknown until the next reply. The replay draws the compaction's own row.
                self.state.note_compactions(&chat.control_entries());
                self.state.replace_history_with_floor(
                    &chat.history(),
                    None,
                    chat.earlier_messages(),
                    crate::cmd_session::local_message_floor(chat),
                    chat.history_round(),
                );
                self.state.clear_measured_context();
                self.state.push_last_compaction();
                self.state.fx_on_newest(FxSurface::Compaction);
            }
            Err(error) => {
                self.restore_held();
                let texts = self.state.texts();
                // Nothing to compact is a plain notice, not a failure: a short chat is not an error.
                let notice = matches!(error, CompactError::Nothing(_));
                let row = match error {
                    CompactError::Failed(reason) => {
                        texts.compaction_failed_status.replace("{reason}", &reason)
                    }
                    CompactError::Already => texts
                        .compaction_failed_status
                        .replace("{reason}", &texts.compaction_already_reason),
                    CompactError::Nothing(reason) => reason.to_string(),
                    CompactError::Cancelled => texts.compaction_cancelled_status.clone(),
                };
                if notice {
                    self.state.push_notice(row);
                } else {
                    self.state.push_error(row);
                }
            }
        }
        self.repush_refusal(refused);
        self.publish_panel(chat, false);
        Ok(Next::Idle)
    }

    /// The footer as drawn: the chat's own segments, plus the git status the watch last read.
    pub(super) fn footer_data(&self) -> FooterData {
        let tokens = look_map::footer_token_format(&self.look.footer);
        let mut footer = self.state.footer(
            &tokens,
            self.look.theme.footer.prefill_floor_ms,
            self.look.theme.footer.decode_floor_ms,
        );
        footer.git = self.git.as_ref().and_then(|git| git.status.clone());
        if let Some(child) = footer.child.as_mut() {
            child.back_key = self.prefs.keys.label(Action::Interrupt);
        }
        footer.vim_label = self
            .prefs
            .vim_mode
            .then(|| self.state.input.vim_view().label());
        footer
    }

    /// The terminal size, panel mode, tab and ask picker state a panel is laid out for.
    pub(super) fn column_stamp(&self, size: Size) -> ColumnStamp {
        let editor = self.state.ask.as_ref().map(|prompt| prompt.editor.is_some());
        (size, self.state.sidebar.mode, self.state.sidebar.selected(), editor)
    }

    /// Whether an open ask picker takes the column's keys and pastes. It does so in every panel mode,
    /// whether or not the column shows content rows and whether or not the column has focus.
    pub(super) fn column_hidden_by_ask(&self) -> bool {
        self.state.ask.is_some()
    }

    /// Where `view` puts the panel: the rect the panel paints in, `None` when there is no view.
    pub(super) fn lay_panel(&self, at: ColumnStamp, view: Option<&PanelView>) -> DrawnPanel {
        let screen = Rect::new(0, 0, at.0.width, at.0.height);
        let footer = !self.look.footer.segments.is_empty();
        let rect = view.and_then(|view| panel_area(screen, view, footer));
        (at, rect)
    }

    /// The side panel as drawn: its view while the panel is open and a snapshot has been taken.
    pub(super) fn panel_view(&mut self) -> Option<PanelView> {
        let document = self.document.as_ref()?;
        let limits = self.limits.clone();
        let Ok(size) = self.terminal.size() else {
            return None;
        };
        let screen = Rect::new(0, 0, size.width, size.height);
        let footer = !self.look.footer.segments.is_empty();
        // The transcript text width the screen lays out in: the scrollbar keeps two columns
        // (its bar and the blank before it) while the transcript overflows. A non-wrapping
        // float card is laid out inside that width, so the rows are too.
        let text_width = size.width.saturating_sub(if self.state.scroll.overflows() { 2 } else { 0 });
        // The rows a chat stacked under a docked panel needs, read before the sidebar is borrowed mutably.
        let docked_rows =
            (self.state.sidebar.mode == PanelMode::Docked).then(|| self.chat_rows(screen));
        // Likewise the rows a popup card leaves under it, which shorten the card's body.
        let popup_rows =
            (self.state.sidebar.mode == PanelMode::Popup).then(|| self.popup_reserve(screen, None));
        self.state
            .sidebar
            .mode
            .open()
            .then(|| {
                crate::progress_look::set_progress_look(&self.look.panel.theme);
                frank_sidebar::set_config_cursor(&self.look.panel.theme.panel_hooks_cursor);
                let strip_text = if self.state.sidebar.mode == PanelMode::Strip {
                    frank_sidebar::progress_strip_text()
                } else {
                    None
                };
                let theme_path =
                    frank_theme::chat_theme::theme_path(&self.prefs.theme, self.prefs.no_themes, self.agent_dir);
                let mut view = self.state.sidebar_view(
                    document,
                    &self.look,
                    limits,
                    strip_text,
                    screen,
                    footer,
                    text_width,
                    theme_path.as_deref(),
                    (!self.prefs.no_themes).then_some(self.prefs.theme.as_str()),
                    |view| {
                        // A side-by-side dock never reads the rows.
                        if let Some(rows) = docked_rows
                            && is_stacked(screen.width, view)
                        {
                            view.chat_rows = rows;
                        }
                        if let Some(rows) = popup_rows {
                            view.chat_rows = rows;
                        }
                        panel_area(screen, view, footer).map_or_else(
                            || {
                                u16::try_from(self.look.panel.theme.panel_todo_card_max_rows)
                                    .unwrap_or(u16::MAX)
                            },
                            |area| frank_sidebar::panel_body_area(area).height,
                        )
                    },
                );
                view.reading_view = frank_sidebar::inbox_reading_view();
                view
            })
            .map(|mut view| {
                if view.mode == PanelMode::Popup {
                    view.chat_rows = self.popup_reserve(screen, Some(&view));
                    let footer = !self.look.footer.segments.is_empty();
                    // A card with no row of tab content is not drawn: reserving the whole screen leaves it no rows.
                    if view.chat_rows > 0
                        && panel_area(screen, &view, footer)
                            .is_some_and(|area| frank_sidebar::panel_body_area(area).height == 0)
                    {
                        view.chat_rows = screen.height;
                    }
                }
                view
            })
    }

    /// The rows a chat stacked over the panel needs, from the inputs `render` builds the screen from:
    /// the chrome, plus the slash popup, the approval row, the ask picker, the `/issue` drawer and the
    /// sidechat strip while they are open.
    fn chat_rows(&self, screen: Rect) -> u16 {
        self.with_chrome_inputs(screen.width, |look, pending, status, footer, draft, overlays| {
            chrome_rows(look, screen, screen.width, screen.height, draft, pending, status, footer, overlays)
                .total()
        })
    }

    /// The rows a popup card leaves free for the open ask picker or an open approval row and what is
    /// under them, in the chat beside `view`; 0 with neither open.
    pub(super) fn popup_reserve(&self, screen: Rect, view: Option<&PanelView>) -> u16 {
        let footer_on = !self.look.footer.segments.is_empty();
        let area = chat_area(screen, view, footer_on, &self.look);
        let below = chat_area(screen, None, footer_on, &self.look).bottom().saturating_sub(area.bottom());
        self.with_chrome_inputs(area.width, |look, pending, status, footer, draft, overlays| {
            ask_reserve(look, screen, area.width, area.height, draft, pending, status, footer, overlays, below)
        })
    }

    /// Calls `lay` with the chrome inputs `render` builds the screen from, for a chat `width` cells wide.
    fn with_chrome_inputs<T>(
        &self,
        width: u16,
        lay: impl FnOnce(&Look, &PendingRows<'_>, bool, &FooterData, Option<&[String]>, &ChromeOverlays<'_>) -> T,
    ) -> T {
        let busy = self.state.busy_elapsed().is_some();
        let chrome = self.chrome_inputs(busy);
        let popup_lines = self
            .state
            .popup_for_focus()
            .map_or(0, |popup| popup.lines(width, &self.look).len());
        let approval_lines = chrome
            .approval_row()
            .map_or(0, |row| row.lines(usize::from(width), usize::MAX, &self.look).len());
        let ask = self.state.ask_view();
        let (btw_card, issue_card) = self.side_cards();
        let drawer_shape = self.limits.issue_shape == IssueShape::Drawer;
        let overlays = ChromeOverlays {
            popup_rows: u16::try_from(popup_lines).unwrap_or(u16::MAX),
            approval_rows: u16::try_from(approval_lines).unwrap_or(u16::MAX),
            approval_full: chrome.approval_row().is_some_and(|row| row.expanded),
            ask: ask.as_ref(),
            drawer: issue_card
                .as_deref()
                .filter(|_| drawer_shape && btw_card.is_none()),
            strip: drawer_shape
                && self
                    .state
                    .side_strip(&self.look.panel, &self.limits)
                    .is_some(),
        };
        lay(
            &self.look,
            &self.state.pending_rows(&chrome.dequeue, &chrome.promote),
            busy || chrome.hint.is_some(),
            &self.footer_data(),
            Some(chrome.composer(self.state.input.lines())),
            &overlays,
        )
    }

    /// True when the redesign Config page is the page the column paints (Settings tab, rows, Redesign).
    pub(super) fn config_page(&self) -> bool {
        self.state.sidebar.selected_id() == PanelTab::Settings.id() && paints_rows(self.state.sidebar.mode) && self.state.sidebar.design == PanelDesign::Redesign
    }

    /// Moves the Config page's cursor on a key `config_cursor_key` takes; false leaves the key to the
    /// column. An open list of values takes the keys first, so they move its mark and never the page.
    pub(super) fn config_page_key(&mut self, name: &str) -> bool {
        let view = &mut self.state.sidebar.views.settings;
        if frank_panel::tabs::settings::choosing(view) {
            let taken = frank_panel::tabs::settings::key(view, name);
            if taken {
                frank_sidebar::follow_config_cursor(0);
            }
            return taken;
        }
        let settings = self.document.as_ref().and_then(|document| document.settings.as_deref()).unwrap_or_default();
        crate::tab_mode::config_cursor_key(&mut self.state.sidebar.views.settings, settings, name)
    }

    /// The panel's keys. Ctrl-B cycles its mode. While the panel paints rows and the input is empty, the
    /// Settings tab takes first: the panel's row keys move its cursor, and a printable character or bare up
    /// and down is not taken here, so a `/` typed into a message and the prompt history still work. The row
    /// keys move the body cursor, which on the Hooks tab is the hook cursor and scrolls the tab to keep it on
    /// screen. On the Models tab the up and down keys walk the role
    /// rows, and Enter opens, saves and closes the model pick; each move scrolls the tab to keep the
    /// cursor row on screen. On the Agents tab Enter with an empty input opens the lane under the
    /// cursor in the panel column; the main transcript is not replaced. On the Home tab Enter with an
    /// empty input opens the lane under the cursor beside Home when `panel.agentsChatSplit` is on, and on
    /// the Agents tab when it is off. With a draft typed, Enter sends it. `id` names the key; `typed` is
    /// the character a printable press types.
    pub(super) fn panel_key(
        &mut self,
        chat: &Chat,
        id: Option<&str>,
        typed: Option<char>,
    ) -> Option<Flow> {
        if self.prefs.keys.matches(Action::PanelToggle, id) {
            let mode = self.state.sidebar.next_mode();
            self.set_panel_mode(mode);
            return Some(Flow::Continue);
        }
        if self.state.sidebar.mode == PanelMode::Strip {
            if self.prefs.keys.matches(Action::HudPlace, id) {
                self.state.sidebar.hud_cycle_place(self.limits.hud_place);
                return Some(Flow::Continue);
            }
            let wider = self.prefs.keys.matches(Action::HudWiden, id);
            if wider || self.prefs.keys.matches(Action::HudNarrow, id) {
                let screen = self.terminal.size().map_or(0, |size| size.width);
                self.state
                    .sidebar
                    .hud_step(wider, self.limits.hud_cols, screen);
                return Some(Flow::Continue);
            }
        }
        if self.state.sidebar.mode == PanelMode::Popup
            && self.prefs.keys.matches(Action::Interrupt, id)
        {
            // An open Config filter or edit takes the first Escape; with none open the tab refuses the key.
            if id == Some("escape")
                && self.config_page()
                && frank_panel::tabs::settings::key(&mut self.state.sidebar.views.settings, "escape")
            {
                frank_sidebar::follow_config_cursor(0);
            } else {
                self.set_panel_mode(PanelMode::Strip);
            }
            return Some(Flow::Continue);
        }
        if self.state.read_only_path().is_some() && self.prefs.keys.matches(Action::Interrupt, id) {
            self.child_op(chat, ChildOp::Back);
            return Some(Flow::Continue);
        }
        let empty = self.state.input.lines().iter().all(String::is_empty);
        // A blank Enter in Strip is the HUD's only when nothing else waits for it. A pending `/tree`
        // prompt and an idle chat's answered side question take it on the send path, and a queued
        // follow-up through promote_key.
        let hud_enter = empty
            && self.state.sidebar.mode == PanelMode::Strip
            && self.prefs.keys.matches(Action::Send, id)
            && !self.promote_key(id)
            && !self.state.tree_custom_pending()
            && !self.state.tree_label_pending()
            && !(self.state.busy_elapsed().is_none()
                && self.state.btw.as_ref().is_some_and(|card| {
                    !card.running && !card.question.is_empty() && card.answer.is_some()
                }));
        // In Strip, Enter on the HUD's Agents tab opens the lane on the Agents cursor, the row alt+j and
        // alt+k move.
        if hud_enter
            && self
                .state
                .panel_shows(PanelTab::Agents.id(), &self.limits.hud_tabs)
            && self.state.sidebar.agents_native()
            && let Some(lane) = self.agents_cursor_lane()
        {
            self.show_lane_in_panel(&lane);
            return Some(Flow::Continue);
        }
        // The minimised Work card has no row cursor, so Enter there opens the Work page: the panel docks on
        // it with the keys, and the next Enter opens the row under its cursor.
        if hud_enter
            && self.viewport.as_ref().is_some_and(|viewport| viewport.hud.is_some())
            && self
                .state
                .panel_shows(PanelTab::Inbox.id(), &self.limits.hud_tabs)
        {
            self.dock_work_page();
            return Some(Flow::Continue);
        }
        // On Home a queued follow-up keeps the key while the input has the focus: promote_key takes it.
        if (self.state.sidebar.selected_id() == PanelTab::Agents.id()
            || (self.state.sidebar.selected_id() == "home"
                && (frank_sidebar::focused() || !self.promote_key(id))))
            && self.state.sidebar.agents_native()
            && empty
            && self.prefs.keys.matches(Action::Send, id)
            && paints_rows(self.state.sidebar.mode)
        {
            // The column owns the Agents selection, so Enter acts on the row it highlights.
            if !self.agent_enter() {
                frank_sidebar::key(ratatui::crossterm::event::KeyCode::Enter);
            }
            return Some(Flow::Continue);
        }
        // Home's Enter is its own (`home::handle_key`), so the tab stays Home. A queued follow-up keeps the key,
        // and an open chat is not opened again.
        if self.state.sidebar.selected_id() == "home"
            && empty
            && self.prefs.keys.matches(Action::Send, id)
            && !self.promote_key(id)
            && paints_rows(self.state.sidebar.mode)
            && !frank_sidebar::lane_detail::is_open()
            && frank_sidebar::key(ratatui::crossterm::event::KeyCode::Enter)
        {
            return Some(Flow::Continue);
        }
        if self.state.read_only_path().is_some() && self.prefs.keys.matches(Action::Send, id) {
            // A `/` command is not chat for the child: it runs the chat's own command path, so
            // `/child next` still moves while the child view is open. Anything else is swallowed.
            if !self.state.input.expanded().starts_with('/') {
                let key = self.prefs.keys.label(Action::Interrupt);
                let line = if key.is_empty() {
                    "viewing a child".to_owned()
                } else {
                    format!("viewing a child: {key} to go back")
                };
                self.child_feedback(line, false);
                return Some(Flow::Continue);
            }
        }
        // The HUD strip answers with its digits in Strip mode: the item under its cursor, whatever tab is shown. A digit
        // with an empty input answers the item drawn with that option, or opens the item when the card did not draw
        // the option whole; a digit with no such option is typed as before. The docked column answers only while it
        // has focus (`inbox_column_digit`, from keys.rs), so a digit typed into the chat while the Inbox tab is merely
        // visible still types.
        if empty
            && self.state.sidebar.mode == PanelMode::Strip
            && let Some(digit) = id
                .map(str::to_owned)
                .or_else(|| typed.map(String::from))
                .and_then(|name| name.parse::<usize>().ok())
                .filter(|digit| (1..=9).contains(digit))
            && self.inbox_answer(digit)
        {
            return Some(Flow::Continue);
        }
        // A focused column takes plain keys even with a draft, so the Config page's filter and edit still get theirs.
        if !self.state.sidebar.mode.open() || !(empty || (self.config_page() && frank_sidebar::focused())) {
            return None;
        }
        let mut buf = [0u8; 4];
        let name: Option<&str> = match (id, typed) {
            (Some(name), _) => Some(name),
            (None, Some(c)) => Some(&*c.encode_utf8(&mut buf)),
            (None, None) => None,
        };
        // v2's Settings cursor takes keys only where its page is drawn, the redesign Config page: the row
        // keys, `/`, typed characters, backspace, escape and enter. The classic tab has its own cursor,
        // which the row keys below move.
        let config_page = self.config_page();
        let settings_key = if !config_page { None
        } else if empty && self.prefs.keys.matches(Action::PanelNextRow, id) { Some("down")
        } else if empty && self.prefs.keys.matches(Action::PanelPrevRow, id) { Some("up")
        } else if typed.is_some() || matches!(id, Some("backspace" | "escape" | "enter")) { name
        } else if matches!(id, Some("up" | "down")) && frank_panel::tabs::settings::choosing(&self.state.sidebar.views.settings) { name
        } else { None };
        if settings_key.is_some_and(|name| frank_panel::tabs::settings::key(&mut self.state.sidebar.views.settings, name)) {
            // Escape and the filter keys may leave the cursor's line where it was, under a scrolled view.
            frank_sidebar::follow_config_cursor(0);
            // An Enter in an inline edit left its value for `frank_settings` to write.
            if let Some(commit) = frank_panel::tabs::settings::take_commit(&mut self.state.sidebar.views.settings) {
                self.settings_commit(chat, &commit);
            }
            return Some(Flow::Continue);
        }
        // With a draft, only an open filter or edit (and `/`, which opens the filter) takes a key here.
        if !empty {
            return None;
        }
        if config_page && name == Some("enter") && self.settings_begin_edit() {
            frank_sidebar::follow_config_cursor(0);
            return Some(Flow::Continue);
        }
        // Only a focused column takes the letter: with the input focused it starts a message.
        if config_page && typed == Some('d') && frank_sidebar::focused() && self.settings_reset(chat) {
            frank_sidebar::follow_config_cursor(0);
            return Some(Flow::Continue);
        }
        if name == Some(" ")
            && self.state.sidebar.selected_id() == PanelTab::Settings.id()
            && paints_rows(self.state.sidebar.mode)
            && self.settings_toggle(chat)
        {
            return Some(Flow::Continue);
        }
        if let Some(flow) = self.models_key(chat, id, typed) {
            return Some(flow);
        }
        if self.prefs.keys.matches(Action::PanelNextTab, id) {
            if self.state.sidebar.step_tab(true, &self.limits.hud_tabs) {
                frank_sidebar::key(ratatui::crossterm::event::KeyCode::Char(']'));
            }
        } else if self.prefs.keys.matches(Action::PanelPrevTab, id) {
            if self.state.sidebar.step_tab(false, &self.limits.hud_tabs) {
                frank_sidebar::key(ratatui::crossterm::event::KeyCode::Char('['));
            }
        } else if self.prefs.keys.matches(Action::PanelTreeToggle, id) {
            self.state.sidebar.toggle_lanes_tree();
        } else if self.state.sidebar.selected_id() == PanelTab::Agents.id()
            && self.state.sidebar.agents_native()
            && paints_rows(self.state.sidebar.mode)
            && self.prefs.keys.matches(Action::PanelSettledToggle, id)
        {
            frank_sidebar::toggle_agents_active_only();
        } else if self.state.sidebar.selected_id() == PanelTab::Hooks.id()
            && self.prefs.keys.matches(Action::PanelNextRow, id)
        {
            if paints_rows(self.state.sidebar.mode) {
                frank_sidebar::key(ratatui::crossterm::event::KeyCode::Char('j'));
            } else {
                self.step_hook(1);
            }
        } else if self.state.sidebar.selected_id() == PanelTab::Hooks.id()
            && self.prefs.keys.matches(Action::PanelPrevRow, id)
        {
            if paints_rows(self.state.sidebar.mode) {
                frank_sidebar::key(ratatui::crossterm::event::KeyCode::Char('k'));
            } else {
                self.step_hook(-1);
            }
        } else if self.prefs.keys.matches(Action::PanelNextRow, id) {
            if paints_rows(self.state.sidebar.mode) {
                // Down, not `j`: the classic Settings tab types `j` into a filter or edit left open.
                use ratatui::crossterm::event::KeyCode;
                let settings = self.state.sidebar.selected_id() == PanelTab::Settings.id();
                frank_sidebar::key(if settings { KeyCode::Down } else { KeyCode::Char('j') });
            } else {
                self.step_hud_row(1);
            }
        } else if self.prefs.keys.matches(Action::PanelPrevRow, id) {
            if paints_rows(self.state.sidebar.mode) {
                use ratatui::crossterm::event::KeyCode;
                let settings = self.state.sidebar.selected_id() == PanelTab::Settings.id();
                frank_sidebar::key(if settings { KeyCode::Up } else { KeyCode::Char('k') });
            } else {
                self.step_hud_row(-1);
            }
        } else {
            let action = self
                .prefs
                .keys
                .matches(Action::PanelRefresh, id)
                .then(|| Action::PanelRefresh.id());
            if !self.state.panel_tab_key(action, &self.limits.hud_tabs) {
                return None;
            }
        }
        // A tab switch drops an open edit, so no draft survives onto another tab and nothing is written.
        frank_panel::tabs::models::roles_edit_table::editor().close();
        Some(Flow::Continue)
    }

    /// The row keys with no painted column. On the HUD's Inbox tab they move its cursor one listed item, two
    /// body rows, the answerable items and then the reports; the digit keys answer the answerable item at the
    /// cursor, or on a report the last answerable one, whose options the card still paints. On the classic
    /// Extensions tab they move its cursor one entry and scroll the card to it. On any other tab they scroll
    /// one row.
    fn step_hud_row(&mut self, delta: isize) {
        let tabs = &self.limits.hud_tabs;
        if self.state.panel_shows(PanelTab::Inbox.id(), tabs) {
            let last = self
                .document
                .as_ref()
                .and_then(|document| document.inbox.as_ref())
                .map_or(0, |inbox| inbox.items.len())
                .saturating_sub(1);
            // A key can land after the list shrank and before the next paint.
            self.state.sidebar.clamp_inbox_row(last + 1, tabs);
            let item = (self.state.sidebar.first_row(tabs) / 2)
                .saturating_add_signed(delta)
                .min(last);
            self.state.sidebar.jump_row(item * 2, tabs);
        } else if self.state.sidebar.design == PanelDesign::Classic
            && self.state.panel_shows(PanelTab::Extensions.id(), tabs)
        {
            // The redesign Config page also answers `panel_shows` for Extensions, and it has no such cursor.
            if let Some(row) = self.document.as_ref().and_then(|document| {
                frank_panel::tabs::extensions::step_cursor(
                    document,
                    &self.look.panel,
                    &self.state.sidebar.views.extensions,
                    delta,
                )
            }) {
                self.state.sidebar.jump_row(row, tabs);
            }
        } else {
            self.state.sidebar.nudge_row(delta, tabs);
        }
    }

    /// Answers with the option at position `digit`, through the daemon's inbox `Answer` call
    /// (`InboxCall::Answer`, the call `frank inbox answer` makes). The docked Inbox tab answers the row under
    /// its cursor, the row whose options its pane draws; the HUD strip answers the answerable open item under
    /// its cursor, and only the options its card or Inbox body painted whole (`hud_answer_target`), by the drawn item's id.
    /// With no card drawn the digit is left to the input. Says whether it took the digit: a digit for an option
    /// that is not on screen answers nothing and opens the item's reading view, where the next digit answers; a digit
    /// for a drawn item the feed no longer holds is taken and records nothing; and a digit with no option is left to
    /// the input. The item is not removed here: the call runs in the background, and the strip and the Inbox tab keep
    /// listing the item until the daemon's next feed document drops it. So a refused answer stays visible.
    fn inbox_answer(&mut self, digit: usize) -> bool {
        let column_inbox = self.state.sidebar.selected_id() == PanelTab::Inbox.id()
            && paints_rows(self.state.sidebar.mode);
        let target = if column_inbox {
            frank_sidebar::inbox_answer_target()
        } else {
            frank_tui_chat::chat::panel::hud_answer_target()
        };
        let Some((item, labels)) = target else {
            return false;
        };
        let Some(label) = labels.get(digit - 1).cloned() else {
            return false;
        };
        let gone = !column_inbox
            && !self
                .document
                .as_ref()
                .and_then(|document| document.inbox.as_ref())
                .is_some_and(|inbox| {
                    inbox.items.iter().any(|line| line.answerable() && line.id == item)
                });
        let Some(answer) = label else {
            if !gone {
                // The strip has no reading view, so the Work page docks first.
                if !column_inbox {
                    self.dock_work_page();
                }
                frank_sidebar::inbox_open_item(&item);
            }
            return true;
        };
        // A multi-select question's digit ticks its option instead of answering: the answer is Enter's.
        if column_inbox && frank_sidebar::inbox_tick_digit(digit) {
            return true;
        }
        // The HUD strip drops a multi-select question's ticks, so its digit answers nothing:
        // Enter in the reading view sends the ticks.
        let multi = !column_inbox
            && self
                .document
                .as_ref()
                .and_then(|document| document.inbox.as_ref())
                .is_some_and(|inbox| inbox.items.iter().any(|line| line.multi && line.id == item));
        if gone {
            panel_inbox::keep_answered(&item, &answer, &[]);
        } else if !multi {
            self.answer_inbox_item(item, answer, Vec::new());
        }
        true
    }

    /// Docks the panel on the Work page with the keys.
    fn dock_work_page(&mut self) {
        self.set_panel_mode(PanelMode::Docked);
        // `/panel inbox`'s path: it also pins the tab when `panel.tabs` leaves it out.
        self.show_painted_tab(PanelTab::Inbox.id());
        frank_sidebar::focus();
    }

    /// Sends `answer` to inbox item `item` through the daemon's inbox `Answer` call, the call `frank inbox answer`
    /// makes. It runs in the background; the item leaves the Inbox when the daemon's next feed document drops it.
    /// The next key can undo it (`take_answered`), once the daemon has accepted the answer.
    fn answer_inbox_item(&self, item: String, answer: String, selected: Vec<String>) {
        let accepted = super::sidebar_feed::inbox::answer(
            self.daemon.socket(),
            item.clone(),
            answer.clone(),
            selected.clone(),
        );
        panel_inbox::remember_answered(item, answer, selected, accepted);
    }

    /// Starts the load of the item the Inbox reading view just opened, in the background. The idle and turn loops and
    /// the tree loops `await_run`, `bash_run` and `extension_command` all start it. Its arrival asks for a frame
    /// through the lane view's wake: the idle and `await_run` loops wait on `frame_wanted`, the turn and `bash_run`
    /// loops take it on their redraw tick, and `extension_command` draws it on its next tick.
    pub(super) fn load_opened_inbox_item(&self) {
        if let Some(item) = frank_sidebar::inbox_take_body_request() {
            let socket = self.daemon.socket();
            tokio::spawn(async move {
                crate::tab_mode::load_inbox_body(socket, item).await;
                crate::tab_mode::lane_view::want_frame();
            });
        }
    }

    /// A digit with the docked column focused on the Inbox tab: answers the option at that position of the row
    /// under the cursor. Says whether it took the digit: an option that is not on screen opens the row's reading view
    /// and does not jump tabs; a digit with no such option keeps its tab jump.
    pub(super) fn inbox_column_digit(&mut self, c: char) -> bool {
        self.state.sidebar.selected_id() == PanelTab::Inbox.id()
            && paints_rows(self.state.sidebar.mode)
            && c.to_digit(10)
                .and_then(|digit| usize::try_from(digit).ok())
                .is_some_and(|digit| (1..=9).contains(&digit) && self.inbox_answer(digit))
    }

    /// While the Inbox reply box is open on the focused column, a plain key types into it: Enter sends the text to
    /// the item, Esc cancels it. Says whether it took the key.
    pub(super) fn inbox_reply_key(&self, key: &KeyEvent) -> bool {
        if !frank_sidebar::focused()
            || !paints_rows(self.state.sidebar.mode)
            || key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return false;
        }
        // Enter sends a multi-select question's ticked options, when the reading view has any.
        if key.code == ratatui::crossterm::event::KeyCode::Enter
            && let Some((item, selected)) = frank_sidebar::inbox_multi_enter()
        {
            self.answer_inbox_item(item, String::new(), selected);
            return true;
        }
        if !frank_sidebar::inbox_reply_open() {
            return false;
        }
        if let Some((item, answer)) = frank_sidebar::inbox_reply_key(key.code) {
            self.answer_inbox_item(item, answer, Vec::new());
        }
        true
    }

    /// Enter on the Agents or Home tab: the row the column highlights opens its lane. On the Agents tab the
    /// lane opens in the column body. On Home with `panel.agentsChatSplit` on it opens beside Home, as a
    /// click on the row does, and Home stays shown; with the split off it opens on the Agents tab. Says
    /// whether it took the key. A batch, a section or a root heading names no lane, so it is left to the
    /// column's own toggle.
    pub(super) fn agent_enter(&mut self) -> bool {
        let Some(lane) = self.agents_lane() else {
            return false;
        };
        if frank_sidebar::lane_detail::home_split_tab() {
            frank_sidebar::lane_detail::enter(&lane);
            if frank_sidebar::lane_detail::is_open() {
                self.take_lane_view_keys();
            }
        } else {
            self.show_lane_in_panel(&lane);
        }
        true
    }

    /// The side panel's state as a refresh snapshot carries it: the mode, the tab, and the column's painted
    /// label while the column paints. A column-only tab (Proxy, Gates, Units, IRC) has no v2 id, so the label
    /// is what keeps it.
    pub(super) fn panel_snapshot(&self) -> crate::refresh::PanelSnapshot {
        crate::refresh::PanelSnapshot {
            column: paints_rows(self.state.sidebar.mode)
                .then(|| frank_sidebar::label_at(frank_sidebar::active())),
            ..self.state.sidebar.snapshot()
        }
    }

    /// Tells the transcript which session the chat shows, so a result card is filled from that
    /// session's children only. A peer machine's session is no file here.
    pub(crate) fn sync_report_session(&mut self, chat: &Chat) {
        let file = chat.session_file().filter(|_| chat.peer_name().is_none());
        self.state.show_session(file.as_deref());
    }

    /// Keeps the session's saved panel state in step with the panel: written beside the session file when it
    /// changes, so a process that reopens the session opens the panel where it was (`refresh::read_panel_prefs`).
    /// A session whose file is not on disk yet has nothing to write beside (its first message creates the file).
    /// A chat that moves to another session (a picker, `/resume`) adopts that session's saved state rather than
    /// writing its own over it. The publish after a restore pushes the restored column tab, so the column label
    /// is read after that publish.
    pub(super) fn save_panel_prefs(&mut self, chat: &Chat) {
        let Some(file) = chat.session_file() else {
            return;
        };
        if !file.exists() || self.state.sidebar.restored_column() {
            return;
        }
        let now = self.panel_snapshot();
        let same_session = self
            .state
            .panel_saved
            .as_ref()
            .is_some_and(|(at, _)| *at == file);
        if same_session {
            if self
                .state
                .panel_saved
                .as_ref()
                .is_some_and(|(_, saved)| saved.as_ref() == Some(&now))
            {
                return;
            }
        } else {
            match crate::refresh::read_panel_prefs(&file) {
                // A sidecar that names a mode goes through set_panel_mode, which closes the lane view in a
                // mode with no column; the restore then sets the tab.
                Ok(Some(saved)) => {
                    if let Some(mode) = PanelMode::from_arm(&saved.mode) {
                        self.set_panel_mode(mode);
                    }
                    self.state.sidebar.restore(&saved);
                    self.state.panel_saved = Some((file, Some(saved)));
                    return;
                }
                Ok(None) => {}
                Err(reason) => {
                    self.state.push_warning(reason);
                    self.state.panel_saved = Some((file, None));
                    return;
                }
            }
        }
        if let Err(reason) = crate::refresh::write_panel_prefs(&file, &now) {
            self.state.push_warning(reason);
        }
        self.state.panel_saved = Some((file, Some(now)));
    }

    /// Docks the panel and selects the Agents tab, so the column paints its rows there. Both the lane
    /// view and the tile view open a lane from a row of that tree.
    fn show_agents_tab(&mut self) {
        if !paints_rows(self.state.sidebar.mode) {
            self.set_panel_mode(PanelMode::Docked);
        }
        if self.state.sidebar.selected_id() != PanelTab::Agents.id() {
            self.state.sidebar.select_id(PanelTab::Agents.id());
            self.show_sidebar_selection();
        }
    }

    /// Opens lane `lane` in the panel, the way Enter on its Agents row does. From the HUD or a closed
    /// panel the panel docks first. The Agents tab and the lane's row, when it has one, are selected, then the
    /// lane view opens. The main transcript is not touched: `/child` and the child keys are the way into one.
    pub(super) fn show_lane_in_panel(&mut self, lane: &str) {
        self.show_agents_tab();
        // Nothing opens when the panel has no Agents tab. A finished lane has no row once its result is
        // delivered or a later attempt started, and opens with no row selected.
        // A lane the column's view hides is refused, with one line naming `panel.agentsActiveOnly`:
        // no enter over a hidden row may flip the column to the All view.
        if self.state.sidebar.selected_id() == PanelTab::Agents.id() && self.state.sidebar.agents_native() {
            if frank_sidebar::select_agent_lane(lane) || !frank_sidebar::select_refused_hidden() {
                frank_sidebar::lane_detail::open(lane);
                if frank_sidebar::lane_detail::is_open() {
                    self.take_lane_view_keys();
                }
            } else {
                let line = if frank_sidebar::agents_active_only() {
                    "panel.agentsActiveOnly is on: alt+s shows every agent".to_owned()
                } else {
                    "the Agents column is on the active view: alt+s shows every agent".to_owned()
                };
                self.child_feedback(line, false);
            }
        }
    }

    /// When the docked body is narrower than the split needs and the wide column the panel-wide
    /// key sets would reach it, the width the wide layout gives; `None` otherwise.
    fn split_widen_cols(&self) -> Option<u16> {
        let (stamp, rect) = self.panel_rect.as_ref()?;
        let rect = (*rect)?;
        let (size, mode, _, _) = stamp;
        if *mode != PanelMode::Docked {
            return None;
        }
        let threshold = u16::try_from(frank_sidebar::agents_wide_cols()).unwrap_or(u16::MAX);
        if rect.width >= threshold {
            return None;
        }
        let wide = wide_panel_cols(size.width, self.limits.min_cols, self.limits.chat_min_cols)?;
        (wide >= threshold).then_some(wide)
    }

    /// Offers the Agents and Home bodies their split layout controls before their lane composer or tree handles the key.
    pub(super) fn agents_chat_split_control(
        &mut self,
        chat: &Chat,
        key: &KeyEvent,
        id: Option<&str>,
    ) -> bool {
        if !paints_rows(self.state.sidebar.mode)
            || !self.state.sidebar.agents_native()
            || !frank_sidebar::lane_detail::agents_split_tab()
            || !self.panel_rect.and_then(|drawn| drawn.1).is_some_and(|rect| !rect.is_empty())
            || self.state.side.focus
            || matches!(self.state.overlay, Overlay::Settings(_))
        {
            return false;
        }
        let focused = frank_sidebar::focused();
        // An unfocused panel takes chords, not unmodified keys meant for the main composer.
        let chord = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if (focused || chord) && crate::tab_mode::agents_chat_split_key(&self.prefs.keys, id) {
            if key.kind == KeyEventKind::Press {
                let who = frank_settings::who_user("panel-settings", chat.session_id().as_deref());
                let widen = self.split_widen_cols();
                if widen.is_some() && frank_sidebar::agents_chat_split_enabled() {
                    // The split is on but the docked body is too narrow to draw it: widen, the
                    // same state the panel-wide key sets, instead of turning the split off.
                    self.state.sidebar.wide = true;
                    self.panel_shown = None;
                } else {
                    match crate::tab_mode::toggle_agents_chat_split(chat.trust_override(), &who) {
                        Ok(line) => {
                            if widen.is_some() {
                                self.state.sidebar.wide = true;
                            }
                            self.settings_rows = None;
                            self.panel_shown = None;
                            self.state.push_notice(line);
                        }
                        Err(error) => self.state.push_error(format!("{error:#}")),
                    }
                }
            }
            true
        } else {
            focused
                && crate::tab_mode::handle_agents_chat_pane_focus_key(&self.prefs.keys, key, id)
        }
    }

    /// Gives the column the keys while the lane view is open. `release_lane_view_keys` gives them back.
    fn take_lane_view_keys(&mut self) {
        frank_sidebar::focus();
    }

    /// `t` on the Agents or Home tab: the highlighted lane joins the lane view's tiles and the view
    /// shows, so several lanes stay in view at once. The view shows on the Agents tab, or on Home when
    /// Home is up with `panel.agentsChatSplit` on. Says whether it took the key: a row that names no lane
    /// leaves it to the column.
    pub(super) fn agent_tile(&mut self) -> bool {
        let Some(lane) = self.agents_lane() else {
            return false;
        };
        if !frank_sidebar::lane_detail::home_split_tab() {
            self.show_agents_tab();
        }
        frank_sidebar::lane_detail::tile(&lane);
        if frank_sidebar::lane_detail::is_open() {
            self.take_lane_view_keys();
        }
        true
    }

    /// The lane of the Agents row the cursor sits on, the row the HUD's alt+j and alt+k move. A role
    /// heading or a batch names no lane, so Enter there opens nothing.
    fn agents_cursor_lane(&self) -> Option<String> {
        let document = self.document.as_ref()?;
        let views = &self.state.sidebar.views.agents;
        match agents_click_target(document, views, self.limits.agent_rows, views.cursor)? {
            AgentsClick::Lane(lane) => Some(lane.to_owned()),
            AgentsClick::Role(_) => None,
        }
    }

    /// The lane of the Agents row the column highlights, when the column paints its rows on the
    /// Agents or Home tab. A batch, a section or a root heading names no lane.
    fn agents_lane(&self) -> Option<String> {
        if !paints_rows(self.state.sidebar.mode)
            || !self.state.sidebar.agents_native()
            || !frank_sidebar::active_builtin().is_some_and(|id| {
                id.eq_ignore_ascii_case(PanelTab::Agents.id()) || id.eq_ignore_ascii_case("home")
            })
        {
            return None;
        }
        frank_sidebar::selected_agent_lane()
    }

    /// The lane view closed: the keys go back to the main input.
    pub(in crate) fn release_lane_view_keys(&mut self) {
        frank_sidebar::blur();
    }

    /// While the lane view is open: Esc (`app.interrupt`) closes it and the Agents tree shows with the
    /// same row selected. With the column focused the view owns the keys: its composer owns the text,
    /// so the chat's root input is not consulted. Send goes to the view, which sends the composer's
    /// text or closes itself when the composer is empty. Unfocused, a list open on the main input takes
    /// Esc before the view does; a file scan
    /// still running has drawn no list, so it does not. While an ask picker is open the view's focused
    /// key handling yields, so the picker takes the keys; the view's Interrupt key still closes it and
    /// alt+j and alt+k still scroll it, and the focused swallow does not run. Says whether it took the key.
    pub(super) fn lane_view_key(&mut self, key: &KeyEvent) -> bool {
        if !frank_sidebar::lane_detail::is_open() {
            return false;
        }
        let id = key_id(key);
        let id = id.as_deref();
        let focused = frank_sidebar::focused() && self.state.ask.is_none();
        let tree = focused && frank_sidebar::lane_detail::agents_tree_focused();
        if tree && !self.prefs.keys.matches(Action::Interrupt, id) {
            return false;
        }
        // While the lane composer has focus the open view takes every key it binds first.
        if focused && !tree && frank_sidebar::lane_detail::key(key) {
            if let Some(rest) = frank_sidebar::lane_detail::take_tab() {
                let started = crate::commands::tab::open_from_view(self, &rest);
                frank_sidebar::lane_detail::tab_started(started);
            }
            if !frank_sidebar::lane_detail::is_open() {
                self.release_lane_view_keys();
            }
            return true;
        }
        if self.prefs.keys.matches(Action::Interrupt, id) {
            // The list `settings_key` or `popup_key` closes with this key goes first. An ask, an
            // approval or a /tree prompt takes the key ahead of `popup_key`, so the view still
            // closes under one.
            let list_takes = match self.state.overlay {
                Overlay::Settings(_) => true,
                Overlay::Complete { drawer: false, .. } => {
                    !self.state.side.focus
                        && self.state.ask.is_none()
                        && self.state.approval_view().is_none()
                        && !self.state.tree_custom_pending()
                        && !self.state.tree_label_pending()
                }
                _ => false,
            };
            if !focused && list_takes {
                return false;
            }
            // On Home with the split painted and the chat half focused, Esc moves focus to the AGENTS list and the chat stays open.
            if focused && !tree && frank_sidebar::focus_agents_list_from_chat() {
                return true;
            }
            // A file scan still running on the main input ends with the view: its list must not open after it closes.
            if matches!(self.state.overlay, Overlay::Scanning { drawer: false, .. }) {
                self.state.cancel_scan();
            }
            frank_sidebar::lane_detail::close();
            self.release_lane_view_keys();
            return true;
        }
        // alt+j and alt+k scroll the open view a line, as Down and Up do, and never move the Agents cursor.
        if self.prefs.keys.matches(Action::PanelNextRow, id) {
            frank_sidebar::lane_detail::wheel(false, 1);
            return true;
        }
        if self.prefs.keys.matches(Action::PanelPrevRow, id) {
            frank_sidebar::lane_detail::wheel(true, 1);
            return true;
        }
        if !focused {
            return false;
        }
        // A plain key the view did not take is still swallowed, so it never reaches the Agents column.
        !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
    }

    /// Runs one `/child` op or one child key over the child list, and says whether a child view
    /// is (or was) open, so the focused column's Escape can fall through to blur when none is.
    pub(in crate) fn child_op(&mut self, chat: &Chat, op: ChildOp) -> bool {
        let was_open = self.state.read_only_path().is_some();
        let rows = self.roster_rows(chat);
        match op {
            ChildOp::List => {
                if rows.is_empty() {
                    self.child_feedback("no children".to_owned(), false);
                } else {
                    let current = self.state.read_only_path().map(Path::to_path_buf);
                    let mut lines = vec!["children".to_owned()];
                    for (index, row) in rows.iter().enumerate() {
                        let mut line = format!("  {} {} {}", index + 1, row.label, row.id);
                        if current.as_deref() == Some(row.path.as_path()) {
                            line.push_str(" open");
                        }
                        lines.push(line);
                    }
                    let separator = if self.state.read_only_mark().is_some() {
                        " · "
                    } else {
                        "\n"
                    };
                    self.child_feedback(lines.join(separator), false);
                }
            }
            ChildOp::Next | ChildOp::Prev => {
                match child_nav::step(&rows, self.state.read_only_path(), op == ChildOp::Next) {
                    Ok(child) => self.open_child(chat, child),
                    Err(error) => self.child_feedback(error, false),
                }
            }
            ChildOp::Open(query) => match child_nav::find(&rows, &query) {
                Ok(child) => self.open_child(chat, child),
                Err(error) => self.child_feedback(error, false),
            },
            ChildOp::Back => {
                let current = self
                    .state
                    .read_only_path()
                    .and_then(|path| rows.iter().find(|row| row.path == path));
                match current.and_then(|row| child_nav::parent_of(&rows, row)) {
                    Some(parent) => self.open_child(chat, parent),
                    None => {
                        if was_open {
                            self.state.close_read_only();
                            self.state.push_notice("back at the root chat".to_owned());
                        }
                    }
                }
            }
        }
        was_open || self.state.read_only_path().is_some()
    }

    /// Every lane the chat knows, the document's and the daemon's, before any dedupe.
    fn lane_infos(&self) -> impl Iterator<Item = &frank_panel_wire::LaneInfo> {
        self.document
            .as_ref()
            .and_then(|document| document.lanes.as_deref())
            .unwrap_or_default()
            .iter()
            .chain(self.daemon_lanes.iter())
    }

    /// The children the chat can open: the daemon's lanes and the document's, the document's agents,
    /// and the session files beside this session's file.
    fn roster_rows(&self, chat: &Chat) -> Vec<ChildRef> {
        let own = chat.session_file();
        let dir = own.as_deref().and_then(Path::parent);
        let lanes = self.lane_infos();
        let agents = self
            .document
            .as_ref()
            .and_then(|document| document.agents.as_deref())
            .unwrap_or_default();
        child_nav::roster(
            chat.session_id().as_deref(),
            own.as_deref(),
            lanes,
            agents,
            dir,
        )
    }

    /// Opens one child's transcript read-only, and the footer marks it. The chat's own session is
    /// the root, so a child of the chat hangs under `root`.
    fn open_child(&mut self, chat: &Chat, child: &ChildRef) {
        let session_id = chat.session_id();
        let parent = match child.parent.as_deref() {
            Some(parent) if Some(parent) != session_id.as_deref() => parent.to_owned(),
            _ => ROOT_ROLE.to_owned(),
        };
        let mark = ChildMark {
            label: child.label.clone(),
            lane: child.lane.clone(),
            seat: child.seat.clone(),
            parent,
        };
        if let Err(error) = self.state.open_read_only(child.path.clone(), mark) {
            self.child_feedback(format!("cannot open child transcript: {error}"), true);
        }
    }

    /// Says one child message. While a child is open it shows on the status row for
    /// `chat.childNoticeMs`, where the child's footer marker shows as well; otherwise it is a
    /// transcript notice, or a warning.
    pub(super) fn child_feedback(&mut self, text: String, warning: bool) {
        if self.state.read_only_mark().is_none() {
            if warning {
                self.state.push_warning(text);
            } else {
                self.state.push_notice(text);
            }
            return;
        }
        let shown = Duration::from_millis(self.prefs.child_notice_ms);
        self.child_flash = (!shown.is_zero()).then(|| (text, Instant::now() + shown));
    }

    /// Moves the Hooks cursor and scrolls the tab to keep the hook under it on screen.
    fn step_hook(&mut self, delta: isize) {
        if let Some(row) = self.document.as_ref().and_then(|document| {
            frank_panel::tabs::hooks::step_cursor(document, &self.state.sidebar.views.hooks, delta)
        }) {
            self.state.sidebar.jump_row(row, &self.limits.hud_tabs);
        }
    }

    /// The Models tab's keys, through the tab's own key machine. The chat keymap's row actions walk
    /// the role rows and the model pick, Send opens or saves the pick, and Interrupt cancels an open
    /// pick. While a pick is open on the redesign panel, a typed `c` cycles its column. Send writes `modelRoles.<role>` to
    /// the layer file that sets the role, or to the global
    /// settings file when none does. Any other key belongs to
    /// the input.
    fn models_key(&mut self, chat: &Chat, id: Option<&str>, typed: Option<char>) -> Option<Flow> {
        use ratatui::crossterm::event::KeyCode;

        if !matches!(
            self.state.sidebar.mode,
            PanelMode::Docked | PanelMode::Popup
        ) {
            return None;
        }
        if self.state.sidebar.selected_id() != PanelTab::Models.id() {
            return None;
        }
        // The classic catalog (`r`) draws no role rows: its row keys scroll it, never the hidden Roles view.
        if self.state.sidebar.design == PanelDesign::Classic
            && !frank_sidebar::models_roles_view::roles_mode().load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        let keys = &self.prefs.keys;
        let key_code = if keys.matches(Action::PanelNextRow, id) {
            KeyCode::Down
        } else if keys.matches(Action::PanelPrevRow, id) {
            KeyCode::Up
        } else if keys.matches(Action::Send, id) {
            KeyCode::Enter
        } else if keys.matches(Action::Interrupt, id) {
            KeyCode::Esc
        } else if typed == Some('c')
            && self.state.sidebar.design == PanelDesign::Redesign
            && frank_sidebar::models_roles_view::picking()
        {
            KeyCode::Char('c')
        } else {
            return None;
        };
        // With no pick open, Interrupt is the chat's to cancel a running reply, so it falls through.
        if key_code == KeyCode::Esc
            && !frank_sidebar::models_roles_view::editing()
            && !frank_sidebar::models_roles_view::picking()
        {
            return None;
        }
        if !frank_sidebar::models_roles_view::handle_key(key_code) {
            return None;
        }
        roles_overview::role_overview_cursor(&self.models.roles);
        self.apply_role_model_save(chat);
        Some(Flow::Continue)
    }

    /// Writes a queued role model or thinking level, then applies a queued Theme-tab key. The docked pick is the one Enter confirms.
    pub(super) fn apply_role_model_save(&mut self, chat: &Chat) {
        if let Some((role, value)) = frank_sidebar::models_roles_view::take_host_save() {
            self.save_role_row(chat, &RoleSave::Model { role, value });
        }
        if let Some((role, level)) = frank_sidebar::models_roles_view::take_host_thinking() { self.save_role_row(chat, &RoleSave::Thinking { role, value: (!level.is_empty()).then_some(level) }); }
        self.apply_theme_key(chat);
    }

    /// Space on the Settings tab flips the selected row (`tab_mode::toggle_setting`) and says in the chat
    /// what was saved, or why nothing was. Says whether the key was used: the row took it, or it only
    /// scrolled the classic column's cursor row back on screen.
    pub(super) fn settings_toggle(&mut self, chat: &Chat) -> bool {
        // The classic column paints old Frank's Settings tab and its own cursor, focused or not. The
        // redesign Config page and the HUD paint v2's rows, whose cursor is `views.settings`.
        let classic = self.state.sidebar.design == PanelDesign::Classic && paints_rows(self.state.sidebar.mode);
        let trust = chat.trust_override();
        let who = frank_settings::who_user("config-tab", chat.session_id().as_deref());
        let Some(document) = self.document.as_mut() else { return false; };
        let id = if classic {
            let std::ops::ControlFlow::Continue(id) = frank_sidebar::settings_selected_id() else {
                return true;
            };
            id
        } else {
            let rows = document.settings.as_deref().unwrap_or_default();
            frank_panel::tabs::settings::selected_row(&self.state.sidebar.views.settings, rows).map(|row| row.id.clone())
        };
        let Some(written) = id.and_then(|id| crate::tab_mode::toggle_setting(&mut document.settings, trust, &id, &who)) else { return false; };
        self.settings_written(written);
        true
    }

    /// Opens the selected key's value for editing on the redesign's Config page, when the Settings
    /// section's listing has a selected row. Says whether an edit opened.
    fn settings_begin_edit(&mut self) -> bool {
        let Some(rows) = self.document.as_ref().and_then(|document| document.settings.as_deref()) else { return false; };
        crate::tab_mode::begin_setting_edit(&mut self.state.sidebar.views.settings, rows)
    }

    /// Writes the value an inline Enter edit on the Config page handed over (`tab_mode::commit_setting`)
    /// and says in the chat what was saved.
    fn settings_commit(&mut self, chat: &Chat, commit: &frank_panel::tabs::settings::Commit) {
        let who = frank_settings::who_user("config-tab", chat.session_id().as_deref());
        let Some(document) = self.document.as_mut() else { return; };
        let view = &mut self.state.sidebar.views.settings;
        if let Some(written) = crate::tab_mode::commit_setting(view, &mut document.settings, chat.trust_override(), commit, &who) {
            self.settings_written(written);
        }
    }

    /// Resets the selected Config key (`tab_mode::reset_setting`) and says in the chat what applies now,
    /// or why nothing changed. Says whether a row was selected.
    fn settings_reset(&mut self, chat: &Chat) -> bool {
        let who = frank_settings::who_user("config-tab", chat.session_id().as_deref());
        let Some(document) = self.document.as_mut() else { return false; };
        let view = &self.state.sidebar.views.settings;
        let Some(written) = crate::tab_mode::reset_setting(view, &mut document.settings, chat.trust_override(), &who) else { return false; };
        self.settings_written(written);
        true
    }

    /// Shows the outcome of a Config write in the chat, and keeps the rows it read again for the next
    /// snapshot.
    fn settings_written(&mut self, written: Result<String>) {
        match written {
            Ok(line) => {
                self.settings_rows = self.document.as_ref().and_then(|document| document.settings.clone());
                self.state.push_notice(line);
            }
            Err(error) => self.state.push_error(format!("{error:#}")),
        }
    }

    /// Writes one row of a role table (`modelRoles` or `thinkingLevelsByRole`) through the Roles tab's saver, so an undo gives the file its earlier bytes.
    /// The layer file that sets the role gets the row, else the global file; `None` removes it.
    fn save_role_row(&mut self, chat: &Chat, save: &RoleSave) {
        let (table, role, value) = match save {
            RoleSave::Model { role, value } => ("modelRoles", role, value),
            RoleSave::Thinking { role, value } => ("thinkingLevelsByRole", role, value),
            RoleSave::Panel { .. } | RoleSave::Fallbacks { .. } => return,
        };
        let shown = value.as_deref().unwrap_or("unset");
        let text = match Setup::load(chat.trust_override()) {
            Ok(setup) => {
                let key = format!("{table}.{role}");
                // Read before the write: a removal takes the layer's row away. A path that does not resolve fails the save.
                let layer = setup.loaded.source(&key).filter(|p| !frank_settings::is_layer_of(p, &setup.global_file)).and_then(|p| frank_settings::try_resolved_layer_path(p).ok());
                match (frank_sidebar::models_roles_view::save_row(save), layer) {
                    (Ok(()), Some(file)) => format!("{key} = {shown} in {} (applies to new sessions)", file.display()),
                    (Ok(()), None) => format!("{key} = {shown} (applies to new sessions)"),
                    (Err(error), _) => error,
                }
            }
            Err(error) => format!("{error:#}"),
        };
        self.state.push_notice(text);
        self.models.at = None;
        self.publish_panel(chat, true);
    }

    /// The agent lanes the Lanes tab lists: the session's own lane first, then each `task` child in
    /// roster order. A roster child's id is the model's free-text name, so every child hangs one
    /// level under the session lane whatever its name holds.
    fn panel_lanes(&self, chat: &Chat) -> Vec<LaneInfo> {
        let (state, action) = match self.state.panel_session().phase {
            SessionPhase::Error => (LaneState::Failed, "error"),
            SessionPhase::Idle => (LaneState::Completed, "idle"),
            SessionPhase::Queued => (LaneState::Running, "queued"),
            SessionPhase::Reading => (LaneState::Running, "reading"),
            SessionPhase::Generating => (LaneState::Running, "generating"),
            SessionPhase::AwaitingApproval => (LaneState::Running, "awaiting_approval"),
            SessionPhase::WaitingOnAsk => (LaneState::Running, "waiting_on_ask"),
            SessionPhase::Running => (LaneState::Running, "running"),
            SessionPhase::Unloaded => (LaneState::Completed, "unloaded"),
            SessionPhase::CutOff => (LaneState::Completed, "cut_off"),
            SessionPhase::Unknown => (LaneState::Unknown, "unknown"),
        };
        let root = chat.session_id().unwrap_or_else(|| "main".to_owned());
        let mut lanes = vec![LaneInfo {
            id: root.clone(),
            label: None,
            display_name: Some(root.clone()),
            transcript: None,
            streaming: None,
            parent: None,
            revived_from: None,
            depth: 0,
            seat: "main".to_owned(), tier: LaneTier::Worker,
            model: Some(chat.model_id()),
            thinking: None,
            step: None,
            state,
            cost_micros: None,
            tokens: None,
            input_tokens: None,
            output_tokens: None,
            cached_tokens: None,
            started_ms: None,
            settled_ms: None,
            last_activity_ms: None,
            output_per_sec: None,
            action: action.to_owned(),
            last_tool: None,
            error: None,
            report: None,
            revivable: false,
            playbook: None,
            failed: false,
            delivered: false,
            live_reply_tail: None,
            reply_rows: None,
            host: frank_settings::devices::LOCAL_ID.to_owned(),
            request: None,
            activity: None,
            wait_reason: None,
            stalled: false,
            class: None,
            owner: None,
            next_action: None,
            project: None,
            session_cwd: None,
            session: Some(root.clone()),
            cpu: None,
            rss: None,
            branch: None,
            head: None,
        }];
        for child in self.state.panel_subagents() {
            let id = child.id.as_str();
            let parent = root.clone();
            let depth = 1;
            let (state, action) = match child.status {
                ChildStatus::Running => (LaneState::Running, "running"),
                ChildStatus::Completed => (LaneState::Completed, "completed"),
                ChildStatus::Failed => (LaneState::Failed, "failed"),
                ChildStatus::Cancelled => (LaneState::Cancelled, "cancelled"),
                ChildStatus::Budget => (LaneState::Budget, "budget"),
            };
            lanes.push(LaneInfo {
                id: id.to_owned(),
                label: None,
                display_name: Some(id.to_owned()),
                last_tool: None,
                transcript: child.transcript.clone(),
                streaming: None,
                live_reply_tail: None,
                reply_rows: None,
                cpu: None,
                rss: None,
                branch: None,
                head: None,
                failed: matches!(child.status, ChildStatus::Failed),
                delivered: false,
                revived_from: None,
                host: String::new(),
                request: None,
                activity: None,
                wait_reason: None,
                stalled: false,
                parent: Some(parent),
                depth,
                seat: child.agent.clone(), tier: LaneTier::Worker,
                model: (!child.model.is_empty()).then(|| child.model.clone()),
                thinking: None,
                step: None,
                state,
                cost_micros: child
                    .usage
                    .cost
                    .total()
                    .map(|cost| (cost.0.max(0) / 1000) as u64),
                tokens: child.usage.total_tokens.or_else(|| {
                    match (child.usage.input, child.usage.output) {
                        (None, None) => None,
                        (input, output) => {
                            Some(input.unwrap_or(0).saturating_add(output.unwrap_or(0)))
                        }
                    }
                }),
                input_tokens: child.usage.input,
                output_tokens: child.usage.output,
                cached_tokens: match (child.usage.cache_read, child.usage.cache_write) {
                    (None, None) => None,
                    (read, write) => Some(read.unwrap_or(0).saturating_add(write.unwrap_or(0))),
                },
                started_ms: None,
                settled_ms: None,
                last_activity_ms: None,
                output_per_sec: None,
                action: action.to_owned(),
                error: child.error.clone(),
                report: None,
                revivable: false,
                playbook: None,
                class: None,
                owner: None,
                next_action: None,
                project: None,
                session_cwd: None,
                session: Some(root.clone()),
            });
        }
        lanes
    }
    /// Sets the panel's mode.
    pub(super) fn set_panel_mode(&mut self, mode: PanelMode) {
        // The lane view is drawn only by the docked and popup column; any other mode would leave it
        // open with no column to show it, and its Esc swallowed.
        if !matches!(mode, PanelMode::Docked | PanelMode::Popup) {
            frank_sidebar::lane_detail::close();
            self.release_lane_view_keys();
        }
        self.state.sidebar.set_mode(mode);
        self.state.sidebar.dragging = false;
    }

    /// Turns mouse capture on or off. A terminal that refuses it keeps the keys
    /// working, so the error is not surfaced.
    pub(super) fn sync_mouse(&mut self, on: bool) {
        if self.mouse == on {
            return;
        }
        let mut out = TtyOut::default();
        let result = if on {
            execute!(out, EnableMouseCapture)
        } else {
            execute!(out, DisableMouseCapture)
        };
        if result.is_ok() {
            self.mouse = on;
        }
    }

    /// `/panel` with no word cycles the mode. `dock`, `pop`, `min` or `off` sets it. A v2 tab's id
    /// selects that tab. A column tab's name or its place in the painted column strip selects the
    /// column's tab. Either opens the panel as a popup when it is not showing rows. `design` flips
    /// `panel.design` between classic and redesign and writes the global setting.
    pub(in crate) fn panel_command(&mut self, chat: &Chat, rest: &str) {
        let mode = if rest.is_empty() {
            self.state.sidebar.next_mode()
        } else if let Some(mode) = PanelMode::from_arm(rest) {
            mode
        } else if rest == "design" {
            self.flip_panel_design(chat);
            return;
        } else if self.state.sidebar.select_id_named(rest) {
            self.show_sidebar_selection();
            if paints_rows(self.state.sidebar.mode) {
                return;
            }
            PanelMode::Popup
        } else if self.show_painted_tab(rest) {
            // The column already shows the tab it named, so the v2 selection is not pushed over it.
            if paints_rows(self.state.sidebar.mode) {
                return;
            }
            PanelMode::Popup
        } else {
            let text = fill(
                &self.state.texts().panel_usage_notice,
                &[("rest", &format!("{rest:?}"))],
            );
            self.state.push_error(text);
            return;
        };
        self.set_panel_mode(mode);
    }

    /// Writes the opposite of the `panel.design` the chat draws to the global settings file and
    /// reloads the settings, so the chat draws the other design in this frame. A failed load or
    /// write is an error notice, never a claimed switch.
    fn flip_panel_design(&mut self, chat: &Chat) {
        let trust = chat.trust_override();
        let current = self.state.sidebar.design;
        let next = match current {
            PanelDesign::Classic => PanelDesign::Redesign,
            PanelDesign::Redesign => PanelDesign::Classic,
        };
        let who = frank_settings::who_user("chat-settings", chat.session_id().as_deref());
        let written = Setup::load(trust).and_then(|setup| {
            let project_settable =
                frank_settings::lookup("panel.design").is_some_and(|meta| meta.project_settable);
            let shown = if project_settable { &setup.loaded } else { &setup.global_only };
            let path = shown
                .write_path("panel.design", &setup.global_file)
                .map_err(anyhow::Error::msg)?;
            frank_settings::write_value_as(path, "panel.design", next.name(), &who)
        });
        if let Err(error) = written {
            self.state.push_error(format!(
                "panel.design was not changed, nothing was saved: {error:#}"
            ));
            return;
        }
        if let Err(error) = self.apply_theme(trust) {
            self.state.push_error(format!(
                "panel.design is saved as {} in its settings file, but this chat could not reload the settings, so it still draws {}: {error:#}",
                next.name(),
                current.name(),
            ));
            return;
        }
        // The registry is rebuilt from the stored design and painted before the notice appears.
        self.publish_panel(chat, true);
        let effective = self.state.sidebar.design;
        let tab = match effective {
            PanelDesign::Classic => "draws the classic Agents tab",
            PanelDesign::Redesign => "adds Home and keeps the live Agents tree",
        };
        let notice = if effective == next {
            format!("panel.design is {}: the tab registry {tab}", effective.name())
        } else {
            format!(
                "panel.design is {} in the global settings file, but another settings file pins it, so this chat still draws {}: the tab registry {tab}",
                next.name(),
                effective.name(),
            )
        };
        self.state.push_notice(notice);
    }

    /// Rows the side panel scrolls per wheel turn, from the theme's `panelWheelRows`.
    fn wheel_rows(&self) -> isize {
        isize::try_from(self.look.panel.theme.panel_wheel_rows).unwrap_or(isize::MAX)
    }

    /// Whether a screen cell is over the side panel the last frame painted, not the transcript.
    fn over_panel(&self, column: u16, row: u16) -> bool {
        self.panel_rect.and_then(|drawn| drawn.1)
            .is_some_and(|rect| rect.contains(Position::new(column, row)))
    }

    /// A wheel turn from either loop: it scrolls as `mouse_event` does, and a turn up over the
    /// transcript that starts at its top asks for older messages as `Flow::LoadEarlier`. A turn over
    /// the side panel never asks for a page. Returns whether the view moved, which the caller draws
    /// at once, and the flow the caller acts on.
    pub(super) fn wheel_turn(&mut self, chat: &Chat, mouse: MouseEvent) -> (bool, Flow) {
        let up = mouse.kind == MouseEventKind::ScrollUp;
        let transcript = !self.over_panel(mouse.column, mouse.row);
        let was_top = self.state.scroll.at_top();
        let scrolled = self.mouse_event(chat, mouse);
        let flow = if scrolled && up && transcript && was_top {
            Flow::LoadEarlier
        } else {
            Flow::Continue
        };
        (scrolled, flow)
    }

    /// A mouse press, drag, release or wheel turn. A press on the divider starts a drag, a press on
    /// the strip picks a tab, and the wheel scrolls the panel tab under the pointer or else the
    /// transcript by `panelWheelRows` rows, on the event (a turn up unpins like pageUp). A press on
    /// transcript text starts a selection, a drag moves its head, and the release copies it.
    /// A press on a lane chat tile in the panel keeps its drag and release, which draw at once.
    /// Returns whether a wheel turn moved a view, which the caller draws at once.
    pub(super) fn mouse_event(&mut self, chat: &Chat, mouse: MouseEvent) -> bool {
        let mut mark = Instant::now();
        let Ok(size) = self.terminal.size() else {
            return false;
        };
        let area = Rect::new(0, 0, size.width, size.height);
        let footer = !self.look.footer.segments.is_empty();
        if let ratatui::crossterm::event::MouseEventKind::Down(_) = mouse.kind {
            self.state.jump_clear();
        }
        // A tab under the panel or the popup is covered, so the press is theirs.
        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
            let over_panel = self.over_panel(mouse.column, mouse.row);
            if !over_panel && let Some(index) = self.tab_under(mouse.column, mouse.row) {
                self.tab_select(chat, index);
                super::stall::step_mouse("tab_select", &mut mark);
                return false;
            }
        }
        if let MouseEventKind::ScrollUp | MouseEventKind::ScrollDown = mouse.kind {
            let up = mouse.kind == MouseEventKind::ScrollUp;
            let wheel = self.wheel_rows();
            let over_panel = self.over_panel(mouse.column, mouse.row);
            if over_panel {
                let tab = frank_sidebar::active_tab();
                let moved = if self.state.sidebar.mode == PanelMode::Docked
                    && self.state.sidebar.design == PanelDesign::Redesign
                    && (tab == PanelTab::Models.id() || tab == PanelTab::Sessions.id())
                {
                    // The docked redesign Roles and Sessions windows follow the cursor, so a turn moves
                    // the cursor: arrows, which a field editor never takes as text.
                    use ratatui::crossterm::event::KeyCode;
                    let code = if up { KeyCode::Up } else { KeyCode::Down };
                    for _ in 0..wheel.unsigned_abs() {
                        frank_sidebar::key(code);
                    }
                    roles_overview::role_overview_cursor(&self.models.roles);
                    true
                } else {
                    // The column paints from old Frank's per-tab scroll; the wheel moves that same
                    // state, which PageDown moves too.
                    frank_sidebar::wheel(up, mouse.column, mouse.row, wheel.unsigned_abs())
                };
                super::stall::step_mouse("panel_wheel", &mut mark);
                return moved;
            }
            let delta = if up { -wheel } else { wheel };
            if delta < 0 {
                self.state.scroll.line_up(delta.unsigned_abs());
            } else {
                self.state.scroll.line_down(delta.unsigned_abs());
            }
            super::stall::step_mouse("scroll", &mut mark);
            return true;
        }
        if let MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) = mouse.kind
            && frank_sidebar::drag(&mouse)
        {
            super::stall::step_mouse("panel_tile", &mut mark);
            return true;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if self.hud_card(mouse).is_some() => {
                if let Some(card) = self.hud_card(mouse) {
                    self.state.sidebar.hud_press(card, mouse.column);
                }
                super::stall::step_mouse("hud_press", &mut mark);
            }
            MouseEventKind::Drag(MouseButton::Left) if self.state.sidebar.hud_gesture.is_some() => {
                if let Some(card) = self.viewport.as_ref().and_then(|viewport| viewport.hud) {
                    self.state.sidebar.hud_drag(card, mouse.column, area.width);
                }
                super::stall::step_mouse("hud_drag", &mut mark);
            }
            MouseEventKind::Up(MouseButton::Left) if self.state.sidebar.hud_gesture.is_some() => {
                self.state
                    .sidebar
                    .hud_release(area, mouse.column, mouse.row);
                super::stall::step_mouse("hud_release", &mut mark);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let view = self.panel_view();
                super::stall::step_mouse("panel_view", &mut mark);
                let column = view
                    .as_ref()
                    .and_then(|view| panel_area(area, view, footer))
                    .filter(|rect| rect.contains(Position::new(mouse.column, mouse.row)));
                if let Some(rect) = column {
                    // The user's own click gives the column the keys.
                    frank_sidebar::click(rect, &mouse);
                    // A click on a built-in tab moves the painted tab at once; syncing the selection now makes
                    // `panel_deadline` see the change, so a quiet chat publishes that tab's rows on the next tick.
                    self.sync_sidebar_selection();
                    super::stall::step_mouse("panel_click", &mut mark);
                    return true;
                }
                frank_sidebar::blur();
                let pressed_panel = view
                    .as_ref()
                    .is_some_and(|view| self.panel_press(area, view, &mouse));
                super::stall::step_mouse("panel_press", &mut mark);
                if !pressed_panel {
                    let jumped = self.state.jump_press(area, view.as_ref(), footer, &self.look, workspace_value!(self).as_ref(), &mouse);
                    super::stall::step_mouse("jump_press", &mut mark);
                    if jumped { frank_sidebar::focus(); return true; }
                    let pressed = match self.viewport.as_ref() {
                        Some(viewport) => transcript_press(&mut self.state, viewport, &mouse),
                        None => {
                            self.state.sidebar.bar_grab = false;
                            false
                        }
                    };
                    super::stall::step_mouse("transcript_press", &mut mark);
                    if pressed { return true; }
                    self.select_press(area, view.as_ref(), &mouse);
                    super::stall::step_mouse("select_press", &mut mark);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.state.sidebar.dragging => {
                let view = self.panel_view();
                super::stall::step_mouse("panel_view", &mut mark);
                if let Some(view) = view {
                    // Old Frank clamped a dragged column after the wide width, so the drag won; the
                    // drag leaves wide rather than resizing a column the wide width overrides.
                    self.state.sidebar.wide = false;
                    let wanted = area.width.saturating_sub(3 + mouse.column);
                    self.state.sidebar.cols = clamp_cols(wanted, area.width, &view);
                    self.state.sidebar.dock_cols = Some(self.state.sidebar.cols);
                }
                super::stall::step_mouse("panel_drag", &mut mark);
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selecting => {
                if let Some(viewport) = self.viewport.as_ref() {
                    select_drag(&mut self.state, viewport, &mouse);
                }
                super::stall::step_mouse("select_drag", &mut mark);
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let scrolled = self
                    .viewport
                    .as_ref()
                    .is_some_and(|viewport| bar_scroll(&mut self.state, viewport, &mouse));
                super::stall::step_mouse("bar_scroll", &mut mark);
                return scrolled;
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if std::mem::take(&mut self.state.sidebar.dragging) {
                    self.save_panel_prefs(chat);
                }
                super::stall::step_mouse("panel_prefs", &mut mark);
                self.state.sidebar.bar_grab = false;
                // A child opened by the click draws at once, the way a wheel turn does: the
                // caller renders when this returns true, and a button release is never a scroll up,
                // so it never asks for an earlier page.
                let released = self.select_release();
                super::stall::step_mouse("select_release", &mut mark);
                if released {
                    let clicked = self.child_click(chat, &mouse);
                    super::stall::step_mouse("child_click", &mut mark);
                    if clicked {
                        return true;
                    }
                }
            }

            _ => {}
        }
        false
    }

    /// The HUD card under a press, in Strip mode only. `None` anywhere else.
    fn hud_card(&self, mouse: MouseEvent) -> Option<ratatui::layout::Rect> {
        if self.state.sidebar.mode != PanelMode::Strip {
            return None;
        }
        self.viewport
            .as_ref()
            .and_then(|viewport| viewport.hud)
            .filter(|card| card.contains(Position::new(mouse.column, mouse.row)))
    }

    /// A left press on the panel: the divider starts a drag, a strip tab is picked, and a body
    /// line is clicked. Returns whether the press landed on one of them.
    fn panel_press(&mut self, area: Rect, view: &PanelView, mouse: &MouseEvent) -> bool {
        let footer = !self.look.footer.segments.is_empty();
        if divider_col(area, view, footer) == Some(mouse.column) {
            self.state.sidebar.dragging = true;
        } else if strip_y(area, view, footer) == Some(mouse.row)
            && let Some(tab) = tab_at(area, view, mouse.column, &self.look.panel, footer)
        {
            self.state.sidebar.select_index(tab);
            frank_panel::tabs::models::roles_edit_table::editor().close();
        } else if let Some(body) = body_rect(area, view, footer)
            && body.contains(Position::new(mouse.column, mouse.row))
        {
            let index = usize::from(mouse.row - body.y) + view.scroll;
            self.agents_click(index);
        } else {
            return false;
        }
        true
    }

    /// A left press on transcript text starts a selection there. A press under the panel, on the
    /// rows the transcript did not paint or on a card over it starts nothing.
    fn select_press(&mut self, area: Rect, view: Option<&PanelView>, mouse: &MouseEvent) {
        let footer = !self.look.footer.segments.is_empty();
        let over_panel = view.is_some_and(|view| {
            panel_area(area, view, footer)
                .is_some_and(|rect| rect.contains(Position::new(mouse.column, mouse.row)))
        });
        let Some(viewport) = self.viewport.as_ref().filter(|_| !over_panel) else {
            return;
        };
        if select_press(&mut self.state, viewport, mouse) {
            self.selecting = true;
        }
    }

    /// The left button coming up ends the drag. A selection that covers something stays painted and
    /// is copied unless `chat.copyOnSelect` is off, when only `app.chat.copySelection` copies it; a
    /// click that covered nothing clears the selection. Returns true only for that click, so the
    /// caller can open the child row it landed on.
    fn select_release(&mut self) -> bool {
        if !std::mem::take(&mut self.selecting) {
            return false;
        }
        if !select_release(&mut self.state) {
            return true;
        }
        if self.prefs.copy_on_select {
            self.copy_selection();
        }
        false
    }

    /// A stationary click on a painted row that carries a child id opens that child's lane in the panel.
    /// Returns whether a child opened, so the caller draws it at once. A click on a row with no target changes nothing.
    ///
    /// The match is exact. A task card carries the child's lane id, which is the roster row's id, so
    /// that matches first. A settled result card carries only the child id, which is the row's label
    /// when the child has no separate name, so that matches second. Neither is a prefix match: `/child
    /// open` keeps its prefix match for a fragment typed by hand, and a prefix on a click opened the
    /// wrong session when one id started another (`explorer`, `explorer-2`).
    fn child_click(&mut self, chat: &Chat, mouse: &MouseEvent) -> bool {
        let Some(id) = self
            .viewport
            .as_ref()
            .and_then(|viewport| viewport.target_at(mouse.column, mouse.row))
        else {
            return false;
        };
        let rows = self.roster_rows(chat);
        // The sessions a result card's label may name a child of: this chat's, or, inside an open child's
        // transcript, that child's row (a lane child names its lane as parent) and its session (a task child
        // names its session). A lane id is unique, so a row that carries one matches by id alone.
        let scope: Vec<String> = match self.state.read_only_path() {
            Some(path) => rows
                .iter()
                .find(|row| row.path == path)
                .map(|row| row.id.clone())
                .into_iter()
                .chain(self.state.read_only_session().map(str::to_owned))
                .collect(),
            None => chat.session_id().into_iter().collect(),
        };
        let in_scope = |row: &ChildRef| {
            row.parent
                .as_ref()
                .is_some_and(|parent| scope.contains(parent))
        };
        let child = rows
            .iter()
            .find(|row| row.id == id.as_ref() && (row.lane.is_some() || in_scope(row)))
            .or_else(|| {
                rows.iter()
                    .find(|row| row.label == id.as_ref() && in_scope(row))
            });
        match child {
            Some(child) => {
                let lane = child.lane.clone().unwrap_or_else(|| child.id.clone());
                self.show_lane_in_panel(&lane);
                true
            }
            None => {
                self.child_feedback(format!("no child named {id}"), false);
                false
            }
        }
    }

    /// A left press, or an Open control, on `PanelView` row `index` of the Agents tab. A role heading toggles
    /// the role. An agent row selects its lane the way the terminal's `click_row` does (the sidebar's
    /// selection, which `selected_agent_lane` reads), and the cursor moves to the row. Says the lane the row
    /// names, or None for every other row and tab.
    pub(super) fn agents_click(&mut self, index: usize) -> Option<String> {
        if self.state.sidebar.selected_id() != PanelTab::Agents.id() || !self.state.sidebar.agents_native() {
            return None;
        }
        let document = self.document.as_ref()?;
        match agents_click_target(
            document,
            &self.state.sidebar.views.agents,
            self.limits.agent_rows,
            index,
        )? {
            AgentsClick::Role(role) => {
                self.state.sidebar.views.agents.toggle(role);
                self.state.sidebar.jump_row(index, &self.limits.hud_tabs);
                None
            }
            AgentsClick::Lane(lane) => {
                self.state.sidebar.jump_row(index, &self.limits.hud_tabs);
                frank_sidebar::select_agent_lane(lane);
                Some(lane.to_owned())
            }
        }
    }

    /// Starts a background read of the repo status when one is due. `git_finish` stores its result.
    pub(super) fn git_start(&mut self) {
        if let Some(git) = self.git.as_mut() && git.check(Instant::now()) {
            let cwd = git.cwd.clone();
            git.task = Some(tokio::task::spawn_blocking(move || read_status(&cwd)));
        }
    }

    /// Stores a finished read, and schedules the next check.
    pub(super) fn git_finish(&mut self, joined: Result<Option<GitStatus>, JoinError>) {
        if let Some(git) = self.git.as_mut() {
            git.task = None;
            git.next = Instant::now() + super::clock::ONE_SECOND;
            git.status = joined.ok().flatten();
        }
    }
}

/// How often the Models tab rereads its catalog and token totals while it stays open.
const MODELS_REFRESH: Duration = Duration::from_secs(5);

/// The file rows the Models tab draws. An edit writes `modelRoles` in the settings layer, not
/// these files, so the cache holds the rows only.
#[derive(Default)]
pub(super) struct FileCache {
    pub rows: Vec<FileRowView>,
}

/// The wire word for an input modality: `InputModality`'s serde name (`text`, `image`).
fn modality_name(modality: InputModality) -> String {
    match modality {
        InputModality::Text => "text".to_owned(),
        InputModality::Image => "image".to_owned(),
    }
}

/// The catalog rows the Models tab draws, each with the token total its id carries in `usage`. A
/// `None` usage means the totals could not be read at all, so every total is the empty cell a model
/// the index never counted shows: the tab never draws a total of zero for a name it could not look up.
fn catalog_rows(rows: &[ModelChoice], usage: Option<&BTreeMap<String, u64>>) -> Vec<CatalogModel> {
    rows.iter()
        .map(|row| CatalogModel {
            provider: row.provider.clone(),
            id: row.id.clone(),
            name: row.name.clone(),
            window_tokens: Some(row.window_tokens).filter(|tokens| *tokens > 0),
            usage_tokens: usage.and_then(|usage| usage.get(&row.id).copied()),
            reasoning: Some(row.reasoning),
            input: row.input.iter().map(|modality| modality_name(*modality)).collect(),
            max_tokens: row.max_tokens,
            accounts: row.accounts.clone(),
            input_price_nano_usd: row.cost.input.map(|price| price.0),
            output_price_nano_usd: row.cost.output.map(|price| price.0),
        })
        .collect()
}

/// The tokens the metrics index counted for each model: an empty map when `metrics.enabled` is off,
/// so no total is known and every cell draws empty. The index is opened read-only and never written
/// or caught up from here (the writer owns catch-up), so a writer holding the lock cannot fail the
/// display read; an index file that does not exist yet also yields an empty map. An index Frank
/// cannot read returns its error, which the tab reports as its own message rather than folding into
/// the map of a run that counted nothing.
fn model_usage(setup: &Setup) -> Result<BTreeMap<String, u64>> {
    if !setup.loaded.settings.get::<MetricsSettings>().enabled {
        return Ok(BTreeMap::new());
    }
    let Some(store) = setup.index_location().open_read_only()? else {
        return Ok(BTreeMap::new());
    };
    metrics::tokens_by_model(&store.conn)
}

/// The redesign's Workspace section data for the Jump hit-test and the session column (a macro: `ChatState::workspace_data` returns a type whose module is private to `frank-chat-state`).
macro_rules! workspace_value {
    ($ui:expr) => { $ui.git.as_ref().filter(|_| $ui.look.redesign).map(|git| { let status = git.status.as_ref(); ChatState::workspace_data(git.cwd.display().to_string(), status.map_or_else(String::new, |status| status.branch.clone()), status.map_or(0, |status| (status.staged + status.unstaged + status.untracked) as usize)) }) };
}
pub(super) use workspace_value;
