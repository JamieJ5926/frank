//! `frank_chat --tab <Name>` runs one built-in tab full-screen with the built-in
//! render and key code.

use std::io;
use std::time::{Duration, Instant};

use anyhow::Context;
use crossterm::event::{self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use crossterm::execute;
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use crate::panel_scroll::PanelScroll;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Position, Rect};
use ratatui::Terminal;
use ratatui::widgets::Clear;

use crate::ui::redesign::help::{self, KeysGoTo};
use crate::ui::{kit, lane_detail, redesign, strip, tab_gate, tabs};

/// How long the loops below wait for an event before they redraw while nothing happens. A shown clock or a
/// row the feed or a worker changed is at most this old on an idle screen.
const IDLE_WAIT: Duration = Duration::from_secs(1);
/// The wait for `ACTIVE_FOR` after the start or an event, so what a load or a key starts shows promptly.
const ACTIVE_WAIT: Duration = Duration::from_millis(250);
const ACTIVE_FOR: Duration = Duration::from_secs(2);

/// The wait before the next redraw when the last event, or the start, was at `last_event`.
fn redraw_wait(last_event: Instant) -> Duration {
    if last_event.elapsed() < ACTIVE_FOR { ACTIVE_WAIT } else { IDLE_WAIT }
}

/// Index of `name` in the tab strip (static tabs first, then loaded extensions), matched case-insensitively.
pub fn tab_index(name: &str) -> Option<usize> {
    strip::add_tab(name)
}

