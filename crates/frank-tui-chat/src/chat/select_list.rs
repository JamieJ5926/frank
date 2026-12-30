//! `SelectList`: a filterable, scrollable list drawn under the chat input box. Ported from
//! Ported from a reference terminal UI's select list at a pinned revision; the painter returns
//! ratatui lines coloured from `Look` instead of width-rendered strings. The match highlight,
//! argument-hint column, directory colour and key-hint row are Frank's own.

use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use super::look::Look;
use frank_tui::fuzzy::match_positions;
use frank_tui::utils::{strip_terminal_sequences, truncate_to_width, visible_width};

/// One selectable row. `label` is drawn, falling back to `value` when empty. An empty `value`
/// is an informing row or a header: drawn muted, never selected, and the cursor skips it. `hint` is a command's argument syntax,
/// drawn between the name and the description. `directory` colours a directory's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectItem {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
    pub hint: Option<String>,
    pub directory: bool,
}

/// A header built from the width it is drawn at. See `SelectList::with_header`.
#[derive(Clone)]
struct Header(Rc<dyn Fn(usize) -> Line<'static>>);

impl fmt::Debug for Header {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Header")
    }
}

/// Scrollable selection list. Selection wraps at both ends; the window of `max_visible` rows
/// stays centred on the selection. A row may carry a `detail` (set with `with_details`), drawn in
/// the body colour between its name and its description, and the list may carry one `hint` row
/// drawn dim under the rows.
#[derive(Debug, Clone)]
pub struct SelectList {
    items: Vec<SelectItem>,
    filtered: Vec<usize>,
    selected: usize,
    max_visible: usize,
    marker: Option<String>,
    query: String,
    details: HashMap<String, String>,
    hint: Option<String>,
    header: Option<Header>,
    primary_max: Option<usize>,
}

impl SelectList {
    pub fn new(items: Vec<SelectItem>, max_visible: usize) -> Self {
        let filtered: Vec<usize> = (0..items.len()).collect();
        let selected = filtered
            .iter()
            .position(|&index| !items[index].value.is_empty())
            .unwrap_or(0);
        Self {
            items,
            filtered,
            selected,
            max_visible,
            marker: None,
            query: String::new(),
            details: HashMap::new(),
            hint: None,
            header: None,
            primary_max: None,
        }
    }

    /// Draws `marker` before the selected row, in place of the look's `select_marker`.
    pub fn with_marker(mut self, marker: String) -> Self {
        self.marker = Some(marker);
        self
    }

    /// Draws the characters of each name that `query` matched in the look's match colour.
    pub fn with_query(mut self, query: String) -> Self {
        self.query = query;
        self
    }

    /// Gives rows a detail, keyed by row value: the setting's value beside its name.
    pub fn with_details(mut self, details: HashMap<String, String>) -> Self {
        self.details = details;
        self
    }

    /// Lets the name column grow to `columns` before the description starts, in place of the
    /// look's `select_primary_max`.
    pub fn with_primary_max(mut self, columns: usize) -> Self {
        self.primary_max = Some(columns);
        self
    }

    /// Draws `hint` as the last row, under the scroll row.
    pub fn with_hint(mut self, hint: String) -> Self {
        self.hint = Some(hint);
        self
    }

    /// Draws the line `header` returns as the first line, above the rows. `header` is called in
    /// `lines` with the width the list is drawn at, so a header can lay itself out to the popup.
    /// It is not selectable and does not count toward `max_visible`.
    pub fn with_header(mut self, header: impl Fn(usize) -> Line<'static> + 'static) -> Self {
        self.header = Some(Header(Rc::new(header)));
        self
    }

    /// Replaces the hint row.
    pub fn set_hint(&mut self, hint: Option<String>) {
        self.hint = hint;
    }

    /// Highlights the exact match for `prefix`, else the first item whose value starts with it,
    /// else leaves the highlight alone (the reference editor's best-match rule, editor.ts lines 2211-2231).
    pub fn select_best_match(&mut self, prefix: &str) {
        if prefix.is_empty() {
            return;
        }
        let mut first_prefix = None;
        for (position, &index) in self.filtered.iter().enumerate() {
            let value = &self.items[index].value;
            if value == prefix {
                self.selected = position;
                return;
            }
            if first_prefix.is_none() && value.starts_with(prefix) {
                first_prefix = Some(position);
            }
        }
        if let Some(position) = first_prefix {
            self.selected = position;
        }
    }

    pub fn move_up(&mut self) {
        self.step(false);
    }

    pub fn move_down(&mut self) {
        self.step(true);
    }

