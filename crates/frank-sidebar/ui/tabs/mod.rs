use crate::panel_scroll::PanelScroll;
use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;

pub mod agent_subscribe;
pub mod ask_live;
pub mod agent_tree_view;
pub mod agent_roots;
pub mod agents;
mod agents_nav;
mod agent_colors;
mod agents_detail;
pub(crate) mod home;
pub mod devices;
pub mod meter_row;
pub mod extensions;
pub mod extensions_runtime;
pub mod hooks;
pub mod models;
pub mod role_layers;
pub mod models_roles_view;
mod models_roles_edit_table;
mod models_roles_order;
mod models_roles_overview;
pub mod proxy;
pub mod sessions;
pub mod session_source;
pub mod settings;
pub mod skills;
pub mod todos;
pub mod usage;
mod usage_balance;
pub mod usage_pie;
pub mod gates;
pub mod inbox;
pub mod irc;
pub mod providers;
pub mod queue;
pub mod units;
pub mod units_sections;
mod units_stage;
pub mod units_source;
mod units_devices;

/// Who draws a list. The merged Providers and Hooks lists inside Models, Extensions and Units are
/// read-only: no key reaches them there, so they draw no selection cursor.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Tab,
    Embedded,
}

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::thread::LocalKey;

thread_local! {
    static SCROLL: RefCell<HashMap<SlotKey, PanelScroll>> = RefCell::new(HashMap::new());
    static METRICS: RefCell<HashMap<SlotKey, (usize, u16)>> = RefCell::new(HashMap::new());
    /// One leaked `&'static str` per distinct tab label. `tab_label` returns
    /// the cached reference so a paint never allocates a new leaked string.
    static LEAKED_TITLES: RefCell<HashMap<String, &'static str>> = RefCell::new(HashMap::new());
    /// The glyph that starts the Config page's cursor row, as the host's theme names it.
    static CONFIG_CURSOR: RefCell<String> = const { RefCell::new(String::new()) };
    /// The `…{count} more` row of a docked Rows body and its style, as the host's theme names them.
    static MORE_ROW: RefCell<(String, Style)> = const { RefCell::new((String::new(), Style::new())) };
    /// The Config cursor's line and the body height at its last paint.
    static CONFIG_FOLLOWED: Cell<Option<(usize, u16)>> = const { Cell::new(None) };
    /// The Config tab's index and its cursor's line at its last paint.
    static CONFIG_PAINTED: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    /// The classic Sessions cursor's line and the body height at its last paint.
    static SESSIONS_FOLLOWED: Cell<Option<(usize, u16)>> = const { Cell::new(None) };
    /// The classic Roles cursor's line and the body height at its last paint.
    static ROLES_FOLLOWED: Cell<Option<(usize, u16)>> = const { Cell::new(None) };
    /// The classic Extensions cursor's line and the body height at its last paint.
    static EXTENSIONS_FOLLOWED: Cell<Option<(usize, u16)>> = const { Cell::new(None) };
    /// The tab whose cursor the last paint placed, and that cursor's body line.
    static CURSOR_LINE: Cell<Option<(SlotKey, usize)>> = const { Cell::new(None) };
}

/// What the scroll and metrics state belongs to: a built-in's label, or an extension's title and its place among
/// the extensions sharing that title, so a pin shifting the extension tail and a `Fleet` extension beside built-in
/// Fleet each keep their own offset.
type SlotKey = &'static str;

fn slot_key(active: usize) -> SlotKey {
    tab_label(active)
}

fn with_scroll<R>(key: SlotKey, f: impl FnOnce(&mut PanelScroll) -> R) -> R {
    SCROLL.with(|states| f(states.borrow_mut().entry(key).or_default()))
}
fn scroll_position(key: SlotKey) -> Option<(usize, u16)> {
    METRICS.with(|metrics| metrics.borrow().get(&key).copied())
}

