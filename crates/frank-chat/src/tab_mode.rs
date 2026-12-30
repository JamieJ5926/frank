//! `frank --tab <Name>`: one built-in sidebar tab, full-screen in this process, fed live by the
//! daemon's feed. The tab's render and keys are old Frank's column (`sidebar`). The Roles rows are
//! read from disk, as the chat reads them. Under redesign the Config page edits, flips
//! and resets settings as the docked one does, and the Theme header names no key, since neither host
//! handles one there.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result};
use frank_chat_state::state::{session_listings, session_listings_landed};
use frank_commands::profile_edit;
use frank_config::meta::SettingTy;
use frank_panel::tabs::{
    ColumnFace, LaneView, Registry, TabSource, TabViews, Tone, settings, theme, tone_colour,
};
use frank_runtime::panel::{self, PanelInputs, PanelSession};
use frank_runtime::runtime::setup::{Setup, listing, load_rules};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use frank_settings::Origin;
use frank_settings::daemon::DaemonSettings;
use frank_settings::gate::GateSettings;
use frank_settings::panel::{PanelAgentsScope, PanelDensity, PanelDesign, PanelSettings, PanelTab};
use frank_sidebar::{
    DaemonAvailability, RowSource, SessionActivity, SessionRow, SessionSnapshot, session_source,
};
use frank_rpc::client::UnixClient;
use frank_rpc::commands::inbox::InboxCall;
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::protocol::ServerMsg;
use frank_settings::chat::ChatSettings;
use frank_theme::chat_theme;
use frank_tui::osc::{self, TerminalBackground};
use frank_tui::utils::{visible_width, wrap_text_with_ansi};
use frank_panel_wire::{
    ExtensionsView, ModelsInfo, PanelState, RequestFailure, RoleRowView, SessionPhase,
    SessionRowView, SettingSource, SettingView,
};

use crate::app::feed::RETRY;
use crate::app::sidebar_feed::{
    agents, extensions, hooks, inbox, models, sessions, strip, units, usage,
};
use crate::keymap::{Action, ChatKeys};
use crate::keys::key_id;
use crate::look_map;
use crate::look_watch::LookFiles;
use crate::prefs::ChatPrefs;

pub(crate) mod lane_view;
use lane_view::LaneSessions;

const AGENTS_CHAT_SPLIT: &str = "panel.agentsChatSplit";

/// Runs tab `name` full-screen until `q` or Ctrl-C.
pub fn run(name: &str, trust_override: Option<bool>) -> Result<()> {
    // The strip order comes from start_feed, so the name is looked up in that order.
    let (setup, wheel_rows, host, mut watch) = start_feed(trust_override)?;
    let host = RefCell::new(host);
    let Some(active) = frank_sidebar::tab_index(name) else {
        let valid = (0..frank_sidebar::tab_count())
            .map(frank_sidebar::label_at)
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!("no tab named `{name}`; the tabs are {valid}");
    };
    let socket = daemon_socket(&setup)?;
    let load = body_loader(socket.clone());
    let answer = reply_sender(socket);
    let mut rows = |body: Rect| {
        let mut host = host.borrow_mut();
        watch.poll(host.as_mut());
        host.as_mut().map_or_else(Vec::new, |host| host.lines(body))
    };
    let mut host_key = |code| host.borrow_mut().as_mut().is_some_and(|host| host.key(code));
    let host_paste = |text: &str| paste_column(&mut host.borrow_mut(), text);
    frank_sidebar::run(active, wheel_rows, &answer, &load, &mut rows, &mut host_key, &host_paste)
}

/// Runs the whole side panel full-screen in this process, fed by the daemon, with no chat. `q` exits.
pub fn run_panel(trust_override: Option<bool>) -> Result<()> {
    let (setup, wheel_rows, host, mut watch) = start_feed(trust_override)?;
    let host = RefCell::new(host);
    frank_sidebar::lane_detail::set_agent_detail(Box::new(LaneSessions::new(&setup, true)?));
    // frank panel binds no x and runs the lane view, so it names only the keys it binds.
    frank_sidebar::set_key_hint(Some(setup.app.text_table.tui.agents.key_hint_panel.clone()));
    let keys = watch.prefs.keys.clone();
    set_agents_chat_split_hints(&keys);
    // frank panel sends the Roles view no Enter, +, -, a, x or u, so nothing can be edited there.
    frank_sidebar::models_roles_view::set_standalone_hint("↑↓ seat · ←→ field");
    let socket = daemon_socket(&setup)?;
    let load = body_loader(socket.clone());
    let answer = reply_sender(socket);
    let editor = &setup.loaded.settings.get::<ChatSettings>().external_editor;
    // The main composer's editor run; with no input pump here the child inherits stdin.
    let edit = |draft: &str| crate::input::edit_draft(draft, editor, frank_tui::terminal::child_stdin());
    let mut rows = |body: Rect| {
        let mut host = host.borrow_mut();
        watch.poll(host.as_mut());
        host.as_mut().map_or_else(Vec::new, |host| host.lines(body))
    };
    let mut host_key = |code| host.borrow_mut().as_mut().is_some_and(|host| host.key(code));
    let host_paste = |text: &str| paste_column(&mut host.borrow_mut(), text);
    let mut split_key = |key: &KeyEvent| {
        let id = key_id(key);
        let id = id.as_deref();
        if agents_chat_split_key(&keys, id) {
            if key.kind == KeyEventKind::Press {
                let who = frank_settings::who_here("panel-settings");
                let error = toggle_agents_chat_split(trust_override, &who)
                    .err()
                    .map(|error| format!("{error:#}"));
                frank_sidebar::set_agents_chat_split_notice(error);
            }
            true
        } else {
            handle_agents_chat_pane_focus_key(&keys, key, id)
        }
    };
    frank_sidebar::run_column(
        wheel_rows,
        &answer,
        &load,
        &edit,
        &mut rows,
        &mut host_key,
        &host_paste,
        &mut split_key,
    )
}

/// A paste into the standalone column's open Config filter or edit. The classic design has no `RowsHost`.
fn paste_column(host: &mut Option<RowsHost>, text: &str) {
    match host {
        Some(host) => {
            paste_config(&mut host.views.settings, text);
        }
        None => {
            paste_classic_config(text);
        }
    }
}

/// Types a paste into the redesign Config page's open filter or edit as one line, so a newline in it
/// saves nothing. A list of values takes no text. False when neither is open, which leaves the paste
/// to the caller.
pub(crate) fn paste_config(view: &mut settings::View, text: &str) -> bool {
    // Escape is taken only while a filter or an edit is open; the probe leaves the view alone.
    if !settings::key(&mut view.clone(), "escape") {
        return false;
    }
    if !settings::choosing(view) {
        let mut typed = [0; 4];
        for c in frank_tui::clean_line(text).chars() {
            settings::key(view, c.encode_utf8(&mut typed));
        }
        frank_sidebar::follow_config_cursor(0);
    }
    true
}