/// Run tab `active` until `q` or Ctrl-C. Keys and the mouse wheel go to the same
/// handlers the panel strip uses. The redesign adds a footer row and the `?` key page, which takes the keys and the
/// wheel while it is open. A reply to an Inbox question goes to `answer` and an opened item's body is asked of
/// `load`, as in `run_column`. `rows` takes the tab body's area and gives
/// the lines a Rows-face tab paints, and the panel asks it on every frame because that call is also what picks up a
/// `panel.design` change; a line list is painted only when such a tab is active, and under the designs these hosts
/// map the only Rows-face tab is the Agents tab. `host_key` is offered the redesign Config tab's plain keys before `q`,
/// `?` and the column, and says whether it took one; an open filter or edit there takes them all. `host_paste` takes
/// a paste while a Config filter or edit is open, and only then is bracketed paste on: every other text field here
/// reads a paste as typed keys.
pub fn run(active: usize, wheel_rows: usize, answer: &dyn Fn(String, String), load: &dyn Fn(String), rows: &mut dyn FnMut(Rect) -> Vec<ratatui::text::Line<'static>>, host_key: &mut dyn FnMut(KeyCode) -> bool, host_paste: &dyn Fn(&str)) -> anyhow::Result<()> {
    tab_gate::set_visible(strip::builtin_label_at(active));
    // The reply box is open only on the shown tab, which it reads from the strip's active index.
    crate::show_index(active);
    tabs::irc::set_standalone();
    terminal::enable_raw_mode().context("enable terminal raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture).context("enter alternate screen")?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout)).context("create tab terminal")?;
    terminal.hide_cursor()?;
    // The open key page's scroll, `None` while it is closed, and the line count and rows its last paint had.
    let mut page: Option<PanelScroll> = None;
    let mut page_size = (0, 0);
    // The scroll of a redesign body that cuts its rows at the window, and its size while it can scroll.
    let mut body_scroll = PanelScroll::default();
    let mut body_size: Option<(usize, u16)> = None;
    let mut bracketed = false;
    let mut last_event = Instant::now();
    let result = (|| -> anyhow::Result<()> {
        loop {
            terminal.draw(|frame| {
                let area = frame.area();
                // The redesign's last row is the key footer, so the tab gets the rows above it. The footer is read
                // before `rows`, which needs the body the footer leaves: a design change `rows` picks up shows its
                // footer on the next frame.
                let footer = u16::from(crate::is_redesign() && area.height > 3);
                let tab_area = Rect { height: area.height - footer, ..area };
                // Asked every frame and before the face is chosen: this call is what re-reads `panel.design`
                // and republishes the column's order, so the frame that sees another design draws its face.
                let lines = rows(crate::panel_body_area(tab_area));
                let is_redesign = crate::is_redesign();
                if !is_redesign {
                    page = None;
                }
                // The column's own render, as `run_column` uses: the strip, the tab body and, in the classic design,
                // the shared footer row on every non-Rows tab. A `Rows` tab paints nothing native here: its body is
                // the host's lines, painted after the recolour.
                let rows_body = crate::ui::column::render_live(frame, tab_area, active);
                let id = strip::builtin_id_at(active).unwrap_or("");
                let body = redesign::body_area(tab_area);
                // A device table that fails to load has its error in the body's place, which stays.
                body_size = (is_redesign && body_scrolls(id) && crate::gate_devices::gate_devices().is_ok()).then(|| {
                    frame.render_widget(Clear, body);
                    kit::render_scratch_scrolled(frame, body, &mut body_scroll, None, &mut |frame, area| {
                        redesign::paint_body(frame, area, id);
                    })
                });
                if let Some(scroll) = &mut page {
                    // Over the tab body, which keeps its own place.
                    page_size = help::paint_page(frame.buffer_mut(), body, id, scroll);
                }
                if footer > 0 {
                    let row = Rect { y: tab_area.bottom(), height: footer, ..area };
                    let keys = if page.is_some() {
                        KeysGoTo::Page
                    } else if takes_text(&KeyEvent::from(KeyCode::Char('q'))) || config_typing(active, host_key) {
                        KeysGoTo::Text
                    } else {
                        KeysGoTo::Tab
                    };
                    help::paint_footer(frame.buffer_mut(), row, id, keys);
                }
                crate::recolour(frame.buffer_mut(), area);
                if let Some(body) = rows_body.filter(|_| page.is_none()) {
                    tabs::paint_rows(frame, body.intersection(area), active, &lines);
                }
            })?;
            // The paint asked for it; the answer is drawn by a later turn of this loop.
            if let Some(item) = crate::inbox_take_body_request() {
                load(item);
            }
            // Without the bracket a pasted newline arrives as Enter and saves the open edit.
            if config_field_open(active, host_key) != bracketed {
                bracketed = !bracketed;
                let set = if bracketed {
                    execute!(terminal.backend_mut(), EnableBracketedPaste)
                } else {
                    execute!(terminal.backend_mut(), DisableBracketedPaste)
                };
                set.context("set bracketed paste")?;
            }
            if !event::poll(redraw_wait(last_event))? {
                continue;
            }
            let event = event::read()?;
            last_event = Instant::now();
            match event {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                        break;
                    }
                    // The open key page takes every key, so none reaches the tab it covers.
                    if let Some(scroll) = &mut page {
                        match key.code {
                            KeyCode::Char('q') => break,
                            KeyCode::Char('?') | KeyCode::Esc => page = None,
                            code => {
                                scroll.apply_key(code, page_size.0, page_size.1);
                            }
                        }
                        continue;
                    }
                    // A tab taking text gets the plain keys before `q` and `?` do.
                    if takes_text(&key) {
                        if reply_takes(&key) {
                            type_into_reply(key.code, answer);
                        } else {
                            tabs::handle_key(active, key.code);
                        }
                        continue;
                    }
                    // Before `q` and `?`, which an open Config filter or edit takes as text.
                    if config_key(&key, active) && host_key(key.code) {
                        continue;
                    }
                    // an earlier issue: `q` quits the one-tab process; the verbatim lift keys it to the tab.
                    if key.code == KeyCode::Char('q') {
                        break;
                    }
                    if key.code == KeyCode::Char('?') && crate::is_redesign() {
                        page = Some(PanelScroll::default());
                        continue;
                    }
                    if let Some((total, viewport)) = body_size
                        && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End)
                    {
                        body_scroll.apply_key(key.code, total, usize::from(viewport));
                        continue;
                    }
                    // Work scrolls itself, so its Home and End are a wheel turn past every row: to the first or
                    // last row, and from the last row End goes on to the page's end.
                    if matches!(key.code, KeyCode::Home | KeyCode::End)
                        && crate::is_redesign()
                        && strip::builtin_id_at(active) == Some("inbox")
                    {
                        tabs::handle_wheel_rows(active, key.code == KeyCode::Home, None, usize::MAX);
                        continue;
                    }
                    // `tabs::handle_key` takes a bare KeyCode, so the chat's alt+s chord is matched here.
                    if key.code == KeyCode::Char('s')
                        && key.modifiers.contains(KeyModifiers::ALT)
                        && strip::builtin_id_at(active) == Some("agents")
                    {
                        tabs::agents::toggle_agents_active_only();
                    } else {
                        tabs::handle_key(active, key.code);
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    // The redesign Sessions and Roles bodies follow their cursor, so as docked a turn moves it:
                    // arrows, which a picker or an editor never takes as text.
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                        if page.is_none()
                            && crate::is_redesign()
                            && matches!(strip::builtin_id_at(active), Some("sessions" | "models")) =>
                    {
                        let arrow = if mouse.kind == MouseEventKind::ScrollUp { KeyCode::Up } else { KeyCode::Down };
                        for _ in 0..wheel_rows {
                            tabs::handle_key(active, arrow);
                        }
                    }
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if page.is_some() || body_size.is_some() => {
                        let rows = isize::try_from(wheel_rows).unwrap_or(isize::MAX);
                        let delta = if mouse.kind == MouseEventKind::ScrollUp { -rows } else { rows };
                        if let Some(scroll) = &mut page {
                            scroll.scroll_by(delta, page_size.0, page_size.1);
                        } else if let Some((total, viewport)) = body_size {
                            body_scroll.scroll_by(delta, total, usize::from(viewport));
                        }
                    }
                    MouseEventKind::ScrollUp => {
                        tabs::handle_wheel_rows(active, true, Some(Position::new(mouse.column, mouse.row)), wheel_rows);
                    }
                    MouseEventKind::ScrollDown => {
                        tabs::handle_wheel_rows(active, false, Some(Position::new(mouse.column, mouse.row)), wheel_rows);
                    }
                    // A press on the Agents tree folds a caret row or opens a lane, as the docked column's click does.
                    MouseEventKind::Down(MouseButton::Left) if page.is_none() && strip::native_id_at(active) == Some("agents") => {
                        if let Some(lane) = tabs::agents::click_row(mouse.column, mouse.row) {
                            lane_detail::open(&lane);
                        }
                    }
                    _ => {}
                },
                Event::Paste(text) if config_field_open(active, host_key) => host_paste(&text),
                _ => {}
            }
        }
        Ok(())
    })();
    let _ = terminal.show_cursor();
    let _ = execute!(terminal.backend_mut(), DisableBracketedPaste, DisableMouseCapture, LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
    result
}