    /// Moves the selection up to `rows` drawn rows in one direction, stopping at the first or last
    /// selectable row instead of wrapping. Header rows count toward `rows`; the cursor lands on the
    /// nearest selectable row in that direction.
    pub fn move_page(&mut self, forward: bool, rows: usize) {
        let len = self.filtered.len();
        if rows == 0 || self.selected >= len {
            return;
        }
        if forward {
            let target = self.selected.saturating_add(rows).min(len - 1);
            let landing = (target..len)
                .find(|&position| self.is_selectable(position))
                .or_else(|| (0..target).rev().find(|&position| self.is_selectable(position)));
            if let Some(position) = landing {
                self.selected = position;
            }
        } else {
            let target = self.selected.saturating_sub(rows);
            let landing = (0..=target)
                .rev()
                .find(|&position| self.is_selectable(position))
                .or_else(|| (target..len).find(|&position| self.is_selectable(position)));
            if let Some(position) = landing {
                self.selected = position;
            }
        }
    }

    /// Moves to the next selectable row in one direction, wrapping at both ends and passing over
    /// rows with an empty value. The cursor stays put when no row is selectable.
    fn step(&mut self, forward: bool) {
        let len = self.filtered.len();
        for _ in 0..len {
            self.selected = if forward {
                (self.selected + 1) % len
            } else {
                (self.selected + len - 1) % len
            };
            if self.is_selectable(self.selected) {
                return;
            }
        }
    }

    fn is_selectable(&self, position: usize) -> bool {
        self.filtered
            .get(position)
            .is_some_and(|&index| !self.items[index].value.is_empty())
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    /// The rows `lines` draws, in order (informing rows included), and the highlighted row's place among them.
    pub fn window_rows(&self) -> (Vec<&SelectItem>, usize) {
        let (start, end) = self.visible_range();
        let rows = self.filtered[start..end]
            .iter()
            .map(|&index| &self.items[index])
            .collect();
        (rows, self.selected.saturating_sub(start))
    }

    /// The text the rows match, drawn in their names.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Highlights row `index`, or the last row when `index` is past the end.
    pub fn select_index(&mut self, index: usize) {
        self.selected = index.min(self.filtered.len().saturating_sub(1));
    }

    /// Highlights the selectable row nearest `index`: row `index` when it is a real row, else the
    /// next real row after it, else the one before. A header row never takes the highlight.
    pub fn select_nearest_row(&mut self, index: usize) {
        let last = self.filtered.len().saturating_sub(1);
        let index = index.min(last);
        let nearest = (index..=last)
            .find(|&position| self.is_selectable(position))
            .or_else(|| (0..index).rev().find(|&position| self.is_selectable(position)));
        self.selected = nearest.unwrap_or(index);
    }

    /// The detail set for the row with `value` by `with_details`, if any and not empty.
    pub fn detail(&self, value: &str) -> Option<&str> {
        self.details
            .get(value)
            .map(String::as_str)
            .filter(|text| !text.is_empty())
    }

    /// Whether any row, filtered or not, holds `value`.
    pub fn contains_value(&self, value: &str) -> bool {
        self.items.iter().any(|item| item.value == value)
    }

    /// The highlighted row, or `None` when the list is empty or holds only its informing row.
    pub fn selected(&self) -> Option<&SelectItem> {
        self.filtered
            .get(self.selected)
            .map(|&index| &self.items[index])
            .filter(|item| !item.value.is_empty())
    }

    /// The header line when the list has one, then the visible window, one row per item, a
    /// `(n/total)` scroll row when the window is partial, then the hint row when the list has one.
    /// Empty when nothing passes the filter and there is no header.
    pub fn lines(&self, width: u16, look: &Look) -> Vec<Line<'static>> {
        let width = usize::from(width);
        let primary = self.primary_column_width(look);
        let (start, end) = self.visible_range();
        let marker = self
            .marker
            .as_deref()
            .unwrap_or(look.theme.select_marker.as_str());
        let muted = Style::default().fg(Color::Indexed(look.theme.select_description));

        let mut lines: Vec<Line<'static>> = (start..end)
            .map(|position| {
                let item = &self.items[self.filtered[position]];
                if item.value.is_empty() {
                    // The empty-state row has no value. It draws muted, with no cursor.
                    return Line::styled(
                        cut(display_label(item), width, &look.theme.select_ellipsis),
                        muted,
                    );
                }
                let description = item
                    .description
                    .as_deref()
                    .map(normalize_to_single_line)
                    .filter(|text| !text.is_empty());
                let hint = item
                    .hint
                    .as_deref()
                    .map(normalize_to_single_line)
                    .filter(|text| !text.is_empty());
                let matched = match_positions(&self.query, display_label(item));
                row(
                    &Row {
                        item,
                        is_selected: position == self.selected,
                        description: description.as_deref(),
                        detail: self.detail(&item.value),
                        hint: hint.as_deref(),
                        matched: &matched,
                    },
                    &Column {
                        width,
                        primary,
                        marker,
                    },
                    look,
                )
            })
            .collect();

        if start > 0 || end < self.filtered.len() {
            // The counter counts rows only, so a header is not a step of the count.
            let is_row = |index: usize| !self.items[index].value.is_empty();
            let up_to_cursor = self
                .filtered
                .iter()
                .take(self.selected + 1)
                .filter(|&&index| is_row(index))
                .count();
            let total = self.filtered.iter().filter(|&&index| is_row(index)).count();
            let scroll = look
                .theme
                .select_scroll_format
                .replace("{selected}", &up_to_cursor.to_string())
                .replace("{total}", &total.to_string());
            lines.push(Line::styled(
                cut(
                    &scroll,
                    width.saturating_sub(2),
                    &look.theme.select_ellipsis,
                ),
                muted,
            ));
        }
        if let Some(hint) = self.hint.as_deref().filter(|hint| !hint.is_empty()) {
            lines.push(Line::styled(
                fit_hints(
                    hint,
                    width.saturating_sub(2),
                    &look.theme.key_hint_separator,
                    &look.theme.select_ellipsis,
                ),
                muted,
            ));
        }
        if let Some(header) = &self.header {
            lines.insert(0, (header.0)(width));
        }
        lines
    }

