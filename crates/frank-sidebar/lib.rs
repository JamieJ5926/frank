// The root modules below are old Frank's verbatim lift (AGENTS.md rule 17) and carry the allow on their `mod` lines;
// ui/ is Frank's own code and is linted (an earlier issue).
mod account_mask;
mod panel_scroll;
mod ui;
mod extension_sources;
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, warnings)]
pub mod mock_design;
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, warnings)]
mod live_turn;
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, warnings)]
mod stderr_guard;
mod rates;
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, warnings)]
mod prefs;
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, warnings)]
mod cpamp;
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, warnings)]
mod root_sessions;
mod panel_data;
mod panel_assets;
mod gate_devices;
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, warnings)]
mod orchestration;
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, warnings)]
mod scene;
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, warnings)]
mod timestamp_label;
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, warnings)]
mod attachment_chips;
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, warnings)]
mod irc_relay;
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, warnings)]
mod irc_rows;
#[allow(dead_code, unused_imports, unused_variables, unused_mut, unused_assignments, warnings)]
mod popup;
pub use popup::draw_popup;
mod agent_tree_row;
mod session_paths;

/// Old Frank's palette store. v2's chat sets the current palette from its theme before each paint.
pub use ui::theme;
/// Whether a palette is a light theme, the test that picks the redesign's paper seed over dusk.
pub use mock_design::is_light;
/// The Agents tab's snapshot entry point, which v2's chat feeds its own roster into each paint.
pub use ui::tabs::agent_subscribe::{
    LaneMeta, daemon_answered, daemon_unavailable, lane_meta, publish_host_snapshot,
    publish_machine_rows, publish_root_snapshots, sum_tokens,
};
pub use ui::tabs::agent_tree_view::sum_text;
/// The lane id of the Agents row the column highlights, read by the chat for Enter.
pub use ui::tabs::agents::strip_cd;
pub use ui::tabs::agents::{selected_agent_lane, select_agent_lane, select_refused_hidden, toggle_agents_active_only, is_unit_seat, is_reviewer_seat, ProgressLook, FrankStrip, FrankStage, ProgressStyle, set_progress, set_frank_progress, set_host_model, set_key_hint, set_cancel_ask, progress_strip_text, progress_wanted, frank_pct, state_dot};
/// The row type that entry point takes.
pub use orchestration::OrchestratedAgentSnapshot;
/// Old Frank's Providers tab, which v2's chat publishes its provider rows into before each paint.
pub use ui::tabs::providers;
/// The tab strip's tabs and its extension tabs, published by the chat before each paint, and the
/// id and label the strip draws for a slot.
pub use ui::strip::{
    ColumnFace, ColumnTab, builtin_id_at, column_tree_tab_ids, label_at, set_column_tabs, set_extension_tabs,
    set_rules_rows,
};

/// Whether the shown column tabs are the redesign's, the check the lane view frames its tiles by.
pub fn is_redesign() -> bool {
    ui::strip::is_redesign()
}

thread_local! {
    /// Whether the Inbox tab draws its one-view mobile layout. Set by the host at startup.
    static INBOX_MOBILE: std::cell::RefCell<bool> = const { std::cell::RefCell::new(false) };
}

/// Turns the Inbox tab's mobile layout on or off: one full-width view at a time, the list or the
/// reading view, never a split. Off by default.
pub fn set_inbox_mobile(on: bool) {
    INBOX_MOBILE.with(|slot| *slot.borrow_mut() = on);
}

/// Clears any pending cursor follow for a sent reply.
pub fn inbox_forget_reply_follow() {
    ui::tabs::inbox::forget_reply_follow();
}

/// Whether the Inbox tab is the active tab and is showing its mobile reading view.
pub fn inbox_reading_view() -> bool {
    ui::strip::builtin_id_at(active()) == Some("inbox") && ui::tabs::inbox::reading_view_shown()
}