/// `paste_config` for the classic Config tab's filter line and edit, which the column itself holds.
pub(crate) fn paste_classic_config(text: &str) -> bool {
    if frank_sidebar::active_builtin() != Some("settings") || !frank_sidebar::settings_typing() {
        return false;
    }
    for c in frank_tui::clean_line(text).chars() {
        frank_sidebar::text_field_key(KeyCode::Char(c));
    }
    true
}

/// The lines of the column's Rows-face tabs (redesign Config and Theme), built by the same registry row
/// functions the docked chat calls. Config takes the keys it takes there (`RowsHost::key`); Theme takes
/// none, so its rows name none.
struct RowsHost {
    registry: Registry,
    look: frank_tui_chat::chat::Look,
    texts: frank_theme::chat_theme::Look,
    theme_path: Option<PathBuf>,
    theme_name: Option<String>,
    panel: PanelSettings,
    views: TabViews,
    /// The launch's project trust override, which each settings read and write resolves under.
    trust_override: Option<bool>,
    /// What the last Config write or reset came to, drawn under the cursor until the next key.
    notice: Option<Result<String>>,
    /// The sections the rows read. The settings, rules and skills are read at startup, and the
    /// settings again after a write here or a changed settings file; the feed
    /// thread keeps the hooks and plan limits, and any extensions section the feed carries, and the
    /// provider read fills the providers.
    document: Arc<Mutex<PanelState>>,
    /// What the provider read takes, held until Config is first shown, so no credential command runs
    /// for a tab nobody looks at.
    provider_read: Option<(PathBuf, frank_settings::Settings)>,
}

impl RowsHost {
    /// Reads everything the draw path needs, so `lines` reads no file.
    fn new(
        setup: &Setup,
        prefs: &ChatPrefs,
        (look, texts): (frank_tui_chat::chat::Look, chat_theme::Look),
        registry: Registry,
        extensions: Option<&ExtensionsView>,
        trust_override: Option<bool>,
    ) -> Result<Self> {
        let (theme_path, theme_name) = theme_source(prefs, &setup.agent_dir);
        let settings = rows_of(setup)?;
        let mut warnings = Vec::new();
        let rules = panel::rule_views(&load_rules(
            &setup.agent_dir,
            setup.project_config().as_deref(),
            &mut warnings,
        ));
        // No chat session runs here, so every session figure is empty; no Rows tab draws one.
        let document = panel::snapshot(&PanelInputs {
            protocol: format!("frank-rpc/{}", frank_rpc::protocol::PROTOCOL_VERSION),
            session_id: None,
            session_name: None,
            session: PanelSession {
                phase: SessionPhase::Idle,
                turn: 0,
                queued: 0,
                started_at_ms: None,
                live: None,
                retry: None,
                compaction: None,
            },
            last_event_ms: None,
            model_id: String::new(),
            provider: None,
            thinking_level: None,
            window_tokens: None,
            chars_per_token: 1,
            last_reply: None,
            todos: &[],
            asks: &[],
            jobs: &[],
            sessions: &[],
            steering: &[],
            follow_up: &[],
            sessions_shown: 0,
            subagents: &[],
            settings: Some(settings),
            extensions,
            rules: Some(&rules),
            usage: None,
            detail: None,
            usage_rows: 0,
            providers: None,
            catalog: &[],
            roles: &[],
            files: &[],
            default_model: None,
            models_show_usage: false,
            lanes: &[],
            live_sessions: &[],
            devices: &[],
            agents: &[],
        });
        Ok(Self {
            registry,
            look,
            texts,
            theme_path,
            theme_name,
            panel: setup.loaded.settings.get::<PanelSettings>().clone(),
            views: TabViews::default(),
            trust_override,
            notice: None,
            document: Arc::new(Mutex::new(document)),
            provider_read: Some((setup.agent_dir.clone(), setup.loaded.settings.clone())),
        })
    }

    /// Takes the Config rows of settings that changed while the column runs. An open edit keeps its
    /// typed text.
    fn set_rows(&mut self, rows: Vec<SettingView>) {
        let mut document = self.document.lock().unwrap_or_else(PoisonError::into_inner);
        settings::replace_rows(&self.views.settings, &mut document.settings, rows);
    }

    /// Takes the look of a theme that changed while the column runs.
    fn set_look(
        &mut self,
        prefs: &ChatPrefs,
        agent_dir: &Path,
        look: frank_tui_chat::chat::Look,
        texts: chat_theme::Look,
    ) {
        (self.theme_path, self.theme_name) = theme_source(prefs, agent_dir);
        self.look = look;
        self.texts = texts;
    }

    /// The Config page's keys: `/` filters, Enter edits the key under the cursor, Space flips an on/off
    /// one, `d` resets it, and the keys `config_cursor_key` takes move the cursor. An open filter or
    /// edit takes every key, so none quits, changes tab or scrolls. False leaves the key to the column.
    /// A key with no use here, such as `KeyCode::Null`, changes nothing and so asks whether a filter or
    /// an edit is open.
    fn key(&mut self, code: KeyCode) -> bool {
        let view = &mut self.views.settings;
        // Escape is taken only while a filter or an edit is open; the probe leaves the view alone.
        let typing = settings::key(&mut view.clone(), "escape");
        let mut typed = [0; 4];
        let name: &str = match code {
            KeyCode::Up => "up",
            KeyCode::Down => "down",
            KeyCode::PageUp => "pageUp",
            KeyCode::PageDown => "pageDown",
            KeyCode::Home => "home",
            KeyCode::End => "end",
            KeyCode::Enter => "enter",
            KeyCode::Esc => "escape",
            KeyCode::Backspace => "backspace",
            KeyCode::Char(c) => c.encode_utf8(&mut typed),
            _ => return typing,
        };
        self.notice = None;
        let mut document = self.document.lock().unwrap_or_else(PoisonError::into_inner);
        let rows = &mut document.settings;
        let taken = if typing {
            settings::key(view, name);
            if let Some(commit) = settings::take_commit(view) {
                let who = frank_settings::who_here("config-tab");
                self.notice = commit_setting(view, rows, self.trust_override, &commit, &who);
            }
            true
        } else {
            match name {
                "/" => settings::key(view, name),
                "enter" => begin_setting_edit(view, rows.as_deref().unwrap_or_default()),
                " " => {
                    let id = settings::selected_row(view, rows.as_deref().unwrap_or_default())
                        .map(|row| row.id.clone());
                    let who = frank_settings::who_here("config-tab");
                    self.notice = id.and_then(|id| toggle_setting(rows, self.trust_override, &id, &who));
                    self.notice.is_some()
                }
                "d" => {
                    let who = frank_settings::who_here("config-tab");
                    self.notice = reset_setting(view, rows, self.trust_override, &who);
                    self.notice.is_some()
                }
                _ => return config_cursor_key(view, rows.as_deref().unwrap_or_default(), name),
            }
        };
        if taken {
            frank_sidebar::follow_config_cursor(0);
        }
        taken
    }

