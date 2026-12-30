use std::{cell::RefCell, sync::{LazyLock, Mutex}};

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::super::kit;

/// Which live source a setting row edits.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Key {
    /// A key of the chat's own settings registry, by its dotted id. The chat publishes these rows
    /// and applies an edit through its live-apply hook; this tab never writes a file for one.
    Setting { id: String, editable: bool },
}

impl Key {
    /// Dotted key name handed to the live-apply hook.
    fn label(&self) -> String {
        match self {
            Key::Setting { id, .. } => id.clone(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Setting {
    key: Key,
    group: String,
    name: String,
    value: String,
    /// The layer or file the value came from, as the chat names it.
    source: String,
    /// The file an edit writes.
    path: String,
    /// The key is read only when the process starts, so its row carries the `new process` tag.
    restart: bool,
    /// What the key does, as the settings registry words it.
    doc: Option<String>,
    /// The registry default; `None` for a credential, whose default is never shown.
    default: Option<String>,
}

/// One row the chat publishes for this tab: a key of its settings registry, the value it resolves,
/// the layer that set it and the file an edit writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveRow {
    pub id: String,
    pub group: String,
    pub value: String,
    pub source: String,
    pub path: String,
    /// Whether the chat's writer can apply an edit of this row.
    pub editable: bool,
    /// The key is read only when the process starts, so its row carries the `new process` tag.
    pub restart: bool,
    /// What the key does; the filter matches it and the detail pane shows it in full.
    pub doc: Option<String>,
    /// The registry default the detail pane shows; `None` for a credential.
    pub default: Option<String>,
}

/// Replaces this tab's rows with the chat's. Called once per paint, before the column draws.
pub fn publish(rows: Vec<LiveRow>) {
    let items = rows
        .into_iter()
        .map(|row| Setting {
            key: Key::Setting { id: row.id.clone(), editable: row.editable },
            group: row.group,
            name: row.id,
            value: row.value,
            source: row.source,
            path: row.path,
            restart: row.restart,
            doc: row.doc,
            default: row.default,
        })
        .collect();
    if let Ok(mut cached) = cache().lock() {
        *cached = items;
    }
}

impl Setting {
    fn display_value(&self) -> &str {
        or_unset(&self.value)
    }
}

fn or_unset(value: &str) -> &str {
    if value.is_empty() { "(unset)" } else { value }
}

/// The rows the chat published, in published order.
static SETTINGS_CACHE: LazyLock<Mutex<Vec<Setting>>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn cache() -> &'static Mutex<Vec<Setting>> {
    &SETTINGS_CACHE
}

/// Live-apply seam. The chat main registers a synchronous closure that
/// applies the change to the running host immediately and returns the real
/// result — same loop, no deferred drain, no fake success. No hook means
/// the tab falls back to file persistence.
pub type LiveApply = dyn Fn(&str, &str) -> Result<String, String> + Send + Sync;

static LIVE_APPLY: LazyLock<Mutex<Option<std::sync::Arc<LiveApply>>>> = LazyLock::new(|| Mutex::new(None));

/// Register the live-apply hook. One registration; later calls replace it.
pub fn register_live_apply(apply: std::sync::Arc<LiveApply>) {
    if let Ok(mut slot) = LIVE_APPLY.lock() {
        *slot = Some(apply);
    }
}

/// Synchronous live apply. `None` when no hook is registered (file fallback).
fn live_apply(key: &Key, value: &str) -> Option<Result<String, String>> {
    let hook = LIVE_APPLY.lock().ok()?.clone()?;
    Some(hook(&key.label(), value))
}

/// In-progress value edit; commits persist on the Enter key event. Held by
/// `Key`, not row index, so the editor survives a background refresh that
/// reorders or renumbers rows.
struct EditBuf {
    key: Key,
    buf: String,
}

struct State {
    selected: usize,
    items: Vec<Setting>,
    filter: String,
    filtering: bool,
    editing: Option<EditBuf>,
    status: Option<String>,
    /// The followed line and the body height at the last follow.
    followed: Option<(usize, u16)>,
}

impl State {
    fn empty() -> Self {
        Self { selected: 0, items: Vec::new(), filter: String::new(), filtering: false, editing: None, status: None, followed: None }
    }

    fn visible(&self) -> Vec<usize> {
        let query = self.filter.to_lowercase();
        let mut indices: Vec<usize> = self.items.iter().enumerate()
            .filter(|(_, item)| {
                let source = source_label(item).to_lowercase();
                query.is_empty()
                    || item.name.to_lowercase().contains(&query)
                    || item.value.to_lowercase().contains(&query)
                    || item.group.to_lowercase().contains(&query)
                    || source.contains(&query)
                    || item.doc.as_ref().is_some_and(|doc| doc.to_lowercase().contains(&query))
            })
            .map(|(i, _)| i).collect();
        indices.sort_by_key(|&i| section(&self.items[i].name).0);
        indices
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::empty());
}

fn refresh_state(state: &mut State) {
    let items = cache().lock().map(|cached| cached.clone()).unwrap_or_default();
    if state.items != items {
        state.items = items;
        let visible = state.visible();
        if !visible.contains(&state.selected) { state.selected = visible.first().copied().unwrap_or(0); }
    }
}
fn live_style() -> Style { Style::default().fg(Color::Indexed(78)) }
fn text_style() -> Style { Style::default().fg(Color::Indexed(252)) }
fn dim_style() -> Style { Style::default().fg(Color::Indexed(245)) }
fn err_style() -> Style { Style::default().fg(Color::Indexed(203)) }

fn source_label(item: &Setting) -> &str {
    &item.source
}

/// Rank of a row's display section, and its name with the section prefix removed.
/// `panel.*` is rank 0, `fx.*` rank 1 (the dot keeps `fxPresets.*` out), every other row rank 2.
fn section(name: &str) -> (u8, &str) {
    if let Some(rest) = name.strip_prefix("panel.") {
        (0, rest)
    } else if let Some(rest) = name.strip_prefix("fx.") {
        (1, rest)
    } else {
        (2, name)
    }
}

/// `text` padded with spaces to `width` cells.
fn pad_cells(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width.saturating_sub(kit::cell_width(text))))
}