/// Whether the Inbox tab draws its mobile layout.
pub(crate) fn inbox_mobile() -> bool {
    INBOX_MOBILE.with(|slot| *slot.borrow())
}
/// The footer row under the tabs with no key row of their own: the keys the chat's keymap binds.
pub use ui::column::set_panel_footer;
/// The Inbox tab's folder, pane and row types and its store setter, which the chat publishes its
/// open items and mail into.
/// The Home tab's live sections, and the setter the host publishes them through.
pub use ui::tabs::home::{
    HomeAccount, HomeBuild, HomeData, HomeDevice, HomeLand, HomeLane, HomePlanWindow, clear_home_jobs, set_home_data,
};
/// The daemon's running tally, which the host publishes with `running::set_running` and Home and Agents draw.
pub use ui::running;
/// The Home tab's lane state is the mock's `St`; frank-chat names it `HomeState`.
pub use mock_design::St as HomeState;
pub use ui::tabs::inbox::{
    InboxFolder, InboxPane, InboxRow, InboxTab, PaneOption, inbox_answer_target, inbox_multi_enter,
    inbox_quote_target, inbox_reopen_target, inbox_tick_digit, open_item as inbox_open_item,
    reply_key as inbox_reply_key, reply_open as inbox_reply_open,
    box_lines as inbox_reply_box, set_tab as set_inbox_tab,
    set_body as inbox_set_body, take_body_request as inbox_take_body_request,
};
/// How many tabs the strip draws, static and extension, for a caller that lists them.
pub use ui::strip::len as tab_count;
/// One built-in tab run full-screen by its own process (`frank --tab <Name>`): its strip index by
/// name, and the loop that draws and keys it. `run_column` runs the whole strip (`frank panel`).
pub use ui::tab_only::{run, run_column, tab_index};
/// An extension tab's id, title and body, the type `set_extension_tabs` takes.
pub use ui::strip::ExtensionTab;
/// The Sessions tab's cached snapshot. The host publishes its own rows into it before each paint.
pub use ui::tabs::session_source;
/// The row and snapshot types `session_source::publish_host` takes.
pub use panel_data::session_bridge::{DaemonAvailability, RowSource, SessionActivity, SessionRow, SessionSnapshot};
/// Old Frank's Models tab: its cache and its roles view, with the setters that fill them from a
/// document read elsewhere, and the report-only switch the chat's own writer implies.
pub use ui::tabs::models;
pub use ui::tabs::models_roles_view;
pub use ui::tabs::role_layers;
/// The types those setters take, so a caller can build them without a second copy.
pub mod model_catalog;
/// Old Frank's usage store. v2's chat writes its own journal-wide usage snapshot into it.
pub use panel_data::usage_db;
/// Replaces the plan-limit and balance rows the Usage tab draws, from the metrics index the chat reads.
pub use ui::plan_quota::{BalanceLine, PlanLimit, current_balances, current_source, publish_balances, publish_limits, PlanLimitSource};
/// Replaces the shown account names the panel draws in place of an account label, and reads one back.
pub use ui::plan_quota::{account_name, account_names, publish_account_names};
/// Replaces the daemon forecast rows the Usage tab draws for capped lanes and lead trees.
pub use ui::plan_quota::{set_forecast_rows, ForecastLine};
/// The host paths and panel settings the chat sets before the first paint.
/// The Agents read-only session view's trait and holder; frank-chat installs the detail here.
pub use ui::lane_detail;
pub use ui::lane_detail::{focus_agents_chat_pane, focus_agents_list_from_chat};
pub use ui::config::{
    agents_active_only, agents_chat_split_enabled, agents_wide_cols, set_agents_chat_split_enabled,
    set_agents_chat_split_focus_hint, set_agents_chat_split_hint, set_agents_chat_split_notice,
};
/// The project registry the panel feed sets once per refresh: every tab's project names and colours come from it.
pub use ui::projects::{ProjectEntry, set_projects};
pub use ui::config::{agents_idle_secs, set_agents_active_only, set_agents_group_by_playbook, set_agents_idle_secs, set_agents_live_line, set_agents_meter, set_agents_playbook_tag, set_agents_scope_all, set_agents_wide_cols, set_gate_paths, set_orch_store, set_start_dir, set_usage_view, set_waiting_secs, set_waiting_view, waiting_secs};
/// Replaces the token totals the Usage tab draws beside the plan-limit rows, and the view's types.
pub use ui::config::{set_token_usage, TokenBucketView, TokenRangeView, TokenRow, TokenView};

/// Old Frank's held follow-up store, written by the chat so the Queue tab lists what waits.
pub use attachment_chips::Pending;
pub use live_turn::{clear_queued, push_queued};

/// Old Frank's Hooks tab reader. v2's chat publishes its extension hooks' rows into it before each paint.
pub use ui::tabs::hooks::hook_live;