    /// The shown tab's lines in the body area `body`; none for a tab the column draws itself.
    fn lines(&mut self, body: Rect) -> Vec<Line<'static>> {
        let id = frank_sidebar::active_tab();
        let shown = self
            .registry
            .column()
            .iter()
            .any(|tab| tab.face == ColumnFace::Rows && tab.id == id.as_str());
        let Some(index) = self.registry.position(&id).filter(|_| shown) else {
            return Vec::new();
        };
        if id == PanelTab::Settings.id()
            && let Some((agent_dir, settings)) = self.provider_read.take()
        {
            // Each credential command runs here, off the draw path. A failed read leaves `-`.
            let document = Arc::clone(&self.document);
            std::thread::spawn(move || {
                if let Ok(rows) = frank_archive::providers::rows(&agent_dir, &settings, None) {
                    document.lock().unwrap_or_else(PoisonError::into_inner).providers = Some(rows);
                }
            });
        }
        let document = self.document.lock().unwrap_or_else(PoisonError::into_inner);
        let source = TabSource {
            document: &document,
            texts: &self.texts,
            look: &self.look.panel,
            footer: &self.look.footer,
            tokens: look_map::panel_token_format(&self.look.footer),
            tab: &id,
            top: 0,
            preview_bytes: self.panel.detail_preview_bytes,
            preview_rows: self.panel.todo_preview_rows,
            rules: &[],
            lanes: LaneView {
                tree: false,
                rows: self.panel.lane_rows,
                collapse: self.panel.tree_collapse_threshold,
            },
            agent_rows: self.panel.agent_rows,
            views: &self.views,
            width: body.width,
            height: body.height,
            chat: &self.look,
            theme_path: self.theme_path.as_deref(),
            theme_name: self.theme_name.as_deref(),
            config_rules: document.rules.as_deref().unwrap_or_default(),
        };
        frank_sidebar::set_config_cursor(&self.look.panel.theme.panel_hooks_cursor);
        let mut rows = if id == theme::TAB.id {
            theme::rows_without_key_hints(&source)
        } else {
            self.registry.rows(index, &source).unwrap_or_default()
        };
        if id == PanelTab::Settings.id()
            && let Some(notice) = &self.notice
        {
            insert_notice(&mut rows, notice, &self.look.panel, usize::from(body.width));
        }
        rows
    }
}

/// The theme file and theme name the Theme rows show; none under `--no-themes`.
fn theme_source(prefs: &ChatPrefs, agent_dir: &Path) -> (Option<PathBuf>, Option<String>) {
    (
        chat_theme::theme_path(&prefs.theme, prefs.no_themes, agent_dir),
        (!prefs.no_themes).then(|| prefs.theme.clone()),
    )
}

/// Publishes the palette `look` gives, which the column's next frame is recoloured with.
fn publish_palette(look: &frank_tui_chat::chat::Look) {
    frank_sidebar::theme::set_current(crate::app::sidebar_feed::theme::palette(look));
}

/// Keeps a running standalone column in the theme the settings name, and its Config rows on what
/// the settings and profile files hold. It watches the files the chat watches, and the role files
/// its Roles rows are read from, and is polled from the column's own frame, so it adds no loop of
/// its own.
struct ThemeWatch {
    files: LookFiles,
    roles: models::RoleFiles,
    prefs: ChatPrefs,
    trust_override: Option<bool>,
    due: Instant,
}

impl ThemeWatch {
    /// At most once per `chat.lookPollMs`, reloads the look, the Config rows and the Roles rows when
    /// a settings, theme or role file moved. As in the chat, a file that no longer loads keeps what is on screen and the
    /// next edit tries again; the column has no place to show the error.
    fn poll(&mut self, mut host: Option<&mut RowsHost>) {
        if Instant::now() < self.due {
            return;
        }
        self.due = Instant::now() + self.prefs.look_poll;
        // Both are asked, so one change is not reported again by the next poll.
        let (files_moved, roles_moved) = (self.files.changed(), self.roles.changed());
        if !files_moved && !roles_moved {
            return;
        }
        let Ok(setup) = Setup::load(self.trust_override) else {
            return;
        };
        // `rolesDir` may have changed which folders hold the roles.
        self.roles.roots = setup.role_roots();
        if let Some(host) = host.as_deref_mut()
            && let Ok(rows) = rows_of(&setup)
        {
            host.set_rows(rows);
        }
        publish_role_settings(&setup, self.trust_override);
        let split = setup.loaded.settings.get::<PanelSettings>().agents_chat_split;
        frank_sidebar::set_agents_chat_split_enabled(split);
        frank_sidebar::settings_set_shown_value(AGENTS_CHAT_SPLIT, if split { "true" } else { "false" });
        let prefs = self.prefs.with_settings(&setup.app, &setup.loaded.settings);
        let Ok((look, texts)) =
            look_map::look_resolved(&prefs, &setup.app.text_table, &setup.agent_dir)
        else {
            return;
        };
        self.prefs = prefs;
        publish_palette(&look);
        crate::progress_look::set_progress_look(&texts);
        lane_view::set_look(look.clone(), texts.clone());
        if let Some(host) = host {
            host.set_look(&self.prefs, &setup.agent_dir, look, texts);
        }
    }
}

/// Moves the redesign Config page's cursor on `up`, `down`, `j`, `k`, `pageUp`, `pageDown`, `home`
/// or `end` and follows it; false while the filter or an edit has the keys, and for any other key.
/// Past the last of `rows`, a down, up or page key scrolls the column instead, so the sections
/// below the settings are reachable by keys alone.
pub(crate) fn config_cursor_key(
    view: &mut settings::View,
    rows: &[SettingView],
    name: &str,
) -> bool {
    let page = || isize::try_from(frank_sidebar::page_rows()).unwrap_or(isize::MAX);
    let step = match name {
        "j" | "down" => 1,
        "k" | "up" => -1,
        "pageDown" => page(),
        "pageUp" => -page(),
        _ => 0,
    };
    // The probe's `down` is refused while the filter or an edit is open, so neither ever scrolls.
    let at_last = step != 0 && {
        let mut probe = view.clone();
        settings::key(&mut probe, "down")
            && settings::selected_row(&probe, rows).map(std::ptr::from_ref)
                == settings::selected_row(view, rows).map(std::ptr::from_ref)
    };
    if at_last && frank_sidebar::follow_config_cursor(step) {
        return true;
    }
    let taken = match name {
        // `settings::key` refuses these two names while the filter or an edit is open, so a typed
        // `j` or `k` is never turned into a move there.
        "j" | "down" => settings::key(view, "down"),
        "k" | "up" => settings::key(view, "up"),
        _ => settings::page_key(view, name, frank_sidebar::page_rows()),
    };
    if taken {
        frank_sidebar::follow_config_cursor(0);
    }
    taken
}

/// Opens the key the Config cursor marks for editing in place; an `enum` key opens the list of its
/// members. Says whether an edit opened. The docked chat and the standalone hosts all edit, write,
/// flip and reset through this, `commit_setting`, `toggle_setting` and `reset_setting`.
pub(crate) fn begin_setting_edit(view: &mut settings::View, rows: &[SettingView]) -> bool {
    settings::begin_edit(view, rows, |id| match frank_settings::lookup(id)?.ty {
        SettingTy::Enum(members) => Some(members),
        _ => None,
    })
}