/// The source as the mockup's padR(source, 8) sees it: cut with `…` when wider than 8 cells.
fn source_column(label: &str) -> String {
    kit::cut(label, 8)
}

/// Cells the key name and the source column take at a full width.
const KEY_CELLS: usize = 18;
const SOURCE_CELLS: usize = 8;
/// Cells the value keeps before the source column and then the key name give way at a narrow width.
const VALUE_CELLS: usize = 16;

/// What starts a new header: the display rank, and the group name for the unranked rows.
fn header_key(item: &Setting) -> (u8, &str) {
    let rank = section(&item.name).0;
    (rank, if rank == 2 { item.group.as_str() } else { "" })
}

/// Body line of the cursor: `group_rows` paints one line per header and one per visible row.
fn cursor_line(state: &State) -> Option<usize> {
    let mut previous = None;
    let mut line = 0;
    for idx in state.visible() {
        let key = header_key(&state.items[idx]);
        if previous != Some(key) {
            line += 1;
            previous = Some(key);
        }
        if idx == state.selected {
            return Some(line);
        }
        line += 1;
    }
    None
}

/// The lines of an active filter, an open edit and a save result. They head the body, so a long list or
/// description never pushes them out of view.
fn active_lines(state: &State) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    if state.filtering || !state.filter.is_empty() {
        out.push(Line::from(Span::styled(format!("/ {}", state.filter), Style::default().fg(crate::ui::theme::Palette::DEFAULT.faint))));
    }
    if let Some(edit) = &state.editing
        && let Some(item) = state.items.iter().find(|item| item.key == edit.key)
    {
        out.push(Line::from(vec![
            Span::styled(format!("editing {} → ", item.name), dim_style()),
            Span::styled(format!("{}▏", edit.buf), text_style()),
            Span::raw("  "),
            Span::styled("Enter saves · Esc cancels", dim_style()),
        ]));
    }
    if let Some(status) = &state.status {
        let style = if status.starts_with("saved") { live_style() } else { err_style() };
        out.push(Line::from(Span::styled(status.clone(), style)));
    }
    out
}