    fn visible_range(&self) -> (usize, usize) {
        let start = self
            .selected
            .saturating_sub(self.max_visible / 2)
            .min(self.filtered.len().saturating_sub(self.max_visible));
        (start, (start + self.max_visible).min(self.filtered.len()))
    }

    fn primary_column_width(&self, look: &Look) -> usize {
        let widest = self
            .filtered
            .iter()
            .map(|&index| visible_width(display_label(&self.items[index])) + look.theme.select_gap)
            .max()
            .unwrap_or(0);
        widest
            .max(look.theme.select_primary_min)
            .min(self.primary_max.unwrap_or(look.theme.select_primary_max))
    }
}

/// The consecutive tabs of a strip to draw. `widths[i]` is the cell width of tab `i`, including
/// its trailing separator except for the last tab. Returns `0..widths.len()` when every tab fits
/// in `width`. Otherwise returns the range that holds `selected`, starts as far left as keeps
/// `selected` visible, and fits `width` where `selected` alone does; the rest of the range runs
/// right from there while it fits.
pub fn strip_window(widths: &[usize], selected: usize, width: usize) -> std::ops::Range<usize> {
    if widths.iter().sum::<usize>() <= width {
        return 0..widths.len();
    }
    let selected = selected.min(widths.len() - 1);
    let mut start = selected;
    let mut end = selected + 1;
    let mut used = widths[selected];
    while start > 0 && used + widths[start - 1] <= width {
        start -= 1;
        used += widths[start];
    }
    while end < widths.len() && used + widths[end] <= width {
        used += widths[end];
        end += 1;
    }
    start..end
}

pub(super) fn display_label(item: &SelectItem) -> &str {
    if item.label.is_empty() {
        &item.value
    } else {
        &item.label
    }
}