/// Writes the value an inline Enter edit handed over, through `frank_settings::write_value`, to the
/// file `Loaded::write_path` names: a key a profile or `--config` sets is refused. A written value
/// closes the edit, reads `rows` again and returns the line to show; a refused one stays in the edit
/// with its error under the row, and returns `None`.
pub(crate) fn commit_setting(
    view: &mut settings::View,
    rows: &mut Option<Vec<SettingView>>,
    trust: Option<bool>,
    commit: &settings::Commit,
    who: &str,
) -> Option<Result<String>> {
    let id = commit.id.as_str();
    let written = Setup::load(trust).and_then(|setup| {
        let project_settable = frank_settings::lookup(id).is_some_and(|meta| meta.project_settable);
        let shown = if project_settable { &setup.loaded } else { &setup.global_only };
        let path = shown.write_path(id, &setup.global_file).map_err(anyhow::Error::msg)?;
        frank_settings::write_value_as(path, id, &commit.value, who)
    });
    if let Err(error) = written {
        settings::finish_edit(view, Err(format!("{error:#}")));
        return None;
    }
    settings::finish_edit(view, Ok(()));
    Some(read_saved(rows, trust, id))
}

/// Reads `rows` again after key `id` was written and returns the line that confirms it. The line holds
/// the row's value, as `frank config show` prints it, not the typed text: a credential reads `set`, and
/// `chan.accounts` leaves out the command that prints a token.
fn read_saved(
    rows: &mut Option<Vec<SettingView>>,
    trust: Option<bool>,
    id: &str,
) -> Result<String> {
    let fresh = setting_rows(trust)
        .with_context(|| format!("{id} is saved, but the settings do not load"))?;
    let line = fresh.iter().find(|row| row.id == id).map_or_else(
        || format!("{id} (saved)"),
        |row| {
            frank_sidebar::settings_set_shown_value(id, &row.value);
            apply_agents_chat_split(row);
            format!("{id} = {} (saved)", row.value)
        },
    );
    *rows = Some(fresh);
    Ok(line)
}

/// Flips key `id` when its registry type is `bool`, or steps `fx.startup.preset` between `none` and its
/// default, then reads `rows` again. The write goes where the row's `write_to` says: a `settings.d`
/// fragment, the active profile, the project file or the global file. Returns the line to show, or
/// why nothing was written; `None` for a key Space does not flip.
pub(crate) fn toggle_setting(
    rows: &mut Option<Vec<SettingView>>,
    trust: Option<bool>,
    id: &str,
    who: &str,
) -> Option<Result<String>> {
    let row = rows.as_deref()?.iter().find(|row| row.id == id)?;
    let meta = frank_settings::lookup(id)?;
    let next = match row.value.as_str() {
        value if matches!(meta.ty, SettingTy::Bool) => {
            if value == "true" { "false" } else { "true" }
        }
        "none" if id == "fx.startup.preset" => meta.default,
        _ if id == "fx.startup.preset" => "none",
        _ => return None,
    };
    // A `--config` key, or a profile key with no profile file to write, stays set by its layer after a
    // global write, so the toggle is refused with the reason instead of reporting a saved value.
    let profile_file_write = row.write_to.starts_with("profile:");
    if row.source == SettingSource::Overlay
        || (matches!(row.source, SettingSource::Profile(_)) && !profile_file_write)
    {
        return Some(Err(anyhow::anyhow!(
            "{id} is set by {}, so a saved value would not change it",
            row.source.label()
        )));
    }
    let written = write_toggle(&row.write_to, trust, id, next, who);
    Some(written.and_then(|()| read_saved(rows, trust, id)))
}

/// Names the first usable binding in the Agents and Home body footer, omitting unbound actions.
pub(crate) fn set_agents_chat_split_hints(keys: &ChatKeys) {
    let hint = |action, verb| {
        keys.keys(action)
            .iter()
            .find(|key| key.as_str() != "escape")
            .map(|key| format!("{} {verb}", frank_tui::key_text(key)))
    };
    frank_sidebar::set_agents_chat_split_hint(hint(Action::AgentsChatSplitToggle, "split chat"));
    frank_sidebar::set_agents_chat_split_focus_hint(hint(Action::PanelFocus, "switch pane"));
}

pub(crate) fn agents_chat_split_key(keys: &ChatKeys, id: Option<&str>) -> bool {
    // Escape keeps the lane composer's existing close/blur route.
    id != Some("escape") && keys.matches(Action::AgentsChatSplitToggle, id)
}

/// Takes the pane shortcut without switching focus on key repeat.
pub(crate) fn handle_agents_chat_pane_focus_key(
    keys: &ChatKeys,
    key: &KeyEvent,
    id: Option<&str>,
) -> bool {
    if id == Some("escape") || !keys.matches(Action::PanelFocus, id) {
        return false;
    }
    match key.kind {
        KeyEventKind::Press => frank_sidebar::focus_agents_chat_pane(),
        KeyEventKind::Repeat => frank_sidebar::lane_detail::agents_chat_is_split(),
        KeyEventKind::Release => false,
    }
}

/// The shortcut uses the same effective value and write target as Space in Settings, but does
/// not depend on the Settings tab or a cached row being present.
pub(crate) fn toggle_agents_chat_split(trust: Option<bool>, who: &str) -> Result<String> {
    let mut rows = Some(setting_rows(trust)?);
    if rows.as_deref().unwrap_or_default().iter().any(|row| {
        row.id == AGENTS_CHAT_SPLIT && row.source == SettingSource::Overlay
    }) {
        anyhow::bail!("{AGENTS_CHAT_SPLIT} is set by this run's --config file");
    }
    toggle_setting(&mut rows, trust, AGENTS_CHAT_SPLIT, who)
        .context("Agents chat split setting is unavailable")?
}

/// A Settings readback, including one from the shortcut, applies the newly resolved preference.
fn apply_agents_chat_split(row: &SettingView) {
    if row.id == AGENTS_CHAT_SPLIT && let Ok(enabled) = row.value.parse::<bool>() {
        frank_sidebar::set_agents_chat_split_enabled(enabled);
    }
}

/// The write behind [`toggle_setting`].
fn write_toggle(
    write_to: &str,
    trust: Option<bool>,
    id: &str,
    next: &str,
    who: &str,
) -> Result<()> {
    let setup = Setup::load(trust)?;
    if let Some(name) = write_to.strip_prefix("fragment:") {
        let file = frank_settings::settings_d::settings_d_dir(&setup.global_file).join(name);
        return frank_settings::write_value_as(&file, id, next, who);
    }
    if let Some(profile) = write_to.strip_prefix("profile:") {
        let key = profile_edit::Key::Setting(id.to_owned());
        profile_edit::set(&setup.agent_dir, setup.seed(), profile, &key, next)?;
        return Ok(());
    }
    if write_to == "project" {
        let project = setup.cwd.join(&setup.app.project_config_dir);
        return frank_settings::write_value_as(&project.join(frank_settings::FILE), id, next, who);
    }
    frank_settings::write_value_as(&setup.global_file, id, next, who)
}