fn paint_scrolled(
    frame: &mut Frame<'_>,
    area: Rect,
    key: SlotKey,
    selected: Option<usize>,
    paint: &mut dyn FnMut(&mut Frame<'_>, Rect),
) {
    let (total, viewport) = with_scroll(key, |state| {
        crate::ui::kit::render_scratch_scrolled(frame, area, state, selected, paint)
    });
    METRICS.with(|metrics| metrics.borrow_mut().insert(key, (total, viewport)));
}
fn render_one(
    frame: &mut Frame<'_>,
    area: Rect,
    key: SlotKey,
    selected: Option<usize>,
    paint: &mut dyn FnMut(&mut Frame<'_>, Rect),
) {
    paint_scrolled(frame, area, key, selected, paint);
}

fn paint_body_lines(frame: &mut Frame<'_>, area: Rect, body: &str) {
    let width = usize::from(area.width);
    let lines: Vec<ratatui::text::Line> = body
        .lines()
        .map(|line| ratatui::text::Line::from(crate::ui::kit::clip(line, width)))
        .collect();
    frame.render_widget(ratatui::widgets::Paragraph::new(lines), area);
}

fn paint_rules_rows(frame: &mut Frame<'_>, area: Rect, rows: &[String]) {
    let width = usize::from(area.width);
    let lines: Vec<ratatui::text::Line> = rows
        .iter()
        .map(|row| ratatui::text::Line::from(crate::ui::kit::clip(row, width)))
        .collect();
    frame.render_widget(ratatui::widgets::Paragraph::new(lines), area);
}

fn paint_tab(
    frame: &mut Frame<'_>,
    area: Rect,
    active: usize,
) {
    let Some(id) = super::strip::builtin_id_at(active) else {
        paint_body_lines(frame, area, &super::strip::extension_body(active));
        return;
    };
    match id {
        "sessions" => sessions::render(frame, area),
        "usage" => usage::render(frame, area),
        "devices" => devices::render_live(frame, area),
        "models" => models::render(frame, area),
        "providers" => providers::render(frame, area, Pane::Tab),
        "extensions" => extensions::render(frame, area),
        "settings" => settings::render(frame, area),
        "proxy" => proxy::render(frame, area),
        "todos" => todos::render(frame, area),
        "hooks" => hooks::render(frame, area, Pane::Tab),
        "gates" => gates::render(frame, area),
        "units" => units::render(frame, area),
        "irc" => irc::render(frame, area),
        "queue" => queue::render(frame, area),
        "rules" => super::strip::with_rules_rows(|rows| paint_rules_rows(frame, area, rows)),
        _ => paint_body_lines(frame, area, &super::strip::extension_body(active)),
    }
}

fn leaked_title(title: &str) -> &'static str {
    LEAKED_TITLES.with(|slot| {
        if let Some(cached) = slot.borrow().get(title).copied() {
            return cached;
        }
        let leaked: &'static str = Box::leak(title.to_owned().into_boxed_str());
        slot.borrow_mut().insert(title.to_owned(), leaked);
        leaked
    })
}

/// The key a tab's scroll offset and metrics live under. A built-in is its label. An extension slot is its title
/// and its place among the extensions that share that title, never its strip index: `add_tab` pins a built-in
/// before the extension tail and shifts every extension's index. The prefix keeps an extension titled like a
/// built-in off that built-in's scroll.
pub fn tab_label(active: usize) -> &'static str {
    let active = active.min(super::strip::len().saturating_sub(1));
    if super::strip::builtin_id_at(active).is_some() {
        return super::strip::with_label_at(active, leaked_title);
    }
    let title = super::strip::label_at(active);
    let same_title = (0..active)
        .filter(|index| super::strip::builtin_id_at(*index).is_none() && super::strip::label_at(*index) == title)
        .count();
    leaked_title(&format!("extension {same_title} {title}"))
}