/// The body line the panel scroll must bring into view, when it or the panel's height changed since the
/// last paint (`todos::follow_line`'s rule). While an edit is open, the filter is being typed or a save
/// result shows, it is line 0, where those lines are. Otherwise it is the cursor's; on the first row that
/// is line 0 too, so its group header shows.
pub fn follow_line(height: u16) -> Option<usize> {
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        refresh_state(&mut state);
        // The active lines head the body, so the list and its cursor start below them.
        let head = active_lines(&state).len();
        let cursor = cursor_line(&state);
        // Keys act on the edit line while an edit is open. It is under the filter line, if one shows.
        let acts_on = if state.editing.is_some() {
            Some(usize::from(!state.filter.is_empty()))
        } else {
            cursor.map(|row| head + row)
        };
        if let Some(line) = acts_on {
            super::note_cursor_line(line);
        }
        let line = if state.editing.is_some() || state.filtering || state.status.is_some() {
            0
        } else {
            // Cursor line 1 is the first row, under the first group header.
            match cursor? {
                1 => 0,
                row => head + row,
            }
        };
        if state.followed == Some((line, height)) {
            return None;
        }
        state.followed = Some((line, height));
        Some(line)
    })
}

fn group_rows(indices: &[usize], state: &State, width: usize) -> Vec<Line<'static>> {
    // Built-in slots, so the column's remap paints them in the look's colours once.
    let palette = crate::ui::theme::Palette::DEFAULT;
    let mut out = Vec::new();
    let mut previous: Option<(u8, &str)> = None;
    for &idx in indices {
        let item = &state.items[idx];
        let (rank, name) = section(&item.name);
        let key = header_key(item);
        if previous != Some(key) {
            out.push(match rank {
                0 | 1 => {
                    let title = if rank == 0 { "panel" } else { "fx" };
                    let count = indices.iter().filter(|&&j| section(&state.items[j].name).0 == rank).count();
                    kit::section_header(title, width, &format!("{count} keys"))
                }
                _ => kit::section_header(&item.group, width, ""),
            });
            previous = Some(key);
        }
        let selected = idx == state.selected;
        let label = source_label(item);
        // The value keeps its first VALUE_CELLS. A narrower row gives the source column, then the key name, to it.
        let avail = width.saturating_sub(2);
        // One cell stays between the source and the value.
        let labels = avail.saturating_sub(VALUE_CELLS + 1);
        let name_w = KEY_CELLS.min(labels);
        let source_w = SOURCE_CELLS.min(labels - name_w);
        // A name wider than its cell is cut one cell short, so the padding keeps a space before the source.
        let name_cell = pad_cells(&kit::prefix(name, name_w.saturating_sub(1)), name_w);
        let source_cell = pad_cells(&kit::prefix(&source_column(label), source_w), source_w);
        let budget = avail.saturating_sub(name_w + source_w + 1);
        // clip pads its text to the budget, so the value's width is measured without that padding; the
        // gap below takes the rest of the budget, so the tag can be drawn after a short value.
        let shown = kit::clip(item.display_value(), budget).trim_end().to_owned();
        let shown_w = kit::cell_width(&shown);
        // The restart tag is drawn only where it fits after the value, so it never takes a cell from the value.
        let badge = if item.restart && shown_w + kit::cell_width(" new process") <= budget { " new process" } else { "" };
        let gap = budget.saturating_sub(shown_w + kit::cell_width(badge));
        // Every row pads to the column edge, so the selection band and the divider line up.
        let mut spans = vec![
            Span::raw("  "),
            Span::styled(name_cell, Style::default().fg(palette.text_strong)),
            Span::styled(source_cell, Style::default().fg(palette.faint)),
            Span::raw(" "),
            Span::styled(shown, Style::default().fg(palette.title)),
            Span::raw(" ".repeat(gap)),
        ];
        if !badge.is_empty() {
            spans.push(Span::styled(badge, dim_style()));
        }
        let mut line = Line::from(spans);
        if selected { for span in &mut line.spans { span.style = span.style.bg(Color::Indexed(237)); } }
        out.push(line);
    }
    out
}

fn detail(item: Option<&Setting>, width: usize) -> Vec<Line<'static>> {
    let Some(item) = item else {
        return vec![kit::section_header("Setting detail", width, ""), Line::raw(""), Line::from(Span::styled("No matching settings", dim_style()))];
    };
    let mut out = vec![
        kit::section_header("Setting detail", width, ""), Line::raw(""),
        Line::from(Span::styled(item.name.clone(), text_style().add_modifier(Modifier::BOLD))),
    ];
    detail_row(&mut out, "Value", item.display_value(), width);
    if let Some(default) = &item.default {
        detail_row(&mut out, "Default", or_unset(default), width);
    }
    detail_row(&mut out, "Source", source_label(item), width);
    detail_row(&mut out, "Edit", if is_live_key(&item.key) { "Enter to edit · Enter saves · Esc cancels" } else { "read only" }, width);
    out.extend(text_rows(&item.path, dim_style(), width));
    if let Some(doc) = &item.doc {
        out.push(Line::raw(""));
        out.extend(text_rows(doc, text_style(), width));
    }
    if item.restart {
        out.push(Line::raw(""));
        out.extend(text_rows(NEW_PROCESS_NOTE, dim_style(), width));
    }
    out
}