/// Removes the key the Config cursor marks from the layer that sets it and reads `rows` again.
/// Returns the line that says what applies now, or why the key was left alone; `None` with no key
/// under the cursor.
pub(crate) fn reset_setting(
    view: &settings::View,
    rows: &mut Option<Vec<SettingView>>,
    trust: Option<bool>,
    who: &str,
) -> Option<Result<String>> {
    let id = settings::selected_row(view, rows.as_deref()?)?.id.clone();
    Some(remove_setting(rows, trust, &id, who))
}

/// The write behind [`reset_setting`]. A key no layer sets, a table key and a `--config` key are left
/// alone.
fn remove_setting(
    rows: &mut Option<Vec<SettingView>>,
    trust: Option<bool>,
    id: &str,
    who: &str,
) -> Result<String> {
    let Some(meta) = frank_settings::lookup(id) else {
        anyhow::bail!("{id} is not a settings key");
    };
    let setup = Setup::load(trust)?;
    let shown = if meta.project_settable { &setup.loaded } else { &setup.global_only };
    let Some(origin) = shown.origin(id) else {
        return Ok(format!("{id}: no layer sets it, so its default already applies"));
    };
    if matches!(meta.ty, SettingTy::Table(_)) {
        return Ok(format!("{id} holds a table: remove its rows in the settings file"));
    }
    match origin {
        Origin::File(path) => frank_settings::remove_value_by(path, id, who)?,
        Origin::Profile(profile) => {
            let key = profile_edit::Key::Setting(id.to_owned());
            profile_edit::unset(&setup.agent_dir, setup.seed(), profile, &key)?;
        }
        Origin::Overlay => {
            return Ok(format!("{id} is set by this run's --config file, which `d` does not write"));
        }
    }
    // A lower layer may set the key too, so the rows are read again, not set to the default.
    let fresh = setting_rows(trust)?;
    let line = fresh.iter().find(|row| row.id == id).map_or_else(
        || format!("{id} reset"),
        |row| {
            apply_agents_chat_split(row);
            format!("{id} = {} ({}), reset", row.value, row.source.label())
        },
    );
    *rows = Some(fresh);
    Ok(line)
}

/// Every settings key as the files on disk give it now, in the order `frank config show` lists them.
fn setting_rows(trust: Option<bool>) -> Result<Vec<SettingView>> {
    rows_of(&Setup::load(trust)?)
}

/// The rows of settings already loaded. The sections flatten in Category::ALL order, as the docked
/// chat's rows do.
fn rows_of(setup: &Setup) -> Result<Vec<SettingView>> {
    Ok(listing::sections(setup)?
        .into_iter()
        .flat_map(|(_, rows)| rows)
        .collect())
}

/// Puts `notice` under the Config cursor's row, or under the page's header when the filter leaves no
/// row. As with an edit's error, its last row starts with the cursor glyph, which is the row the
/// column keeps on screen.
fn insert_notice(
    rows: &mut Vec<Line<'static>>,
    notice: &Result<String>,
    look: &frank_tui_chat::chat::PanelLook,
    width: usize,
) {
    const INDENT: &str = "  ";
    let glyph = &look.theme.panel_hooks_cursor;
    let blank = " ".repeat(visible_width(glyph));
    let cursor = rows
        .iter()
        .position(|row| row.spans.first().is_some_and(|span| span.content == glyph.as_str()));
    if let Some(at) = cursor {
        // The column follows the first row whose first span is the glyph; an empty span ahead of this
        // row's glyph leaves that to the notice.
        rows[at].spans.insert(0, Span::raw(""));
    }
    let (text, colour) = match notice {
        Ok(line) => (line.clone(), look.theme.panel_tab_selected),
        Err(error) => (format!("{error:#}"), tone_colour(look, Tone::Fail)),
    };
    let room = width.saturating_sub(blank.len() + INDENT.len()).max(1);
    let wrapped = wrap_text_with_ansi(&text, room);
    let last = wrapped.len().saturating_sub(1);
    let lines = wrapped.into_iter().enumerate().map(|(index, text)| {
        let lead = if index == last { glyph.clone() } else { blank.clone() };
        Line::from(vec![
            Span::raw(lead),
            Span::raw(INDENT),
            Span::styled(text, Style::default().fg(Color::Indexed(colour))),
        ])
    });
    let at = cursor.map_or(1, |at| at + 1).min(rows.len());
    rows.splice(at..at, lines);
}

/// Publishes the Roles rows for the standalone hosts from the settings and role folders on disk,
/// so they list the chat's seats with no daemon.
fn publish_role_settings(setup: &Setup, trust_override: Option<bool>) {
    // Lenient, as the docked chat's file rows are: the loader's diagnostics are dropped.
    let mut diagnostics = Vec::new();
    let roots = setup.role_roots();
    let roles: Vec<_> = frank_loader::scan(&roots, &mut diagnostics)
        .into_iter()
        .filter_map(Result::ok)
        .collect();
    let selected = setup.selected_profile();
    let playbooks = selected.playbooks(&mut diagnostics);
    let model_roles = &setup.loaded.settings.model_roles;
    let keys: Vec<String> = model_roles.keys().cloned().collect();
    let seats = frank_loader::Seats::load(&roots);
    // The chat's order: the roles a seat names, then every other `modelRoles` key.
    let order = frank_panel::tabs::models::roles_order::ordered(
        seats
            .seats
            .iter()
            .flat_map(|seat| seat.models.iter())
            .filter_map(|model| model.strip_prefix('@')),
        &keys,
    );
    let info = ModelsInfo {
        show_usage: false,
        models: Vec::new(),
        roles: frank_panel::tabs::models::role_layers::layers(&order, model_roles, &[])
            .iter()
            .map(RoleRowView::from)
            .collect(),
        files: frank_panel::tabs::models::role_layers::file_rows(
            &roles,
            &playbooks,
            Some(&selected.profile),
        ),
    };
    models::publish_standalone(trust_override, info);
}

/// The daemon's socket, where a reply to an Inbox question is sent.
fn daemon_socket(setup: &Setup) -> Result<PathBuf> {
    let daemon = setup.loaded.settings.get::<DaemonSettings>();
    Ok(DaemonPaths::resolve(&daemon.dir, &setup.agent_dir)
        .context("resolving the daemon directory")?
        .socket())
}

/// Sends a reply to the daemon. A reply's send runs on a thread of its own, so the column never waits on the daemon.
fn reply_sender(socket: PathBuf) -> impl Fn(String, String) {
    move |item: String, text: String| {
        let socket = socket.clone();
        on_own_thread(async move {
            inbox::answer(socket, item, text, Vec::new()).await;
        })
    }
}

/// Loads an opened item's body on a thread of its own, so neither a paint nor a key waits on the daemon.
fn body_loader(socket: PathBuf) -> impl Fn(String) {
    move |item: String| on_own_thread(load_inbox_body(socket.clone(), item))
}

/// Runs one daemon call to its end on a new thread with its own runtime.
fn on_own_thread(call: impl Future<Output = ()> + Send + 'static) {
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the call's runtime");
        runtime.block_on(call);
    });
}