/// Paints the host's `rows` for the Rows-face tab at `active` into `area`, from the tab's scroll offset and
/// clipped to `area`. The rows carry their final palette, so nothing here re-styles them. While rows remain below
/// and the host names a more row (`set_more_row`), the window's last row is that row, counting them.
pub(crate) fn paint_rows(frame: &mut Frame<'_>, area: Rect, active: usize, rows: &[ratatui::text::Line<'static>]) {
    let height = usize::from(area.height);
    // No rows is the host not having published this tab yet (a quiet dock after a tab move), not a list that
    // shrank to nothing: keep the offset and the metrics for the rows that follow, which clamp it.
    if rows.is_empty() {
        return;
    }
    let follow = config_follow_line(active, rows, area.height);
    let marks_more = height > 1 && MORE_ROW.with_borrow(|(template, _)| !template.is_empty());
    let offset = with_scroll(slot_key(active), |state| {
        match follow {
            Some(line) => {
                // A cursor on the first screen shows the top of the page, headers and all.
                if line < height {
                    state.offset = 0;
                }
                state.keep_visible(line, rows.len(), height);
                // The cursor never sits under the more row.
                if marks_more && line + 1 == state.offset + height && state.offset + height < rows.len() {
                    state.offset += 1;
                }
            }
            None => state.clamp(rows.len(), height),
        }
        state.offset
    });
    METRICS.with(|metrics| metrics.borrow_mut().insert(slot_key(active), (rows.len(), area.height)));
    let more = marks_more && offset.saturating_add(height) < rows.len();
    let end = rows.len().min(offset.saturating_add(height - usize::from(more)));
    // Each visible row renders in place: `Paragraph::new(&[Line])` clones every line each frame.
    for (row, line) in rows[offset.min(end)..end].iter().enumerate() {
        frame.render_widget(line, Rect { y: area.y + row as u16, height: 1, ..area });
    }
    if more {
        MORE_ROW.with_borrow(|(template, style)| {
            let text = template.replace("{count}", &(rows.len() - end).to_string());
            let line = ratatui::text::Line::styled(crate::ui::kit::clip(&text, usize::from(area.width)), *style);
            frame.render_widget(line, Rect { y: area.bottom() - 1, height: 1, ..area });
        });
    }
}

/// Names the row a Rows body ends in while rows remain below it, `{count}` being how many. An empty template
/// draws none.
pub fn set_more_row(template: &str, style: Style) {
    MORE_ROW.with_borrow_mut(|more| {
        if more.0 != template {
            template.clone_into(&mut more.0);
        }
        more.1 = style;
    });
}

/// Names the glyph the host draws before the Config page's cursor row.
pub fn set_config_cursor(glyph: &str) {
    CONFIG_CURSOR.with(|cursor| {
        let mut cursor = cursor.borrow_mut();
        if *cursor != glyph {
            glyph.clone_into(&mut cursor);
        }
    });
}

/// With `step` 0, makes the next paint follow the Config cursor, for a key that may leave its line where it
/// was. A nonzero `step` is a down (positive) or up (negative) key of that many rows on the last setting, past
/// which the page goes on: it scrolls the page and returns true, unless the cursor's painted line is off the
/// window on the other side (down) or the line is not above the window (up), when the key is the cursor's.
pub fn follow_config_cursor(step: isize) -> bool {
    if step == 0 {
        CONFIG_FOLLOWED.set(None);
        return false;
    }
    let Some((active, line)) = CONFIG_PAINTED.get() else { return false; };
    let Some((total, viewport)) = scroll_position(slot_key(active)) else { return false; };
    let viewport = usize::from(viewport);
    with_scroll(slot_key(active), |state| {
        let takes = if step > 0 { line < state.offset.saturating_add(viewport) } else { line < state.offset };
        if takes {
            state.scroll_by(step, total, viewport);
        }
        takes
    })
}