/// The `new process` tag of a row, in words.
const NEW_PROCESS_NOTE: &str = "new process: Frank reads this setting only when it starts, so a change takes effect the next time you start it.";

/// `text` in one style as rows of at most `width` cells.
fn text_rows(text: &str, style: Style, width: usize) -> Vec<Line<'static>> {
    kit::wrap(Line::from(Span::styled(text.to_owned(), style)), width, width, 0)
}

/// One labelled value: on the label's line when it fits, else wrapped under the label.
fn detail_row(out: &mut Vec<Line<'static>>, label: &str, value: &str, width: usize) {
    let label_span = Span::styled(label.to_owned(), dim_style());
    let used = kit::cell_width(label) + kit::cell_width(value);
    if used < width {
        out.push(Line::from(vec![label_span, Span::raw(" ".repeat(width - used)), Span::styled(value.to_owned(), text_style())]));
    } else {
        out.push(Line::from(label_span));
        out.extend(text_rows(value, text_style(), width));
    }
}

/// Apply one committed edit through the chat's live-apply hook and return its status string.
/// The hook is the only writer, so without one nothing is written.
fn commit(key: &Key, raw: &str) -> Result<String, String> {
    live_apply(key, raw.trim()).unwrap_or_else(|| Err("no live-apply hook is registered: nothing written".to_owned()))
}

/// Whether the chat's writer can apply an edit of this row.
fn is_live_key(key: &Key) -> bool {
    matches!(key, Key::Setting { editable: true, .. })
}

/// The column's own cache of one registry row, so a second space sees the value just written.
pub fn set_shown_value(id: &str, value: &str) {
    if let Ok(mut cached) = cache().lock()
        && let Some(item) = cached.iter_mut().find(|item| {
            matches!(&item.key, Key::Setting { id: row, .. } if row == id)
        })
    {
        item.value = value.to_owned();
    }
}

/// Push a freshly committed value into the cache so the next draw shows it
/// without waiting for the refresher tick. No disk I/O.
fn update_cache_item(key: &Key, value: String) {
    if let Ok(mut cached) = cache().lock()
        && let Some(item) = cached.iter_mut().find(|item| item.key == *key) {
            item.value = value;
        }
}

/// The width from which the detail pane stands beside the list.
const DETAIL_COLS: usize = 100;

pub fn render(frame: &mut Frame<'_>, area: Rect) {
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        refresh_state(&mut state);
        let width = area.width as usize;
        let visible = state.visible();
        let mut out = active_lines(&state);
        // A column too narrow for the detail pane shows it under the open edit, so the description and
        // the default are read before the change is saved and the list keeps its rows while browsing.
        if width < DETAIL_COLS
            && let Some(edit) = &state.editing
            && let Some(item) = state.items.iter().find(|item| item.key == edit.key) {
                out.extend(detail(Some(item), width));
                out.push(Line::raw(""));
            }
        if width >= DETAIL_COLS {
            let leftw = (width - 3) / 2;
            let rightw = width - leftw - 4;
            let rows = group_rows(&visible, &state, leftw);
            let right = detail(visible.iter().find(|&&i| i == state.selected).map(|&i| &state.items[i]), rightw);
            for i in 0..rows.len().max(right.len()) {
                // Past the list's end the left column is blank, so the pane stays in its own column.
                let mut spans = rows.get(i).map_or_else(|| vec![Span::raw(" ".repeat(leftw))], |row| row.spans.clone());
                spans.push(Span::raw("  │ "));
                spans.extend(right.get(i).cloned().unwrap_or_else(|| Line::raw("")).spans);
                out.push(Line::from(spans));
            }
        } else { out.extend(group_rows(&visible, &state, width)); }
        if !state.filtering && state.filter.is_empty() {
            out.push(Line::from(Span::styled("/ to filter · edit with /settings", Style::default().fg(crate::ui::theme::Palette::DEFAULT.faint))));
        }
        frame.render_widget(Paragraph::new(out), area);
    });
}