/// Loads inbox item `item`'s whole body through the daemon's `Show` call, the call `frank inbox show` makes, and
/// hands the answer to the column. The docked column and the standalone hosts all load here.
pub(crate) async fn load_inbox_body(socket: PathBuf, item: String) {
    let body = async {
        let mut client = UnixClient::connect(&socket).await?;
        let items = client.inbox(InboxCall::Show { item: item.clone() }).await?;
        items.into_iter().next().map(|found| found.body).context("the daemon sent no item")
    };
    let body: Result<String> = body.await;
    frank_sidebar::inbox_set_body(&item, body);
}

/// Loads the settings the column reads and starts the daemon feed thread that publishes into it.
/// Also returns the theme's `panelWheelRows`, the rows a wheel turn scrolls, under redesign the
/// source of the Rows-face tabs' lines, and the watch that follows a theme change.
fn start_feed(
    trust_override: Option<bool>,
) -> Result<(Setup, usize, Option<RowsHost>, ThemeWatch)> {
    let setup = Setup::load(trust_override).context("reading settings")?;
    // Stamped before the look is read, so an edit made during start-up is still seen.
    let look_files = LookFiles::new(
        setup.global_file.clone(),
        setup.cwd.join(&setup.app.project_config_dir).join(frank_settings::FILE),
        chat_theme::theme_dir(&setup.agent_dir),
        setup.agent_dir.join(frank_loader::profile::PROFILES_DIR),
    );
    let role_files = models::RoleFiles::new(setup.role_roots());
    agents::record_machine(&setup.loaded.settings);
    crate::app::sidebar_feed::home::record_unreachable_grace(&setup.loaded.settings);
    probe_background(&setup);
    // Lenient, as the chat is: a user theme file that fails to load falls back to the built-in look
    // with one stderr line, instead of the tab exiting on a file the chat would survive.
    let look = frank_theme::chat_theme::resolve_chat_lenient(
        setup.loaded.settings.theme_name(),
        &setup.agent_dir,
    )
    .context("reading the theme")?;
    crate::progress_look::set_progress_look(&look);
    let wheel_rows = look.panel_wheel_rows;
    let panel = setup.loaded.settings.get::<PanelSettings>();
    frank_sidebar::set_agents_active_only(panel.agents_active_only);
    frank_sidebar::set_agents_chat_split_enabled(panel.agents_chat_split);
    frank_sidebar::set_agents_wide_cols(panel.wide_cols);
    frank_sidebar::set_agents_meter(panel.agents_meter);
    frank_sidebar::set_agents_live_line(panel.density == PanelDensity::Cozy);
    frank_sidebar::set_agents_playbook_tag(panel.agents_playbook_tag);
    frank_sidebar::set_agents_group_by_playbook(panel.agents_group_by_playbook);
    frank_sidebar::set_agents_scope_all(panel.agents_scope == PanelAgentsScope::All);
    let start_dir = std::env::current_dir()?;
    frank_sidebar::set_start_dir(start_dir.canonicalize().unwrap_or(start_dir));
    frank_sidebar::set_trunk(frank_settings::land::trunk_ref(&setup.loaded.settings));
    frank_sidebar::set_waiting_secs(panel.waiting_secs);
    frank_sidebar::set_waiting_view(panel.waiting_view);
    frank_sidebar::set_agents_idle_secs(panel.agents_idle_secs);
    frank_sidebar::set_usage_view(panel.usage_range.name(), panel.usage_graph.name());
    frank_sidebar::set_inbox_mobile(panel.inbox_mobile);
    let design = panel.design;
    let (prefs, _) = ChatPrefs::resolve(
        &setup.app,
        &setup.loaded.settings,
        &setup.agent_dir,
        setup.run_off.themes,
    )
    .context("reading the chat preferences")?;
    let chat_look = look_map::look_at_startup(&prefs, &setup.app.text_table, &setup.agent_dir)?;
    publish_palette(&chat_look.0);
    // The shared footer draws the keys the chat's keymap binds, the same items the docked chat's
    // startup sets beside its key hint. Both hosts (`frank panel` and `frank --tab`) come through here.
    frank_sidebar::set_panel_footer(panel_footer(&prefs.keys, design));
    let registry = Registry::build(design, &[]);
    strip::apply_order(&panel.tabs, &panel.tab_groups, &registry);
    // No chat runs here and the daemon feed carries no extensions, so the Extensions tab and the
    // Config page list the skills read from disk, once.
    let disk_extensions = extensions::standalone_view(&setup);
    extensions::publish_view(disk_extensions.as_ref());
    publish_role_settings(&setup, trust_override);
    let host = match design {
        PanelDesign::Classic => None,
        PanelDesign::Redesign => {
            Some(RowsHost::new(
                &setup,
                &prefs,
                chat_look,
                registry,
                disk_extensions.as_ref(),
                trust_override,
            )?)
        }
    };
    let document = host.as_ref().map(|host| Arc::clone(&host.document));
    let gate = setup.loaded.settings.get::<GateSettings>();
    crate::app::sidebar_feed::gates::publish_paths(&setup.agent_dir, &setup.loaded.settings);
    let rows = frank_runtime::runtime::setup::listing::rows(&setup)?;
    let ids = &setup.loaded.settings.get::<PanelSettings>().settings_rows;
    let path = setup
        .agent_dir
        .join(frank_settings::FILE)
        .display()
        .to_string();
    frank_sidebar::publish_settings(
        crate::app::sidebar_feed::settings::curated_rows(&rows, ids, &path, false),
    );
    let daemon = setup.loaded.settings.get::<DaemonSettings>();
    let paths = DaemonPaths::resolve(&daemon.dir, &setup.agent_dir)
        .context("resolving the daemon directory")?;
    let socket = paths.socket();
    let agent_dir = setup.agent_dir.clone();
    let settings = setup.global_only.settings.clone();
    let landings_file = gate.landings_file.clone();
    // The directory the docked chat lists: the default session folder for this cwd, as `setup::session_dir` gives it.
    let session_dir = frank_runtime::runtime::setup::session_dir(
        None,
        &setup.app.session_dir_env,
        std::env::var(&setup.app.session_dir_env).ok().as_deref(),
        setup.loaded.settings.session_dir.as_deref(),
        &setup.cwd,
        &setup.agent_dir.join(&setup.app.sessions_dir_name),
    )?
    .dir;
    publish_unavailable(&session_dir, Duration::from_millis(panel.sample_ms), design);
    std::thread::spawn(move || {
        feed(&socket, agent_dir, settings, landings_file, look, design, document, session_dir)
    });
    let watch = ThemeWatch {
        files: look_files,
        roles: role_files,
        due: Instant::now() + prefs.look_poll,
        prefs,
        trust_override,
    };
    Ok((setup, wheel_rows, host, watch))
}