/// Whether `key` is a plain key on the redesign Config tab, which the host may take. Shift counts as plain on a
/// typed character, and on BackTab, which an open edit must keep from changing the tab.
fn config_key(key: &KeyEvent, active: usize) -> bool {
    let plain = key.modifiers.is_empty()
        || key.modifiers == KeyModifiers::SHIFT && matches!(key.code, KeyCode::Char(_) | KeyCode::BackTab);
    plain && strip::is_redesign() && strip::builtin_id_at(active) == Some("settings")
}

/// Whether the host has a filter or an edit open on the redesign Config tab: only then does it take `Null`, a key
/// it binds to nothing.
fn config_typing(active: usize, host_key: &mut dyn FnMut(KeyCode) -> bool) -> bool {
    config_key(&KeyEvent::from(KeyCode::Null), active) && host_key(KeyCode::Null)
}

/// Whether a Config filter or edit is open on tab `active`, in either design.
fn config_field_open(active: usize, host_key: &mut dyn FnMut(KeyCode) -> bool) -> bool {
    config_typing(active, host_key)
        || !lane_detail::is_open() && strip::native_id_at(active) == Some("settings") && tabs::settings::typing()
}

/// Whether the redesign tab `id` leaves its scrolling to `run`: its body cuts its rows at the window.
/// Work is not one: it scrolls with its cursor, and its keys skip a row only its own scroll has hidden.
fn body_scrolls(id: &str) -> bool {
    id == "devices"
}

/// Whether the standalone tab is taking text, so `key` is typed into it rather than quitting or opening the key page.
fn takes_text(key: &KeyEvent) -> bool {
    reply_takes(key) || field_takes(key) || roles_takes(key)
}