/// Old Frank's Todos tab reader. v2's chat fills its cache from the session's todo roster.
pub use ui::tabs::todos::todo_live;
pub use ui::tabs::ask_live;
/// v2's chat publishes the Extensions tab's snapshot and the Skills inventory before each paint.
pub use ui::tabs::{extensions, skills};

/// The chat publishes v2's settings registry as this tab's rows, and applies an edit through the
/// tab's own live-apply hook.
pub use ui::tabs::settings::{publish as publish_settings, register_live_apply, selected_id as settings_selected_id, set_shown_value as settings_set_shown_value, typing as settings_typing, LiveRow};

/// The chat publishes v2's task board as the Units tab's rows, in place of the orchestrator's
/// `units.tsv` that v2 never writes.
pub use ui::tabs::units_source::{
    LandAttempt, SlotWait, UnitRow, land_attempts_in, live_gate_runs, live_slot_waits, publish_units,
};
pub use ui::tabs::units_sections::set_trunk;

/// The IRC tab's row type and the parse of an `irc:relay` content string, so the host can hand the
/// tab old Frank's own rows. `set_irc_rows` replaces the list the column paints.
pub use irc_relay::IrcRelay;
pub use irc_rows::set_irc_rows;
pub use scene::{ChatLine, ChatRole};

use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub use ui::devices;
pub use ui::tabs::devices::{BuildRow, set_build_queue};

/// Each tab's warm cache, set once before the first docked paint.
static WARM: LazyLock<()> = LazyLock::new(|| {
    ui::tabs::proxy::warm();
    ui::tabs::gates::warm();
});
/// Draws reply text as styled lines at a width. The chat registers this so the docked tab draws replies
/// with the chat's own markdown renderer and look; the layer table stops frank-sidebar importing it.
pub type ReplyRenderer = Box<dyn Fn(&str, u16) -> Vec<ratatui::text::Line<'static>> + Send + Sync>;
/// Held as an `Arc` so a paint clones it out of the registry and calls it with the lock released.
static REPLY_RENDERER: std::sync::Mutex<Option<std::sync::Arc<dyn Fn(&str, u16) -> Vec<ratatui::text::Line<'static>> + Send + Sync>>> =
    std::sync::Mutex::new(None);

/// Registers the chat's reply renderer, replacing the one before it (a theme reload registers again).
pub fn set_reply_renderer(renderer: ReplyRenderer) {
    *REPLY_RENDERER.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(renderer.into());
}

/// Whether the chat registered a reply renderer; a host without one (`frank panel`, `frank --tab`) draws no reply rows.
pub(crate) fn has_reply_renderer() -> bool {
    REPLY_RENDERER.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_some()
}

/// `text` drawn by the registered reply renderer; empty when the chat registered none. The renderer runs
/// after the registry lock is dropped, so it may register a renderer itself.
pub(crate) fn render_reply(text: &str, width: u16) -> Vec<ratatui::text::Line<'static>> {
    let renderer = REPLY_RENDERER.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
    match renderer {
        Some(renderer) => renderer(text, width),
        None => Vec::new(),
    }
}
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static FOCUSED: AtomicBool = AtomicBool::new(false);
/// The Theme tab's key `t` or `r`, queued for the chat: old Frank's column has no look of its own.
static THEME_KEY: std::sync::Mutex<Option<char>> = std::sync::Mutex::new(None);

/// The Theme tab's key the column took since the chat last asked for it, if any.
pub fn take_theme_key() -> Option<char> {
    THEME_KEY.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()
}

/// The strip index the column shows. A strip that shrank under the stored index shows its last tab.
pub fn active() -> usize {
    ACTIVE.load(Ordering::Relaxed)
        .min(ui::strip::len().saturating_sub(1))
}

/// Closes the column's visibility: no tab's background loader runs while the panel is not drawn.
pub fn hide() {
    ui::lane_detail::clear_agents_split_regions();
    ui::tab_gate::set_visible(None::<&str>);
}

/// Shows the tab with the built-in id `name`, or with the label `name` (a restart's stored label, an extension
/// title), ignoring ASCII case, as a mode switch or the chat's own selection names it. A name the strip does
/// not draw leaves the tab where it is.
pub fn show(name: &str) {
    if let Some(index) = ui::strip::index_of(name) {
        show_index(index);
    }
}