/// The dotted id of the row the column's cursor marks, when that row is a registry key. The host asks for a key
/// about to change that row, so a row scrolled off screen is brought back and named by the next key instead:
/// `Break` then says this key is spent on the scroll, which `Continue(None)`, no row to name, does not.
pub fn selected_id() -> std::ops::ControlFlow<(), Option<String>> {
    if super::reveal_hidden_cursor() {
        return std::ops::ControlFlow::Break(());
    }
    std::ops::ControlFlow::Continue(STATE.with(|cell| {
        let state = cell.borrow();
        let visible = state.visible();
        let idx = visible
            .iter()
            .find(|&&i| i == state.selected)
            .copied()
            .or_else(|| visible.first().copied())?;
        let item = state.items.get(idx)?;
        let Key::Setting { id, .. } = &item.key;
        Some(id.clone())
    }))
}

/// Whether the classic tab's filter line or an edit is open, so plain keys are text. False under redesign, whose
/// Config page holds its own filter and edit.
pub fn typing() -> bool {
    !crate::ui::strip::is_redesign()
        && STATE.with(|cell| {
            let state = cell.borrow();
            state.filtering || state.editing.is_some()
        })
}

/// PageUp and PageDown move the cursor by `page` rows, Home and End to the first and last row.
pub fn handle_key(key: KeyCode, page: usize) -> bool {
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        refresh_state(&mut state);
        let mut editing = state.editing.take();
        if let Some(edit) = &mut editing {
            // Typing or saving brings the edit line back after a wheel scroll away from it.
            if matches!(key, KeyCode::Enter | KeyCode::Backspace | KeyCode::Char(_)) {
                state.followed = None;
            }
            match key {
                KeyCode::Esc => editing = None,
                // The edit line is off screen: show it before the value is written.
                KeyCode::Enter if super::reveal_hidden_cursor() => {}
                KeyCode::Enter => {
                    match commit(&edit.key, &edit.buf) {
                        // Success closes the editor; failure keeps it open.
                        Ok(message) => {
                            update_cache_item(&edit.key, edit.buf.trim().to_owned());
                            state.status = Some(format!("saved: {message}"));
                            editing = None;
                        }
                        Err(message) => state.status = Some(format!("error: {message}")),
                    }
                }
                KeyCode::Backspace => { edit.buf.pop(); }
                KeyCode::Char(ch) => edit.buf.push(ch),
                _ => {}
            }
            if editing.is_some() {
                state.editing = editing;
            }
            return true;
        }
        if state.filtering {
            match key {
                KeyCode::Esc | KeyCode::Enter => state.filtering = false,
                KeyCode::Backspace => { state.filter.pop(); }
                KeyCode::Char(ch) => state.filter.push(ch),
                _ => return false,
            }
            state.followed = None;
            let visible = state.visible();
            if !visible.contains(&state.selected) { state.selected = visible.first().copied().unwrap_or(0); }
            return true;
        }
        let visible = state.visible();
        // A save result stays until the cursor is moved, then the list follows the cursor again.
        if matches!(key, KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k') | KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End) {
            state.status = None;
        }
        match key {
            KeyCode::Char('/') => {
                state.filtering = true;
                state.followed = None;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(position) = visible.iter().position(|&i| i == state.selected) {
                    if position + 1 < visible.len() { state.selected = visible[position + 1]; }
                } else if let Some(&first) = visible.first() { state.selected = first; }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(position) = visible.iter().position(|&i| i == state.selected) {
                    if position > 0 { state.selected = visible[position - 1]; }
                } else if let Some(&last) = visible.last() { state.selected = last; }
            }
            KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End => {
                let at = visible.iter().position(|&i| i == state.selected).unwrap_or(0);
                let to = match key {
                    KeyCode::PageUp => at.saturating_sub(page),
                    KeyCode::PageDown => at.saturating_add(page),
                    KeyCode::Home => 0,
                    _ => usize::MAX,
                };
                let Some(&row) = visible.get(to.min(visible.len().saturating_sub(1))) else { return false; };
                state.selected = row;
                state.followed = None;
            }
            KeyCode::Enter if super::reveal_hidden_cursor() => {}
            KeyCode::Enter => {
                let target = visible.iter().find(|&&i| i == state.selected).or_else(|| visible.first()).copied();
                if let Some(idx) = target
                    && is_live_key(&state.items[idx].key)
                {
                    let item = &state.items[idx];
                    let (key, buf) = (item.key.clone(), item.value.clone());
                    state.status = None;
                    state.followed = None;
                    state.editing = Some(EditBuf { key, buf });
                }
            }
            _ => return false,
        }
        true
    })
}