/// Records the terminal's background for `theme = "auto"`. Call it before the theme is resolved
/// and before the screen is set up.
pub(crate) fn probe_background(setup: &Setup) {
    // The terminal's own background is only needed for `theme = "auto"`, so only that theme asks for
    // it: any other theme would pay the wait and lose keys typed in it. A terminal that does not
    // answer leaves the answer unset, which draws the dark theme.
    if setup.loaded.settings.theme == chat_theme::AUTO_THEME {
        let timeout = Duration::from_millis(
            setup
                .loaded
                .settings
                .get::<ChatSettings>()
                .color_query_timeout_ms,
        );
        if let Some(background) = osc::query_background(timeout) {
            chat_theme::set_light_background(background == TerminalBackground::Light);
        }
    }
}

/// The shared footer row under the column's tabs: the keys that walk the tabs, scroll the body and
/// cycle the mode, each as its first binding is written in settings (`alt+j`, not the macOS `option+j`
/// label). The same items the docked chat builds in `app::startup::panel_footer`, which is private to
/// its module, so this stays textually the same. Redesign adds the numbered-tab key first, since its
/// strip is nine numbered tabs, and both hosts draw the design `panel.design` names.
fn panel_footer(keys: &ChatKeys, design: PanelDesign) -> Vec<String> {
    let key = |action: Action| keys.keys(action).first().cloned().unwrap_or_default();
    let tabs = format!(
        "{} tabs",
        ChatKeys::pair(&key(Action::PanelNextTab), &key(Action::PanelPrevTab))
    );
    let scroll = format!(
        "{} scroll",
        ChatKeys::pair(&key(Action::PanelNextRow), &key(Action::PanelPrevRow))
    );
    let mode = format!("{} mode", key(Action::PanelToggle));
    match design {
        PanelDesign::Classic => vec![tabs, scroll, mode],
        PanelDesign::Redesign => vec!["1-9 tab".to_owned(), tabs, scroll, mode],
    }
}

/// Subscribes to the daemon's feed on a runtime of its own and publishes each document into the
/// tab, reconnecting when the daemon is absent or goes away.
#[allow(clippy::too_many_arguments)]
fn feed(
    socket: &Path,
    agent_dir: std::path::PathBuf,
    settings: frank_settings::Settings,
    landings_file: String,
    look: frank_chat_look::ChatLook,
    design: PanelDesign,
    document: Option<Arc<Mutex<PanelState>>>,
    session_dir: PathBuf,
) {
    let sample = Duration::from_millis(settings.get::<PanelSettings>().sample_ms);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the tab feed's runtime");
    runtime.block_on(async {
        let mut viewed = lane_view::feed_lanes();
        loop {
            let lanes = viewed.borrow_and_update().clone();
            if let Ok(mut client) = UnixClient::connect(socket).await
                && lanes.subscribe(&mut client, true).await.is_ok()
            {
                // The last feed's own `request_failures`, before `publish` fills in the chat's read.
                let mut fed_failures = None;
                let mut fed_sessions: Vec<SessionRowView> = Vec::new();
                loop {
                    let message = loop {
                        // `next_msg` is cancel safe, so another branch never loses a message half received.
                        tokio::select! {
                            message = client.next_msg() => break message,
                            Ok(()) = viewed.changed() => {
                                let lanes = viewed.borrow_and_update().clone();
                                if let Err(error) = lanes.subscribe(&mut client, true).await {
                                    break Err(error);
                                }
                            }
                            () = usage::plan_limits_read() => {
                                keep_plan_rows(
                                    document.as_deref(),
                                    &fed_failures,
                                    &agent_dir,
                                    settings.get::<PanelSettings>().usage_seat_hold_secs,
                                );
                            }
                            () = session_listings_landed() => {
                                publish_sessions(
                                    &fed_sessions,
                                    &session_dir,
                                    sample,
                                    design,
                                    DaemonAvailability::Available,
                                );
                            }
                        }
                    };
                    let Ok(Some(message)) = message else { break };
                    if let ServerMsg::Feed { mut state } = message {
                        fed_failures.clone_from(&state.request_failures);
                        fed_sessions = state.sessions.clone().unwrap_or_default();
                        publish(
                            &mut state,
                            &settings,
                            &agent_dir,
                            &session_dir,
                            &landings_file,
                            &look,
                            design,
                        );
                        keep_config(document.as_deref(), &mut state);
                    }
                }
                // The feed ended: the daemon is gone until the next subscribe answers.
                publish_unavailable(&session_dir, sample, design);
                keep_config_unavailable(document.as_deref());
            }
            // The first local listing may land while the daemon is away. Its landing is kept as a permit, so this
            // wakes at once and draws the rows the feed could not, rather than waiting for a daemon that is not there.
            tokio::select! {
                () = tokio::time::sleep(RETRY) => {}
                () = session_listings_landed() => {
                    publish_unavailable(&session_dir, sample, design);
                }
            }
        }
    });
}

fn publish(
    state: &mut PanelState,
    settings: &frank_settings::Settings,
    agent_dir: &Path,
    session_dir: &Path,
    landings_file: &str,
    look: &frank_chat_look::ChatLook,
    design: PanelDesign,
) {
    // The tab has no session here, so the daemon's own ring of recent hub sends is its only
    // source: the same section the chat's tab merges, drawn by the same row builder.
    frank_sidebar::set_irc_rows(crate::app::sidebar_feed::irc::named_rows(
        state.irc.as_deref().unwrap_or_default(),
        state.lanes.as_deref().unwrap_or_default(),
        design == PanelDesign::Redesign,
    ));
    hooks::fill(state.hooks.as_deref().unwrap_or_default());
    // A feed with no extensions section leaves the list published from disk at startup.
    if state.extensions.is_some() {
        extensions::publish_view(state.extensions.as_ref());
    }
    units::publish_document(state, agent_dir, landings_file);
    inbox::publish_document(state.inbox.as_ref(), state.mail.as_ref());
    crate::app::sidebar_feed::devices::publish_rows(state.devices.as_deref());
    // The Home tab's top half and the Devices build-queue box take the feed here, with the docked
    // chat's own row mapping (`home::publish`), so the redesign's Home draws the rows the chat's does.
    // Home's ACCOUNTS block reads the plan-limit rows, so the chat's order (wake.rs) runs first: the
    // read, then the chat's own read when the daemon feed carries none.
    let seat_hold_secs = settings.get::<PanelSettings>().usage_seat_hold_secs;
    usage::fill_plan_rows(state, agent_dir, seat_hold_secs);
    let lanes = state.lanes.as_deref().unwrap_or_default();
    let agents_list = state.agents.as_deref().unwrap_or_default();
    crate::app::sidebar_feed::home::publish(state, settings.get::<PanelSettings>().waiting_view);
    crate::app::sidebar_feed::todos::publish_phases(
        state.todos.as_deref().unwrap_or_default(),
    );
    crate::app::sidebar_feed::asks::publish_rows(state.asks.as_deref().unwrap_or_default());
    publish_sessions(
        state.sessions.as_deref().unwrap_or_default(),
        session_dir,
        Duration::from_millis(settings.get::<PanelSettings>().sample_ms),
        design,
        DaemonAvailability::Available,
    );
    // The pane sits on the daemon's own session: its lane draws as the root, every other lane as
    // roster rows, and a peer machine's lanes under its machine root. Without a session id the roster
    // still lists; only the root row needs one.
    let where_runs = frank_lane_commands::where_runs::of_lanes(settings, agent_dir, lanes);
    let roots = agents::root_sessions(state.sessions.as_deref().unwrap_or_default());
    let listed = agents::listed(lanes, lanes, agents_list);
    agents::publish_state(
        state.session.id.as_deref(),
        Some(state.model.id.as_str()),
        agents::Sources {
            lanes: &listed.lanes,
            agents: &listed.agents,
            roster: &listed.roster,
            index_lanes: lanes,
            index_agents: agents_list,
            sessions: &roots,
            projects: state.projects.as_deref().unwrap_or_default(),
            waiting_view: settings.get::<PanelSettings>().waiting_view,
        },
        where_runs.as_ref(),
        look,
    );
    agents::produce_progress(lanes, agents_list);
    frank_sidebar::daemon_answered();
    usage::publish_tokens(state);
    usage::publish_plan_limits(agent_dir, seat_hold_secs);
}