fn normalize_to_single_line(text: &str) -> String {
    text.split(['\r', '\n'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// What a row says.
struct Row<'a> {
    item: &'a SelectItem,
    is_selected: bool,
    description: Option<&'a str>,
    detail: Option<&'a str>,
    hint: Option<&'a str>,
    /// Char indexes of the label the query matched.
    matched: &'a [usize],
}

/// Where a row draws.
struct Column<'a> {
    width: usize,
    primary: usize,
    marker: &'a str,
}

fn row(content: &Row<'_>, column: &Column<'_>, look: &Look) -> Line<'static> {
    let Row {
        item,
        is_selected,
        description,
        detail,
        hint,
        matched,
    } = *content;
    let Column {
        width,
        primary,
        marker,
    } = *column;
    let blank;
    let prefix = if is_selected {
        marker
    } else {
        blank = " ".repeat(visible_width(marker));
        blank.as_str()
    };
    let prefix_width = visible_width(prefix);
    let ellipsis = look.theme.select_ellipsis.as_str();
    let name_style = if is_selected {
        Style::default().fg(Color::Indexed(look.theme.select_selected))
    } else if item.directory {
        Style::default().fg(Color::Indexed(look.theme.select_directory))
    } else {
        Style::default()
    };
    let label = display_label(item);

    let mid: Option<(&str, Style, bool)> =
        detail
            .map(|text| (text, Style::default(), true))
            .or(hint.map(|text| {
                (
                    text,
                    Style::default().fg(Color::Indexed(look.theme.select_argument)),
                    false,
                )
            }));
    if (description.is_some() || mid.is_some()) && width >= look.theme.select_description_threshold
    {
        let reserve = look.theme.select_description_min_width + look.theme.select_gap;
        let leaves_room = width.saturating_sub(prefix_width + primary + 2)
            > look.theme.select_description_min_width;
        let effective = if leaves_room {
            primary
        } else {
            primary
                .min(width.saturating_sub(prefix_width + 4 + reserve))
                .max(1)
        };
        let max_primary = effective.saturating_sub(look.theme.select_gap).max(1);
        let name = cut(label, max_primary, ellipsis);
        let spacing = " ".repeat(effective.saturating_sub(visible_width(&name)).max(1));
        let description_start = prefix_width + visible_width(&name) + spacing.len();
        let remaining = width.saturating_sub(description_start + 2);
        if remaining > look.theme.select_description_min_width {
            let mut spans = name_spans(prefix, label, &name, matched, name_style, look);
            spans.push(Span::raw(spacing));
            let mut room = remaining;
            if let Some((text, style, halve)) = mid {
                let cap = if halve && description.is_some() {
                    remaining / 2
                } else {
                    remaining
                };
                let text = cut(text, cap, ellipsis);
                room = room.saturating_sub(visible_width(&text) + look.theme.select_gap);
                spans.push(Span::styled(text, style));
            }
            if let Some(description) = description
                && (mid.is_none() || room > look.theme.select_description_min_width)
            {
                if mid.is_some() {
                    spans.push(Span::raw(" ".repeat(look.theme.select_gap)));
                }
                spans.push(Span::styled(
                    cut(description, room, ellipsis),
                    Style::default().fg(Color::Indexed(look.theme.select_description)),
                ));
            }
            return Line::from(spans);
        }
    }

    let name = cut(label, width.saturating_sub(prefix_width + 2), ellipsis);
    Line::from(name_spans(prefix, label, &name, matched, name_style, look))
}

/// The marker and the name as spans: the chars of `shown` that sit at a matched index of
/// `label` take the match colour, bold. `shown` is `label` cut, so it may end in an ellipsis
/// that matches nothing.
fn name_spans(
    prefix: &str,
    label: &str,
    shown: &str,
    matched: &[usize],
    base: Style,
    look: &Look,
) -> Vec<Span<'static>> {
    let hit = base
        .fg(Color::Indexed(look.theme.select_match))
        .add_modifier(Modifier::BOLD);
    let mut spans = vec![Span::raw(prefix.to_owned())];
    let mut run = String::new();
    let mut run_hit = false;
    let mut original = label.chars();
    for (index, shown_char) in shown.chars().enumerate() {
        let original_char = original.next();
        let is_hit = matched.contains(&index) && original_char == Some(shown_char);
        if is_hit != run_hit && !run.is_empty() {
            spans.push(Span::styled(
                std::mem::take(&mut run),
                if run_hit { hit } else { base },
            ));
        }
        run_hit = is_hit;
        run.push(shown_char);
    }
    if !run.is_empty() {
        spans.push(Span::styled(run, if run_hit { hit } else { base }));
    }
    spans
}

/// Cuts `text` to `width` columns for a ratatui cell, ending in `ellipsis` when cut.
/// `truncate_to_width` appends an `ESC[0m` reset after the cut, which the buffer would draw as a
/// literal `[0m`; ratatui styles the span itself, so the reset is dropped.
pub(super) fn cut(text: &str, width: usize, ellipsis: &str) -> String {
    strip_terminal_sequences(&truncate_to_width(text, width, ellipsis, false))
}

/// Fits a key-hint row to `width` columns. A row too narrow for every hint drops whole trailing hints,
/// split on the theme's `separator`, before the ellipsis cut. That cut stays only for a first hint wider
/// than the row and for an empty separator.
pub(super) fn fit_hints(hint: &str, width: usize, separator: &str, ellipsis: &str) -> String {
    let fitting = if separator.is_empty() || visible_width(hint) <= width {
        hint
    } else {
        hint.rmatch_indices(separator)
            .map(|(end, _)| &hint[..end])
            .find(|head| visible_width(head) <= width)
            .unwrap_or(hint)
    };
    cut(fitting, width, ellipsis)
}