/// Whether the Roles tab takes `key`: a plain key while one of its text states is open. Another Roles text state is
/// one more condition beside `editing()` and `picking()`.
fn roles_takes(key: &KeyEvent) -> bool {
    strip::builtin_id_at(crate::active()) == Some("models")
        && (tabs::models_roles_view::editing() || tabs::models_roles_view::picking())
        && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

/// Whether the open reply box takes `key`: a plain key while the box is open on the Inbox tab and no lane view covers it.
fn reply_takes(key: &KeyEvent) -> bool {
    !lane_detail::is_open()
        && crate::inbox_reply_open()
        && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

/// Hands `key` to the open lane view and says whether it stops there. Esc closes the view when the view binds no
/// use for it, any other plain key is swallowed, and an unbound Ctrl, Alt or Super chord goes on to the column.
fn lane_view_takes(key: &KeyEvent) -> bool {
    if !lane_detail::is_open() {
        return false;
    }
    if lane_detail::agents_tree_focused() {
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            lane_detail::close();
            return true;
        }
        return false;
    }
    if lane_detail::key(key) {
        return true;
    }
    if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
        return false;
    }
    // Escape in the chat half of Home's split goes to the list first, so the chat stays open.
    if key.code == KeyCode::Esc && lane_detail::focus_agents_list_from_chat() {
        return true;
    }
    if key.code == KeyCode::Esc {
        lane_detail::close();
    }
    true
}