/// Moves the feed's sections the Config page lists into the Rows tabs' document, and copies the
/// plan rows there for its provider rows. A feed with no extensions section
/// leaves the one read from disk. Runs after `publish`, which fills the limits the feed lacks;
/// `state` keeps its own for `publish`'s other readers.
fn keep_config(document: Option<&Mutex<PanelState>>, state: &mut PanelState) {
    if let Some(document) = document {
        let mut document = document.lock().unwrap_or_else(PoisonError::into_inner);
        if state.extensions.is_some() {
            document.extensions = state.extensions.take();
        }
        document.hooks = state.hooks.take();
        document.plan_limits.clone_from(&state.plan_limits);
        document.request_failures.clone_from(&state.request_failures);
        document.provider_balances.clone_from(&state.provider_balances);
    }
}

/// Copies the rows of a plan-limit read that has just finished into the Rows tabs' document, so
/// they draw without waiting for the next feed. The last feed's `fed_failures` win over that read.
fn keep_plan_rows(
    document: Option<&Mutex<PanelState>>,
    fed_failures: &Option<Vec<RequestFailure>>,
    agent_dir: &Path,
    seat_hold_secs: u64,
) {
    if let Some(document) = document {
        let mut document = document.lock().unwrap_or_else(PoisonError::into_inner);
        document.plan_limits = None;
        document.request_failures.clone_from(fed_failures);
        usage::fill_plan_rows(&mut document, agent_dir, seat_hold_secs);
    }
}

/// Drops the feed's hooks and plan rows once the feed is lost, so the Config page does not draw
/// them as live. The extensions section stays: its skills are read from disk.
fn keep_config_unavailable(document: Option<&Mutex<PanelState>>) {
    if let Some(document) = document {
        let mut document = document.lock().unwrap_or_else(PoisonError::into_inner);
        document.hooks = None;
        document.plan_limits = None;
        document.request_failures = None;
        document.provider_balances.clear();
    }
}

/// The Sessions tab with the listing of `session_dir` and no daemon rows, the running tally cleared so
/// the Home and Agents headers draw `-`, the Home job rows dropped, and the Agents cache marked stale, so the tab stops drawing the
/// last snapshot as live. It is the state before the feed first answers and after the feed is lost; it
/// also stops the column's own poll, which would fail against this socket.
fn publish_unavailable(session_dir: &Path, sample: Duration, design: PanelDesign) {
    publish_sessions(&[], session_dir, sample, design, DaemonAvailability::Unavailable);
    // Before the tree loses its rows, so no paint counts an empty tree against the old tally.
    frank_sidebar::running::set_running(None);
    frank_sidebar::clear_home_jobs();
    frank_sidebar::daemon_unavailable("daemon feed unavailable");
}

/// Publishes the Sessions tab's rows: one per session in `session_dir`'s listing, with the daemon's `fed`
/// sessions laid over it (activity, tokens, model and cost), then each fed session the listing lacks, so a
/// session started in another directory still shows. No chat runs here, so the feed is the only source of
/// a session's phase.
fn publish_sessions(
    fed: &[SessionRowView],
    session_dir: &Path,
    sample: Duration,
    design: PanelDesign,
    daemon: DaemonAvailability,
) {
    let (listings, loaded, read_failed) = session_listings(Some(session_dir), sample);
    let facts: HashMap<String, sessions::Facts> = fed
        .iter()
        .map(|view| {
            (
                view.id.clone(),
                sessions::Facts {
                    model: view.model.clone().unwrap_or_default(),
                    cost: view.cost_nano_usd.map(|nano| nano as f64 / 1e9),
                    tokens: view.tokens.filter(|n| *n > 0),
                    outcome: None,
                },
            )
        })
        .collect();
    let mut rows =
        sessions::merged_rows(&listings, fed, None, design == PanelDesign::Redesign, &facts);
    rows.extend(
        fed.iter()
            .filter(|view| !listings.iter().any(|listing| listing.id == view.id))
            .map(|view| session_row(view, design)),
    );
    session_source::publish_host(SessionSnapshot {
        rows,
        daemon,
        loaded,
        read_failed,
    });
}

/// What a session in `phase` is doing, as its Sessions row draws it.
pub(crate) fn activity(phase: SessionPhase) -> SessionActivity {
    match phase {
        SessionPhase::AwaitingApproval | SessionPhase::WaitingOnAsk => SessionActivity::Waiting,
        SessionPhase::Running | SessionPhase::Reading | SessionPhase::Generating => {
            SessionActivity::Working
        }
        SessionPhase::Error => SessionActivity::Failed,
        SessionPhase::Idle
        | SessionPhase::Queued
        | SessionPhase::Unloaded
        | SessionPhase::CutOff
        | SessionPhase::Unknown => SessionActivity::Quiet,
    }
}

/// One daemon session as the Sessions tab draws it. The feed document has no outcome, turn count or
/// start time, so those stay empty, as the chat's own rows leave them. Only redesign has a waiting
/// mark for a question left open after its turn; classic would draw it as running.
fn session_row(view: &SessionRowView, design: PanelDesign) -> SessionRow {
    SessionRow {
        id: view.id.clone(),
        path: None,
        project_dir: view.project.clone(),
        repo_dir: view.repo_dir.clone().unwrap_or_default(),
        title: view
            .name
            .clone()
            .or_else(|| view.first_message.clone())
            .unwrap_or_default(),
        model: view.model.clone().unwrap_or_default(),
        started: String::new(),
        mtime: Some(UNIX_EPOCH + Duration::from_millis(view.last_event_ms)),
        msg_count: view.message_count.unwrap_or_default() as usize,
        turn_count: 0,
        first_preview: view.first_message.clone().unwrap_or_default(),
        cost: view.cost_nano_usd.map(|nano| nano as f64 / 1e9),
        tokens: view.tokens.filter(|n| *n > 0),
        outcome: None,
        duration: None,
        activity: if design == PanelDesign::Redesign && view.asking {
            SessionActivity::Waiting
        } else {
            activity(view.state)
        },
        source: RowSource::Daemon,
    }
}