/// Shows the tab at strip index `index`. Index-keyed, so an extension tab whose title equals a built-in name stays the tab it is.
pub fn show_index(index: usize) {
    ACTIVE.store(index, Ordering::Relaxed);
}

thread_local! {
    /// The column's cells, recoloured from old Frank's built-in palette to v2's theme. Kept across
    /// frames so a repaint reuses its cells.
    static RECOLOUR: std::cell::RefCell<ratatui::buffer::Buffer> =
        std::cell::RefCell::new(ratatui::buffer::Buffer::empty(ratatui::layout::Rect::ZERO));
}

/// Ends the lane view and the reply box when the column shows the tab with the native body `id` (empty for an extension tab or a
/// rows tab), a tab they do not belong to. Every paint calls it (`draw` and `run_column`), so a tab change by click, key or the
/// chat ends them the same way.
pub fn close_off_tab(id: &str) {
    if !ui::lane_detail::hosted_by(id) {
        let was_open = ui::lane_detail::is_open();
        ui::lane_detail::close();
        if was_open {
            blur();
        }
    }
    if id != "inbox" {
        ui::tabs::inbox::close_reply();
    }
}

/// The rows of a panel rect the shown tab's own content gets when `draw` paints it there: not the strip, the
/// rule, the status rows or the footer.
pub fn panel_body_area(area: ratatui::layout::Rect) -> ratatui::layout::Rect {
    ui::column::tab_body_area(area, active())
}