/// The Config page's cursor line, when it or the body height changed since the last paint, so a
/// wheel scroll away from the cursor is not pulled back (`todos::follow_line`'s rule).
fn config_follow_line(active: usize, rows: &[ratatui::text::Line<'static>], height: u16) -> Option<usize> {
    if super::strip::builtin_id_at(active) != Some("settings") {
        return None;
    }
    let line = CONFIG_CURSOR.with(|cursor| {
        let cursor = cursor.borrow();
        if cursor.is_empty() {
            return None;
        }
        rows.iter().position(|row| row.spans.first().is_some_and(|span| span.content == cursor.as_str()))
    });
    CONFIG_PAINTED.set(line.map(|line| (active, line)));
    let line = line?;
    let now = Some((line, height));
    (CONFIG_FOLLOWED.replace(now) != now).then_some(line)
}

/// The rows a page key moves a cursor on the tab at `active`: its painted body height less one.
pub fn page_rows(active: usize) -> usize {
    scroll_position(slot_key(active)).map_or(1, |(_, height)| usize::from(height).saturating_sub(1).max(1))
}

/// The line to keep in view for a cursor on `line`, when that or the body height changed since the last
/// paint, so a wheel scroll away from the cursor is not pulled back. A cursor on the first screen shows the
/// top of the page, headers and all.
fn follow_cursor(followed: &'static LocalKey<Cell<Option<(usize, u16)>>>, line: usize, height: u16) -> Option<usize> {
    let now = Some((line, height));
    (followed.replace(now) != now).then_some(if line + 1 < usize::from(height) { 0 } else { line })
}

/// A page names its cursor's body line as it is painted, for `reveal_hidden_cursor`.
fn note_cursor_line(line: usize) {
    CURSOR_LINE.set(Some((slot_key(crate::active()), line)));
}

/// Whether the shown page has scrolled its cursor's row off screen; if so, scrolls it back. A page asks before a
/// key that opens or changes that row, and on true spends the key on the scroll alone. It reads the live scroll,
/// so it holds between a wheel turn and the next paint.
fn reveal_hidden_cursor() -> bool {
    let Some((key, line)) = CURSOR_LINE.get() else { return false; };
    if key != slot_key(crate::active()) {
        return false;
    }
    let Some((total, viewport)) = scroll_position(key) else { return false; };
    let viewport = usize::from(viewport);
    with_scroll(key, |state| {
        if line >= state.offset && line < state.offset.saturating_add(viewport) {
            return false;
        }
        // A cursor on the first screen shows the top of the page, headers and all.
        if line < viewport {
            state.offset = 0;
        }
        state.keep_visible(line, total, viewport);
        true
    })
}

/// Whether the classic Models tab shows its Roles list: no picker, draft or provider list takes the arrows.
fn roles_list_shown() -> bool {
    if super::strip::is_redesign() || !models_roles_view::roles_mode().load(Ordering::Relaxed) {
        return false;
    }
    let edit = models_roles_view::edit_state();
    !edit.editing && edit.picker.is_none() && edit.provider.is_none()
}

/// The classic Roles cursor's line to follow. An open picker or edit keeps its cursor's line for
/// `reveal_hidden_cursor`, but the scroll does not follow it.
fn roles_follow_line(width: u16, height: u16) -> Option<usize> {
    let roles = !super::strip::is_redesign() && models_roles_view::roles_mode().load(Ordering::Relaxed);
    let line = if roles { models_roles_view::cursor_line(usize::from(width)) } else { None };
    if let Some(line) = line {
        note_cursor_line(line);
    }
    if !roles_list_shown() {
        // The model list, a picker or an edit may have moved the shared scroll, so follow again on return.
        ROLES_FOLLOWED.set(None);
        return None;
    }
    follow_cursor(&ROLES_FOLLOWED, line?, height)
}

/// Moves the classic Roles cursor by a page key, one arrow at a time until it stops at an end.
fn page_roles(key: KeyCode, page: usize) -> bool {
    let (arrow, steps) = match key {
        KeyCode::PageUp => (KeyCode::Up, page),
        KeyCode::PageDown => (KeyCode::Down, page),
        KeyCode::Home => (KeyCode::Up, usize::MAX),
        _ => (KeyCode::Down, usize::MAX),
    };
    for _ in 0..steps {
        let at = models_roles_view::panel_selected();
        models::handle_key(arrow);
        if models_roles_view::panel_selected() == at {
            break;
        }
    }
    true
}

/// The body line the panel scroll keeps in view for the static tab at `active`, given the panel's
/// `area`. Extension tabs, whatever their titles, have none.
fn selected_row(active: usize, area: Rect) -> Option<usize> {
    let height = area.height;
    match super::strip::builtin_id_at(active) {
        Some("sessions") => {
            let line = sessions::cursor_line(area.width, height)?;
            note_cursor_line(line);
            follow_cursor(&SESSIONS_FOLLOWED, line, height)
        }
        Some("extensions") => {
            // The last paint decides whether the panel scrolled, and then the body is painted two columns narrower.
            let overflowed = scroll_position(slot_key(active)).is_some_and(|(total, viewport)| total > usize::from(viewport));
            let line = extensions::cursor_line(area.width, overflowed)?;
            note_cursor_line(line);
            follow_cursor(&EXTENSIONS_FOLLOWED, line, height)
        }
        Some("models") => roles_follow_line(area.width, height),
        Some("todos") => todos::follow_line(height),
        Some("settings") => settings::follow_line(height),
        _ => None,
    }
}
pub fn render(frame: &mut Frame<'_>, area: Rect, active: usize) {
    // An extension tab titled like a built-in must not take that body.
    let builtin = super::strip::builtin_id_at(active);
    if area.width == 0 || area.height == 0 { return; }
    // Only the page painted now has a cursor to reveal.
    CURSOR_LINE.set(None);
    // A covered redesign tab takes the redesign seam first: strip row 0, rule row 1, body from row 2.
    if super::strip::is_redesign()
        && let Some(id) = builtin
        && crate::ui::redesign::covers(id)
    {
        crate::ui::redesign::paint(frame, area, id, active);
        return;
    }
    if builtin == Some("agents") {
        super::lane_detail::draw_agents(frame, area, agents::render);
        return;
    }
    if builtin == Some("home") {
        home::render(frame, area, active);
        return;
    }
    if builtin == Some("inbox") {
        // The tab fits its own rows and cursor window; the generic scroll path would measure its divider and footer as content.
        inbox::render(frame, area);
        return;
    }
    let area = if builtin == Some("irc") { irc::paint_hint(frame, area) } else { area };
    let mut paint = |frame: &mut Frame<'_>, rect| paint_tab(frame, rect, active);
    render_one(frame, area, slot_key(active), selected_row(active, area), &mut paint);
}

/// Render the selected tab body on the live path.
pub fn render_live(frame: &mut Frame<'_>, area: Rect, active: usize) {
    if area.width == 0 || area.height == 0 { return; }
    // A device table that fails to load takes the place of the tab body.
    if let Err(reason) = crate::gate_devices::gate_devices() {
        frame.render_widget(ratatui::widgets::Paragraph::new(reason), area);
        return;
    }
    render(frame, area, active);
}

/// Whether the active tab is the docked redesign Usage body. The redesign seam paints it and keeps its scroll state in
/// `redesign::usage`, so the keys and wheel turns that scroll it go there, not to the shared panel scroll.
fn redesign_usage(active: usize) -> bool {
    super::strip::is_redesign()
        && super::strip::builtin_id_at(active) == Some("usage")
        && crate::ui::redesign::covers("usage")
}

/// Give the active tab first chance to consume a key, then scroll when it does not.
pub fn handle_key(active: usize, key: KeyCode) -> bool {
    // An extension tab titled like a built-in must not take that body.
    let builtin = super::strip::native_id_at(active).unwrap_or("");
    let roles_mode = models_roles_view::roles_mode().load(Ordering::Relaxed);
    let consumed = match builtin {
        "agents" => agents::handle_key(key),
        "home" => home::handle_key(key),
        "sessions" => sessions::handle_key(key, page_rows(active)),
        "usage" => usage::handle_key(key),
        // Providers' add and fetch forms take every key while open, so they run before the Models keys.
        "models" if providers::editing() => providers::handle_key(key),
        // With the Fallbacks field focused the arrows walk the chain, so a page key stays a scroll.
        "models" if matches!(key, KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End)
            && roles_list_shown()
            && models_roles_view::edit_state().field != "Fallbacks" => page_roles(key, page_rows(active)),
        "models" => models::handle_key(key),
        "extensions" => extensions::handle_key(key, page_rows(active)),
        "providers" => providers::handle_key(key),
        "settings" => settings::handle_key(key, page_rows(active)),
        "proxy" => proxy::handle_key(key),
        // The footer's `alt+j/k scroll`: a step moves the cursor and the list one row together, so the cursor
        // keeps its row while the list passes under it, the scroll the wheel turns.
        "todos" => match key {
            KeyCode::Char('j') | KeyCode::Down => {
                let moved = todos::handle_key(key);
                handle_wheel_rows(active, false, None, 1);
                moved
            }
            KeyCode::Char('k') | KeyCode::Up => {
                let moved = todos::handle_key(key);
                handle_wheel_rows(active, true, None, 1);
                moved
            }
            _ => todos::handle_key(key),
        },
        "hooks" => hooks::handle_key(key),
        "devices" => devices::handle_key(key),
        "gates" => gates::handle_key(key),
        "units" => gates::handle_key(key),
        "inbox" => inbox::key(key),
        // IRC's one key; the rest fall through to the shared list scroll.
        "irc" if key == KeyCode::Enter => {
            with_scroll(slot_key(active), |state| state.offset = irc::toggle(state.offset));
            true
        }
        _ => false,
    };
    // The Roles list and the model list share one scroll, so a switch starts the other one at its top.
    if models_roles_view::roles_mode().load(Ordering::Relaxed) != roles_mode {
        SCROLL.with_borrow_mut(|slots| slots.remove(&slot_key(active)));
        ROLES_FOLLOWED.set(None);
    }
    // A cursor key at an end moves nothing, yet after a wheel scroll it brings the cursor back.
    if consumed && matches!(key, KeyCode::Char('j' | 'k') | KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End) {
        match builtin {
            "sessions" => SESSIONS_FOLLOWED.set(None),
            "models" => ROLES_FOLLOWED.set(None),
            "extensions" => EXTENSIONS_FOLLOWED.set(None),
            _ => {}
        }
    }
    if consumed {
        return true;
    }
    if redesign_usage(active) {
        return crate::ui::redesign::usage::key(key);
    }
    let Some((total, viewport)) = scroll_position(slot_key(active)) else { return false; };
    with_scroll(slot_key(active), |state| state.apply_key(key, total, viewport as usize))
}

/// Scroll the active panel by `rows` per wheel turn. Agents moves its own selection once per turn instead; Home
/// scrolls its QUEUE list when `at` is inside the list's painted rect and it overflows, else moves the tree.
pub fn handle_wheel_rows(active: usize, up: bool, at: Option<Position>, rows: usize) -> bool {
    let builtin = super::strip::native_id_at(active);
    if builtin == Some("agents") {
        return agents::handle_wheel(up);
    }
    if builtin == Some("home") {
        return home::handle_wheel(up, at, rows);
    }
    if builtin == Some("inbox") {
        return inbox::wheel(up, rows);
    }
    if redesign_usage(active) {
        crate::ui::redesign::usage::wheel(up, rows);
        return true;
    }
    let Some((total, viewport)) = scroll_position(slot_key(active)) else { return false; };
    let delta = isize::try_from(rows).unwrap_or(isize::MAX);
    let delta = if up { -delta } else { delta };
    with_scroll(slot_key(active), |state| state.scroll_by(delta, total, viewport as usize));
    true
}