/// Whether an open text field takes `key`: a plain key while the Devices queue's filter is being typed, or the
/// classic Settings filter or edit is open.
fn field_takes(key: &KeyEvent) -> bool {
    !lane_detail::is_open()
        && (strip::builtin_id_at(crate::active()) == Some("devices") && tabs::devices::editing()
            || strip::native_id_at(crate::active()) == Some("settings") && tabs::settings::typing())
        && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

/// Types `code` into the open reply box. Enter gives the item and its text to `answer`, the caller's send to the daemon.
fn type_into_reply(code: KeyCode, answer: &dyn Fn(String, String)) {
    if let Some((item, text)) = crate::inbox_reply_key(code) {
        answer(item, text);
    }
}

/// A digit in the open Inbox reading view answers the option drawn at that position, through `answer`, the same call the
/// docked column makes. A multi-select question ticks the option instead. A digit for an option that is not drawn opens
/// the item, which the view already shows, and is taken; a digit with no option at its position is not taken, so it
/// switches tabs. Says whether it took the digit.
fn reading_digit(digit: char, answer: &dyn Fn(String, String)) -> bool {
    let Some(number) = digit.to_digit(10).and_then(|number| usize::try_from(number).ok()) else {
        return false;
    };
    let Some((item, labels)) = crate::inbox_answer_target() else {
        return false;
    };
    let Some(label) = number.checked_sub(1).and_then(|at| labels.get(at)) else {
        return false;
    };
    let Some(label) = label else {
        crate::inbox_open_item(&item);
        return true;
    };
    if !crate::inbox_tick_digit(number) {
        answer(item, label.clone());
    }
    true
}

/// Runs the whole strip full-screen until `q` or Ctrl-C (`frank panel`): the column `render_live`
/// paints, keyed and clicked as the panel is. Nothing here steers a lane. The redesign Config tab's plain keys go
/// to `host_key` first, the only key path here that writes a setting. A reply to an Inbox question goes to
/// `answer`, the caller's send to the daemon. `load` starts the caller's read of an opened item's whole body without waiting for it. `edit` runs the external editor on the
/// lane view's draft while the loop has handed the terminal over. `host_paste` takes a paste while a Config filter or edit is
/// open; `split_key` applies the host's configured Agents split and pane-focus actions, on the Agents and Home tabs, before either pane handles the key.
pub fn run_column(wheel_rows: usize, answer: &dyn Fn(String, String), load: &dyn Fn(String), edit: &dyn Fn(&str) -> Result<String, String>, rows: &mut dyn FnMut(Rect) -> Vec<ratatui::text::Line<'static>>, host_key: &mut dyn FnMut(KeyCode) -> bool, host_paste: &dyn Fn(&str), split_key: &mut dyn FnMut(&KeyEvent) -> bool) -> anyhow::Result<()> {
    tabs::irc::set_standalone();
    lane_detail::set_standalone();
    let mut stdout = io::stdout();
    enter_column(&mut stdout)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout)).context("create panel terminal")?;
    terminal.hide_cursor()?;
    let mut area = Rect::default();
    let mut last_event = Instant::now();
    let result = (|| -> anyhow::Result<()> {
        loop {
            terminal.draw(|frame| {
                area = frame.area();
                tab_gate::set_visible(strip::builtin_label_at(crate::active()));
                crate::close_off_tab(strip::builtin_id_at(crate::active()).unwrap_or(""));
                lane_detail::tick();
                // A Rows face draws the host's lines and no native body, so the lane detail it covers is not on
                // screen: close it here rather than take keys for a box nobody can see.
                if strip::face_at(crate::active()) == Some(strip::ColumnFace::Rows) {
                    lane_detail::close();
                }
                // Asked every frame and before the face is chosen: this call is what re-reads `panel.design`
                // and republishes the column's order, so the frame that sees another design draws its face.
                let lines = rows(crate::panel_body_area(area));
                let rows_area = crate::ui::column::render_live(frame, area, crate::active());
                crate::recolour(frame.buffer_mut(), area);
                if let Some(body) = rows_area {
                    tabs::paint_rows(frame, body.intersection(area), crate::active(), &lines);
                }
            })?;
            if let Some(item) = crate::inbox_take_body_request() {
                load(item);
            }
            if !event::poll(lane_detail::frame_wait().unwrap_or_else(|| redraw_wait(last_event)))? {
                continue;
            }
            // Asked before the event is routed, not only in the draw: an edit made since the last frame
            // republishes the column here, so a key the typist sends for the face on screen cannot land in
            // a lane detail a rows face has just covered.
            let _ = rows(crate::panel_body_area(area));
            if strip::face_at(crate::active()) == Some(strip::ColumnFace::Rows) {
                lane_detail::close();
            }
            let event = event::read()?;
            last_event = Instant::now();
            match event {
                Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
                    // The open reply box takes every plain key before `q`, the tab keys and the digits do.
                    code if reply_takes(&key) => type_into_reply(code, answer),
                    // The Config page's own keys. An open filter or edit there takes `q`, the tab keys and the digits too.
                    code if config_key(&key, crate::active()) && host_key(code) => {}
                    // An open text field takes every plain key before `q`, the tab keys and the digits do.
                    code if field_takes(&key) => {
                        tabs::handle_key(crate::active(), code);
                    }
                    _ if lane_detail::agents_split_tab() && split_key(&key) => {}
                    KeyCode::Char('q') if !lane_detail::is_open() => break,
                    _ if lane_view_takes(&key) => {
                        if let Some(draft) = lane_detail::take_edit() {
                            edit_in_editor(&mut terminal, &draft, edit)?;
                        }
                    }
                    // The lane detail is a native body's: a Rows face has none on screen to open or tile.
                    KeyCode::Char('t')
                        if strip::native_id_at(crate::active()) == Some("agents")
                            && !key.modifiers.intersects(
                                KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                            ) =>
                    {
                        if let Some(lane) = tabs::agents::selected_agent_lane() {
                            lane_detail::tile(&lane);
                        }
                    }
                    KeyCode::Enter if strip::native_id_at(crate::active()) == Some("agents") => {
                        match tabs::agents::selected_agent_lane() {
                            Some(lane) => lane_detail::open(&lane),
                            // A batch or a heading names no lane: the tab folds or opens it, as docked.
                            None => {
                                tabs::handle_key(crate::active(), KeyCode::Enter);
                            }
                        }
                    }
                    KeyCode::Enter if matches!(strip::builtin_id_at(crate::active()), Some("inbox" | "home" | "irc" | "extensions")) => {
                        tabs::handle_key(crate::active(), KeyCode::Enter);
                    }
                    KeyCode::Char('s')
                        if key.modifiers.contains(KeyModifiers::ALT)
                            && strip::builtin_id_at(crate::active()) == Some("agents") =>
                    {
                        tabs::agents::toggle_agents_active_only();
                    }
                    KeyCode::Esc if crate::inbox_reading_view() => {
                        crate::key(key.code);
                    }
                    // In an open Inbox reading view a digit answers the option drawn at its position, as the docked column does.
                    // With Control, Alt or Super held a digit is not an answer, as the docked column ignores those keys.
                    KeyCode::Char(digit @ '1'..='9')
                        if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
                            && crate::inbox_reading_view()
                            && reading_digit(digit, answer) =>
                    {}
                    KeyCode::Char(']' | '[' | '1'..='9') | KeyCode::Tab | KeyCode::BackTab => {
                        crate::key(key.code);
                    }
                    // A visible tree receives its other plain bindings; an unhandled chat chord cannot reach it.
                    KeyCode::Char('h' | 'l' | 'e' | ' ')
                        if lane_detail::agents_tree_focused()
                            && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
                    {
                        tabs::handle_key(crate::active(), key.code);
                    }
                    // An unbound chord from an open lane view must not move the cursor of the list the view covers.
                    KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::PageUp
                    | KeyCode::PageDown
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Char('/')
                    | KeyCode::Char('j')
                    | KeyCode::Char('k')
                        if !lane_detail::is_open() || lane_detail::agents_tree_focused() =>
                    {
                        tabs::handle_key(crate::active(), key.code);
                    }
                    // Home's `s` (split), `g`/`G` (first and last row) and `J`/`K` (scroll the QUEUE) reach Home's handler, as `frank --tab` sends them.
                    KeyCode::Char('s' | 'g' | 'G' | 'J' | 'K')
                        if strip::builtin_id_at(crate::active()) == Some("home")
                            && !key.modifiers.intersects(
                                KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                            ) =>
                    {
                        tabs::handle_key(crate::active(), key.code);
                    }
                    KeyCode::Char('r')
                        if strip::builtin_id_at(crate::active()) == Some("inbox")
                            && !key.modifiers.intersects(
                                KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                            ) =>
                    {
                        tabs::handle_key(crate::active(), key.code);
                    }
                    KeyCode::Char('r' | 'f')
                        if strip::builtin_id_at(crate::active()) == Some("devices")
                            && !key.modifiers.intersects(
                                KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                            ) =>
                    {
                        tabs::handle_key(crate::active(), key.code);
                    }
                    KeyCode::Char('n' | 'r')
                        if strip::builtin_id_at(crate::active()) == Some("usage")
                            && !key.modifiers.intersects(
                                KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                            ) =>
                    {
                        tabs::handle_key(crate::active(), key.code);
                    }
                    KeyCode::Char('g' | 'w')
                        if strip::builtin_id_at(crate::active()) == Some("usage")
                            && strip::is_redesign()
                            && !key.modifiers.intersects(
                                KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                            ) =>
                    {
                        tabs::handle_key(crate::active(), key.code);
                    }
                    // The Agents hint row's `z` (fold settled) and `a` (lift active).
                    KeyCode::Char('z' | 'a')
                        if strip::native_id_at(crate::active()) == Some("agents")
                            && !key.modifiers.intersects(
                                KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                            ) =>
                    {
                        tabs::handle_key(crate::active(), key.code);
                    }
                    _ => {}
                },
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::ScrollUp => {
                        crate::wheel(true, mouse.column, mouse.row, wheel_rows);
                    }
                    MouseEventKind::ScrollDown => {
                        crate::wheel(false, mouse.column, mouse.row, wheel_rows);
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        // The column's click folds or opens the Agents and Home tree row under the pointer.
                        crate::click(area, &mouse);
                    }
                    MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) => {
                        crate::drag(&mouse);
                    }
                    _ => {}
                },
                Event::Paste(text) if config_field_open(crate::active(), host_key) => host_paste(&text),
                // A paste belongs only to the focused composer, not the Agents tree.
                Event::Paste(text) if !lane_detail::agents_tree_focused() => lane_detail::paste(&text),
                // A resize needs no handling: the next draw lays out the new area.
                _ => {}
            }
        }
        Ok(())
    })();
    leave_column(&mut terminal);
    result
}

/// Puts the terminal in the state `run_column` draws and reads in.
fn enter_column(out: &mut impl io::Write) -> anyhow::Result<()> {
    terminal::enable_raw_mode().context("enable terminal raw mode")?;
    execute!(out, EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste).context("enter alternate screen")
}

/// Undoes `enter_column` and shows the cursor. Errors are ignored: every step must still run.
fn leave_column(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) {
    let _ = terminal.show_cursor();
    let _ = execute!(terminal.backend_mut(), DisableBracketedPaste, DisableMouseCapture, LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
}

/// Hands the terminal to the external editor on the lane view's `draft`, takes it back and gives the view the result.
fn edit_in_editor(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    draft: &str,
    edit: &dyn Fn(&str) -> Result<String, String>,
) -> anyhow::Result<()> {
    leave_column(terminal);
    let edited = edit(draft);
    enter_column(terminal.backend_mut())?;
    terminal.hide_cursor()?;
    // The editor wrote over the screen, so the next draw must repaint every cell.
    terminal.clear()?;
    lane_detail::edited(edited);
    Ok(())
}