/// Draws old Frank's side panel into `area`, exactly as old Frank's column painted it, with old
/// Frank's chat/panel divider lit while the column has focus. The theme is applied the way old
/// Frank's `draw_frame` applied it: the column paints built-in slots and keys
/// (`ui::theme::ROLE_KEY_*`, `PROGRESS_KEY_*`), and `remap_buffer` maps each once to the current look,
/// here over the column and its divider only. A tab whose face is `Rows` paints `rows` as its body, after that
/// remap, because the host's lines already carry the final palette.
pub fn draw(
    frame: &mut ratatui::Frame<'_>,
    area: ratatui::layout::Rect,
    divider: Option<u16>,
    rows: &[ratatui::text::Line<'static>],
) {
    LazyLock::force(&WARM);
    let active = active();
    ui::tab_gate::set_visible(ui::strip::builtin_id_at(active).map(|_| ui::tabs::tab_label(active)));
    close_off_tab(ui::strip::native_id_at(active).unwrap_or(""));
    // The lane view re-reads its transcript on each paint.
    ui::lane_detail::tick();
    let rows_area = ui::column::render(frame, area, active);
    let mut painted = area;
    if let Some(divider) = divider {
        let chat = ratatui::layout::Rect { x: 0, width: divider, ..area };
        let columns = ui::column::ColumnLayout { chat, info: area, footer: ratatui::layout::Rect::default() };
        ui::column::render_chat_divider(frame, columns, FOCUSED.load(Ordering::Relaxed));
        painted = painted.union(ratatui::layout::Rect { x: divider, width: 1, ..area });
    }
    let painted = painted.intersection(frame.area());
    recolour(frame.buffer_mut(), painted);
    if let Some(body) = rows_area {
        ui::tabs::paint_rows(frame, body.intersection(frame.area()), active, rows);
    }
}

/// Remaps `area` from the built-in palette to the current look. Every paint of the column goes through
/// here: `draw` for the chat, and the two full-screen runs in `ui::tab_only` (`frank --tab`, `frank panel`).
/// On a light theme it also darkens the built-in indexed text colours that would not read.
fn recolour(buf: &mut ratatui::buffer::Buffer, area: ratatui::layout::Rect) {
    let current = ui::theme::current();
    RECOLOUR.with(|scratch| {
        let mut scratch = scratch.borrow_mut();
        scratch.resize(area);
        for position in area.positions() {
            scratch[position].clone_from(&buf[position]);
        }
        ui::theme::remap_buffer(&mut scratch, &ui::theme::Palette::DEFAULT, &current);
        ui::tabs::agents::remap_rail(&mut scratch);
        // The built-in colours with no slot in the look (the seat tags) are pastels made for a dark background.
        if is_light(&current) {
            for position in area.positions() {
                if matches!(buf[position].fg, ratatui::style::Color::Indexed(_)) && buf[position].fg == scratch[position].fg {
                    scratch[position].fg = mock_design::readable_on(scratch[position].fg, scratch[position].bg);
                }
            }
        }
        // A reply cell already carries its final chat colours: put it back as drawn, less the marker.
        for position in area.positions() {
            if buf[position].modifier.contains(ui::tabs::agents::KEEP_COLOURS) {
                scratch[position].clone_from(&buf[position]);
                scratch[position].modifier.remove(ui::tabs::agents::KEEP_COLOURS);
            }
        }
        buf.merge(&scratch);
    });
}

/// Old Frank's left click in the info column (mouse_events.rs): the top row picks the tab under the
/// pointer, and any click gives the column focus. Below the strip, an open lane view takes a press on one of its
/// tiles, except over the tree beside it; any other press on the Inbox tab is the Inbox's.
pub fn click(area: ratatui::layout::Rect, mouse: &crossterm::event::MouseEvent) {
    use ratatui::layout::Position;
    if mouse.row == area.y {
        let active = active();
        if let Some(index) = ui::strip::tab_at(active, area.width as usize, (mouse.column - area.x) as usize) {
            ACTIVE.store(index, Ordering::Relaxed);
        }
    } else if let Some((tree, chat)) = ui::lane_detail::agents_split_regions() {
        let at = Position::new(mouse.column, mouse.row);
        if tree.contains(at) {
            ui::lane_detail::focus_agents_tree(true);
            if let Some(lane) = ui::tabs::agents::click_row(mouse.column, mouse.row) {
                ui::lane_detail::open(&lane);
            }
        } else if chat.contains(at) {
            ui::lane_detail::focus_agents_tree(false);
            ui::lane_detail::mouse(mouse);
        }
    } else if ui::strip::native_id_at(active()).is_some_and(ui::lane_detail::hosted_by)
        && !ui::lane_detail::tree_covers(mouse.column, mouse.row)
        && ui::lane_detail::mouse(mouse)
    {
        // The lane tile took the press.
    } else if ui::strip::builtin_id_at(active()) == Some("inbox") {
        ui::tabs::inbox::click(mouse.column, mouse.row);
    } else if matches!(ui::strip::builtin_id_at(active()), Some("agents" | "home"))
        && (!ui::lane_detail::is_open() || ui::lane_detail::tree_covers(mouse.column, mouse.row))
        && let Some(lane) = ui::tabs::agents::click_row(mouse.column, mouse.row)
    {
        // A press on the tree: a standing chat row with kids folds, any other agent row opens its lane.
        ui::lane_detail::open(&lane);
    }
    FOCUSED.store(true, Ordering::Relaxed);
}

/// A left drag or release, for the lane tile that took the press. A press outside the column blurs it, so a drag
/// begun there is never the tile's. Says whether a tile took the event.
pub fn drag(mouse: &crossterm::event::MouseEvent) -> bool {
    focused() && ui::lane_detail::mouse(mouse)
}

/// Whether the column has focus: plain keys go to it, not the input.
pub fn focused() -> bool {
    FOCUSED.load(Ordering::Relaxed)
}

/// The active tab's built-in id (`active()`, clamped); `None` for an extension tab, whose title no built-in check compares with.
pub fn active_builtin() -> Option<&'static str> {
    ui::strip::builtin_id_at(active())
}

/// `active_builtin` as an owned string, empty for an extension tab.
pub fn active_tab() -> String {
    active_builtin().unwrap_or_default().to_owned()
}

/// Gives focus back to the input (Esc, or a click outside the column).
pub fn blur() {
    FOCUSED.store(false, Ordering::Relaxed);
}

/// Gives the column focus (old Frank's `set_focus(.., ChatFocus::Panel)`): plain keys go to it.
pub fn focus() {
    FOCUSED.store(true, Ordering::Relaxed);
}

/// The wheel over the column: scrolls the tab the column shows by `rows` lines per wheel turn, the same
/// per-tab scroll PageDown moves, or moves the Agents selection one row. On the Home tab the QUEUE list scrolls
/// when the pointer is inside it and it overflows, otherwise the tree selection moves. On the Agents, Home and
/// classic's Inbox tabs an open lane view takes every turn except one over the tree beside it (on Home, its top
/// rows), so its padding and the strip row do not scroll the hidden tree. Says whether the column took the turn,
/// even when the scroll clamped at an end.
pub fn wheel(up: bool, column: u16, row: u16, rows: usize) -> bool {
    let at = ratatui::layout::Position::new(column, row);
    if let Some((tree, chat)) = ui::lane_detail::agents_split_regions() {
        if chat.contains(at) {
            ui::lane_detail::wheel(up, rows);
            return true;
        }
        // Home's top rows lie outside both halves but scroll its own list, so its turn goes on to the tab.
        let home = ui::strip::native_id_at(active()) == Some("home");
        return (home || tree.contains(at)) && ui::tabs::handle_wheel_rows(active(), up, Some(at), rows);
    }
    if ui::strip::native_id_at(active()).is_some_and(ui::lane_detail::hosted_by)
        && ui::lane_detail::is_open()
        && !ui::lane_detail::tree_covers(column, row)
    {
        ui::lane_detail::wheel(up, rows);
        return true;
    }
    ui::tabs::handle_wheel_rows(active(), up, Some(at), rows)
}

/// The rows a page key moves a cursor on the shown tab, from its last paint.
pub fn page_rows() -> usize {
    ui::tabs::page_rows(active())
}

/// The host names the Config page's cursor glyph, so the column can keep that row on screen, and
/// asks for that row again after a key that moves or re-asserts the cursor. It names the docked body's
/// more row too.
pub use ui::tabs::{follow_config_cursor, set_config_cursor, set_more_row};

/// Types `code` into the text field the shown tab has open: the Devices queue's filter line, the classic
/// Settings filter or edit, or the Roles edit or model picker, which takes characters and Backspace; Enter falls through to the column. The host asks before its own column keys and [`key`], so Space, digits, `w`, `]`
/// and `[` are text. False when no field is open or `code` is not one it takes.
pub fn text_field_key(code: crossterm::event::KeyCode) -> bool {
    use crossterm::event::KeyCode;
    if !matches!(code, KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Enter | KeyCode::Esc) {
        return false;
    }
    if ui::strip::builtin_id_at(active()) == Some("devices") {
        ui::tabs::devices::editing() && ui::tabs::devices::handle_key(code)
    } else if matches!(code, KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Esc) && ui::strip::builtin_id_at(active()) == Some("models") {
        // Characters and Backspace reach the Roles draft or picker; Esc closes it, while Enter falls through to the column.
        (ui::tabs::models_roles_view::editing() || ui::tabs::models_roles_view::picking())
            && ui::tabs::models_roles_view::handle_key(code)
    } else {
        // The Enter, Backspace, Esc and characters a field takes never page, so the page size is unused.
        ui::strip::native_id_at(active()) == Some("settings")
            && ui::tabs::settings::typing()
            && ui::tabs::settings::handle_key(code, 0)
    }
}

/// Old Frank's column keys: `]`/Tab next tab, `[`/BackTab previous, 1-9 jump, anything else to the
/// tab. Says whether the column took the key, as old Frank's `tabs::handle_key` did, so a caller
/// that routes arrows here can let an unhandled one fall through. On the Models tab's Roles view
/// Tab reaches the view, where it toggles provider focus; `]` still moves to the next tab.
pub fn key(code: crossterm::event::KeyCode) -> bool {
    use crossterm::event::KeyCode;
    let count = ui::strip::len();
    let active = active();
    let next = match code {
        KeyCode::Char(']') => (active + 1) % count,
        // Tab toggles provider focus in the Models tab's Roles view; every other tab and view takes it as next tab. Under redesign the Roles tab always draws that view.
        KeyCode::Tab if ui::strip::builtin_id_at(active) != Some("models")
            || !(ui::tabs::models_roles_view::roles_mode().load(Ordering::Relaxed) || ui::strip::is_redesign()) => (active + 1) % count,
        KeyCode::BackTab | KeyCode::Char('[') => (active + count - 1) % count,
        KeyCode::Char(c @ '1'..='9') => ((c as usize) - ('1' as usize)).min(count - 1),
        code => {
            // The Theme tab's own keys: the chat applies them, since the column has no look.
            if let KeyCode::Char(c @ ('t' | 'r')) = code
                && ui::strip::builtin_id_at(active) == Some("theme")
            {
                *THEME_KEY.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(c);
                return true;
            }
            let taken = ui::tabs::handle_key(active, code);
            ACTIVE.store(active, Ordering::Relaxed);
            return taken;
        }
    };
    ACTIVE.store(next, Ordering::Relaxed);
    true
}

