//! Draws the docked Roles body from live roles: the mock's Roles layout, fed from the Models view's rows.
//! The body scrolls to follow the cursor.

use std::cell::{Cell, RefCell};

use crate::panel_scroll::PanelScroll;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::mock_design::{Row, Slot, Theme, clip, fit, paint as paint_row, rfit, section, with_docked_theme};
use crate::ui::tabs::models;
use crate::ui::tabs::models_roles_view::{self, EditState, PickerOption, PickerView};
use crate::ui::tabs::role_layers::ResolvedLayer;

thread_local! {
    /// The Roles body's scroll offset.
    static SCROLL: RefCell<PanelScroll> = RefCell::new(PanelScroll::default());
    /// The rows the last paint had, which the page keys step by.
    static HEIGHT: Cell<usize> = const { Cell::new(0) };
}

/// The height the body was last painted at.
pub(crate) fn painted_height() -> usize {
    HEIGHT.get()
}

/// Paints the Roles body into `area`, scrolled so the cursor, or the open picker's or editor's line, stays in view.
pub fn paint(frame: &mut Frame<'_>, area: Rect) {
    crate::ui::tabs::models::ensure_roles_mode();
    let rows = models_roles_view::panel_rows();
    let selected = models_roles_view::panel_selected();
    let edit = models_roles_view::edit_state();
    with_docked_theme(|th| {
        let height = usize::from(area.height);
        let (lines, pinned, reveal) = body_rows(th, &rows, selected, &edit, usize::from(area.width), height);
        let height = height - pinned.len();
        HEIGHT.set(height);
        let offset = SCROLL.with(|state| {
            let mut state = state.borrow_mut();
            state.clamp(lines.len(), height);
            for line in reveal {
                state.keep_visible(line, lines.len(), height);
            }
            state.offset
        });
        let buf = frame.buffer_mut();
        for (line, row) in pinned.iter().chain(lines.iter().skip(offset).take(height)).enumerate() {
            paint_row(buf, th, area, area.y + line as u16, row);
        }
    });
}

fn body_rows(
    th: &Theme,
    rows: &[ResolvedLayer],
    selected: usize,
    edit: &EditState,
    w: usize,
    height: usize,
) -> (Vec<Row>, Vec<Row>, [usize; 3]) {
    // The lines to bring into view, in order: the last one wins when they do not all fit.
    let mut reveal = [0; 3];
    let faint = th.fg(Slot::Faint);
    let edits: Vec<_> = rows.iter().map(models_roles_view::seat_edits).collect();
    // Before the Models view has seeded its rows there are none, so the counts draw `-` rather than a false zero.
    let (seats, edited) = if rows.is_empty() {
        ("-".to_owned(), "-".to_owned())
    } else {
        (rows.len().to_string(), edits.iter().filter(|seat| seat.edited).count().to_string())
    };
    let wide = w >= 100;
    // Below 100 columns PANEL is its header, or a count and the 9 cells of ` ● edited` when a row draws it. FALLBACK
    // is its header and a space, and is dropped whole when SEAT at 16 and MODEL at 14 leave it no room.
    let panel_w = if edits.iter().any(|seat| seat.edited) { 11 } else { 5 };
    let fallback_w = if w >= 49 + panel_w { 9 } else { 0 };
    let tail_w = if wide { 49 } else { fallback_w + panel_w };
    // A narrow body shortens MODEL so the counts after it stay on screen, and to no less than 14 for a SEAT of 16.
    let model_w = if w >= 64 { 21 } else { w.saturating_sub(30).clamp(6, 17) };
    let model_w = model_w.min(w.saturating_sub(26 + tail_w).max(14));
    // The seat column holds the longest name and a space while the other headers still fit beside it, and is never
    // under 12. The 10 is the mark and the think cell. The wide PANEL cell is clipped to leave ` ● edited` its room.
    // Below 36 columns MODEL is at its 6 cells and SEAT gives up the rest, so a two-digit PANEL count stays whole.
    // 21 is every other cell of such a row.
    let longest = rows.iter().map(|row| row.role.width()).max().unwrap_or(0);
    let seat_w = if w < 36 {
        w.saturating_sub(21).max(6)
    } else {
        (longest + 1).min(w.saturating_sub(10 + model_w + tail_w)).max(12)
    };
    // A standalone host names the keys it handles and claims no save to settings.
    let (saves, keys) = match edit.standalone_hint {
        Some(keys) => ("", keys),
        None => (
            "model, thinking and panel save to settings",
            "↑↓ seat · ←→ field · Enter pick · +/- step · a add · x remove last · u undo seat · Tab provider",
        ),
    };
    // The provider focus and the last status are pinned above the scrolled body, which keeps at least one row.
    let mut pinned = Vec::new();
    if let Some(provider) = &edit.provider {
        pinned.push(Row::new().s(clip(&format!("  provider: {provider}"), w), th.fg(Slot::Label)));
    }
    if !edit.status.is_empty() {
        pinned.push(Row::new().s(clip(&format!("  {}", edit.status), w), th.fg(Slot::Label)));
    }
    pinned.truncate(height.saturating_sub(1));
    let height = height - pinned.len();
    // The save claim shares the header row when `section`'s title, gap and summary all fit; else it goes below,
    // unless the picker or an edit draft is open and needs that row.
    let mut summary = format!("{seats} seats · {edited} edited");
    let mut below = None;
    if !saves.is_empty() {
        if "ROLES  ".width() + summary.width() + " · ".width() + saves.width() <= w {
            summary.push_str(" · ");
            summary.push_str(saves);
        } else if edit.picker.is_none() && !edit.editing {
            below = Some(saves);
        }
    }
    let mut body = vec![section(th, "ROLES", &summary)];
    let hints = below.into_iter().chain([keys]).flat_map(|text| key_lines(text, w));
    body.extend(hints.map(|line| Row::new().s(line, faint)));
    // The edit draft and the open picker sit above the seat table.
    if edit.editing {
        body.push(Row::new().s(clip(&format!("  editing {}: {}", edit.field, edit.draft), w), th.fg(Slot::Value)));
    }
    if let Some((options, picked)) = &edit.picker {
        let seat = rows.get(selected).map_or("-", |row| row.role.as_str());
        let total = options.len();
        let picked = if total == 0 { 0 } else { (*picked).min(total - 1) };
        let count = if total == 0 { 0 } else { picked + 1 };
        let view = edit.picker_view;
        let verb = if edit.field == "Model" { "set the model of" } else { "add to the chain of" };
        let bold = th.bold(Slot::Key);
        let title = title_rows(
            th.fg(Slot::Focus),
            [
                ("", format!("{verb} {seat}"), bold),
                (" · ", format!("filter: {}▏", edit.filter), bold),
                ("  ", format!("{count}/{total}"), faint),
                ("  ", "type".to_owned(), faint),
                (" · ", "↑↓".to_owned(), faint),
                (" · ", "Enter".to_owned(), faint),
                (" · ", "Esc".to_owned(), faint),
                (" · ", format!("Tab columns: {}", view_name(view)), faint),
            ],
            w,
        );
        let wrapped = title.len() > 1;
        body.extend(title);
        let layout = picker_layout(view, w);
        let mut header = Row::new().s(" ".repeat(PICKER_MARK_W), faint);
        for (index, &(col, width)) in layout.iter().enumerate() {
            if index > 0 {
                header = header.sp(1);
            }
            let text = if col.right() { rfit(col.header(), width) } else { fit(col.header(), width) };
            header = header.s(text, faint);
        }
        body.push(header);
        if total == 0 {
            // With no option to highlight, the notice is the line to keep in view.
            reveal[2] = body.len();
            body.push(Row::new().s("       no model matches", th.fg(Slot::StFail)));
        }
        // Reserve the name line after the picker so the highlighted option stays in view.
        let mut visible = height.saturating_sub(body.len().saturating_add(1)).min(total);
        // A wrapped title can use up a short panel; the highlighted option is still drawn and scrolled to.
        if wrapped {
            visible = visible.max(total.min(1));
        }
        let start = if visible == 0 {
            0
        } else {
            let half = visible / 2;
            let max_start = total - visible;
            picked.saturating_sub(half).min(max_start)
        };
        let end = (start + visible).min(total);
        for index in start..end {
            let option = &options[index];
            let on = index == picked;
            if on {
                reveal[2] = body.len();
            }
            let mut row = Row::new().s(if on { "  › " } else { "    " }, th.bold(Slot::SelFg));
            for (cell_index, &(col, width)) in layout.iter().enumerate() {
                if cell_index > 0 {
                    row = row.sp(1);
                }
                let value = picker_cell(col, option);
                let text = if col.right() { rfit(&value, width) } else { fit(&value, width) };
                let style = if on && col == PickerCol::Model {
                    focus(th)
                } else {
                    match col {
                        PickerCol::Model => th.fg(Slot::Value),
                        PickerCol::Provider => th.fg(Slot::Label),
                        _ => faint,
                    }
                };
                row = row.s(text, style);
            }
            body.push(row);
        }
        if let Some(option) = options.get(picked) {
            let name = option
                .facts
                .as_ref()
                .map(|facts| facts.name.as_str())
                .filter(|name| !name.is_empty())
                .unwrap_or(option.key.as_str());
            let provider = option_provider(option);
            let id = option_model(option);
            body.push(Row::new().s(clip(&format!("  {name} · {provider}/{id}"), w), th.fg(Slot::Label)));
        }
    }
    let mut header = Row::new().s(fit("  SEAT", seat_w + 2), faint).s(fit("MODEL", model_w), faint).s(fit("THINK", 8), faint);
    header = if wide {
        header.s(fit("FALLBACK", 30), faint).s("PANEL (task.panels)", faint)
    } else {
        header.s(fit("FALLBACK", fallback_w), faint).s("PANEL", faint)
    };
    body.push(header);
    for (index, (row, seat)) in rows.iter().zip(&edits).enumerate() {
        let is_selected = index == selected;
        let mark = if is_selected { "› " } else { "  " };
        let cell = |name: &str, normal: Style| if is_selected && edit.field == name { focus(th) } else { normal };
        let model = row.spec.model.as_deref().filter(|model| !model.is_empty()).unwrap_or("-");
        let level = models_roles_view::level_of(row);
        let think = level.as_deref().unwrap_or("-");
        let fallback = match row.spec.fallback_chain.as_deref() {
            Some(items) if !items.is_empty() => items.join(" → "),
            _ => "none".to_owned(),
        };
        let fallback_count = row.spec.fallback_chain.as_ref().map_or(0, Vec::len);
        let defaults = models_roles_view::defaults_text(row);
        let entries = models_roles_view::panel_of(&row.role);
        let edit_mark = if seat.edited { " ● edited" } else { "" };
        let edit_w = if seat.edited { 9 } else { 0 };
        let seat_line = body.len();
        let mut line = Row::new()
            .s(mark, th.bold(Slot::SelFg))
            .s(fit(&clip(&row.role, seat_w - 1), seat_w), th.fg(Slot::Value))
            .s(fit(short_model(model), model_w - 1), cell("Model", th.fg(Slot::Value)))
            .sp(1)
            .s(fit(think, 7), cell("Thinking", th.fg(Slot::Body)))
            .sp(1);
        line = if wide {
            line.s(fit(&fallback, 29), cell("Fallbacks", th.fg(Slot::Label)))
                .sp(1)
                .s(clip(&panel_cell(&entries), w.saturating_sub(62 + seat_w + edit_w)), cell("Panel", th.fg(Slot::Label)))
        } else {
            let count = format!("▣{}", entries.len());
            if fallback_w > 0 {
                let fallbacks = format!("→{fallback_count}");
                let gap = fallback_w.saturating_sub(fallbacks.width());
                line = line.s(fallbacks, cell("Fallbacks", th.fg(Slot::Label))).sp(gap);
            }
            line.s(count, cell("Panel", th.fg(Slot::Label)))
        };
        body.push(line.s(edit_mark, th.fg(Slot::Edited)));
        if is_selected {
            let label = |name: &str, field: &str| {
                Row::new()
                    .s("   │ ", th.fg(Slot::Border))
                    .s(fit(name, 9), if edit.field == field { focus(th) } else { th.fg(Slot::Label) })
                    .sp(1)
            };
            // The provider, context window and previous model move onto their own lines when the body is too narrow.
            let mut model_line = label("model", "Model").s(model.to_owned(), th.bold(Slot::Value));
            let mut used = 15 + model.width();
            let facts = format!("{} · {}", models::model_provider_label(model), models::model_context_label(model));
            let was = seat.was_model.as_ref().map(|was| format!("was {}", short_model(was)));
            let parts = [(2, Some(facts), Slot::Label), (3, was, Slot::Edited)];
            for (gap, text, slot) in parts {
                let Some(text) = text else { continue };
                if used + gap + text.width() <= w {
                    used += gap + text.width();
                    model_line = model_line.sp(gap).s(text, th.fg(slot));
                    continue;
                }
                for piece in key_lines(&text, w.saturating_sub(15)) {
                    used = 15 + piece.width();
                    let next = Row::new().s("   │ ", th.fg(Slot::Border)).sp(10).s(piece, th.fg(slot));
                    body.push(std::mem::replace(&mut model_line, next));
                }
            }
            body.push(model_line);
            let mut thinking = label("thinking", "Thinking");
            for name in models_roles_view::THINKING_LEVELS {
                let style = if Some(*name) == level.as_deref() {
                    th.bold(Slot::Value).add_modifier(Modifier::UNDERLINED)
                } else {
                    th.fg(Slot::Faint)
                };
                thinking = thinking.s(format!("{name} "), style);
            }
            if let Some(was) = &seat.was_thinking {
                thinking = thinking.s(format!("   was {was}"), th.fg(Slot::Edited));
            }
            body.push(thinking);
            let numbered: Vec<String> = row
                .spec
                .fallback_chain
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .enumerate()
                .map(|(number, model)| format!("{} {}", number + 1, short_model(model)))
                .collect();
            let text = if numbered.is_empty() { "none · a adds the first".to_owned() } else { numbered.join(" → ") };
            body.push(label("fallback", "Fallbacks").s(clip(&text, w.saturating_sub(15)), th.fg(Slot::Body)));
            for (number, text) in panel_lines(&entries, w.saturating_sub(15)).into_iter().enumerate() {
                let lead = if number == 0 {
                    label("panel", "Panel")
                } else {
                    Row::new().s("   │ ", th.fg(Slot::Border)).sp(10)
                };
                body.push(lead.s(text, th.fg(Slot::Body)));
            }
            body.push(
                label("defaults", "Model defaults").s(clip(&defaults, w.saturating_sub(15)), th.fg(Slot::Body)),
            );
            if edit.picker.is_none() && !edit.editing {
                // The first seat shows the top of the body; any other shows its detail lines and then itself.
                reveal = [body.len() - 1, if index == 0 { 0 } else { seat_line }, seat_line];
            }
        }
    }
    (body, pinned, reveal)
}

/// The key row, broken between clauses onto as many rows as `width` cells need.
fn key_lines(keys: &str, width: usize) -> Vec<String> {
    const SEPARATOR: &str = " · ";
    let mut lines: Vec<String> = Vec::new();
    for clause in keys.split(SEPARATOR) {
        match lines.last_mut() {
            Some(line) if line.width() + SEPARATOR.width() + clause.width() <= width => {
                line.push_str(SEPARATOR);
                line.push_str(clause);
            }
            _ => lines.push(clause.to_owned()),
        }
    }
    lines
}

/// The open picker's title, broken between clauses onto as many rows as `width` cells need.
/// Each clause carries the separator that joins it to the one before it on the same row.
fn title_rows(mark: Style, clauses: [(&str, String, Style); 8], width: usize) -> Vec<Row> {
    const LEAD: &str = "   ╰ ";
    let indent = LEAD.width();
    let mut rows = Vec::new();
    let mut row = Row::new().s(LEAD, mark);
    let mut used = indent;
    for (separator, text, style) in clauses {
        let joined = separator.width() + text.width();
        if used > indent && used + joined > width {
            rows.push(std::mem::replace(&mut row, Row::new().sp(indent)));
            used = indent;
        }
        if used > indent {
            row = row.s(separator, style);
            used += separator.width();
        }
        used += text.width();
        row = row.s(text, style);
    }
    rows.push(row);
    rows
}

/// The wide table's PANEL cell: the entries as written, or `none`.
fn panel_cell(entries: &[String]) -> String {
    if entries.is_empty() { "none".to_owned() } else { entries.join(", ") }
}

/// The selected seat's whole panel, `a + b · 2 reviewers`, wrapped to `width` cells between names;
/// only a name wider than the line is split.
fn panel_lines(entries: &[String], width: usize) -> Vec<String> {
    if entries.is_empty() {
        return vec!["none · a adds a panel model".to_owned()];
    }
    let width = width.max(1);
    let count = format!("{} reviewers", entries.len());
    let pieces = entries
        .iter()
        .enumerate()
        .map(|(number, model)| (if number == 0 { "" } else { " + " }, short_model(model)))
        .chain([(" · ", count.as_str())]);
    let mut lines = Vec::new();
    let mut line = String::new();
    for (separator, word) in pieces {
        if !line.is_empty() {
            if line.width() + separator.width() + word.width() <= width {
                line.push_str(separator);
                line.push_str(word);
                continue;
            }
            lines.push(std::mem::take(&mut line));
        }
        // A continuation line opens with its separator, unless that alone would force a split.
        let lead = separator.trim_start();
        if lead.width() + word.width() <= width {
            line.push_str(lead);
        }
        for ch in word.chars() {
            if !line.is_empty() && line.width() + ch.width().unwrap_or(0) > width {
                lines.push(std::mem::take(&mut line));
            }
            line.push(ch);
        }
    }
    lines.push(line);
    lines
}

const PICKER_MARK_W: usize = 4;
const PICKER_MODEL_MIN: usize = 16;
const PICKER_MODEL_MAX: usize = 40;

const PICKER_DEFAULT_COLS: [PickerCol; 8] = [
    PickerCol::Model,
    PickerCol::Provider,
    PickerCol::Reason,
    PickerCol::Input,
    PickerCol::Context,
    PickerCol::MaxOut,
    PickerCol::InPrice,
    PickerCol::OutPrice,
];
const PICKER_ALL_COLS: [PickerCol; 9] = [
    PickerCol::Model,
    PickerCol::Provider,
    PickerCol::Reason,
    PickerCol::Input,
    PickerCol::Context,
    PickerCol::MaxOut,
    PickerCol::Accounts,
    PickerCol::InPrice,
    PickerCol::OutPrice,
];
const PICKER_LIMITS_COLS: [PickerCol; 6] = [
    PickerCol::Model,
    PickerCol::Reason,
    PickerCol::Input,
    PickerCol::Context,
    PickerCol::MaxOut,
    PickerCol::Accounts,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickerCol {
    Model,
    Provider,
    Reason,
    Input,
    Context,
    MaxOut,
    Accounts,
    InPrice,
    OutPrice,
}

impl PickerCol {
    /// The order narrow widths drop columns while MODEL would shrink under 16.
    const DROP: [Self; 8] = [
        Self::Accounts,
        Self::MaxOut,
        Self::Input,
        Self::Reason,
        Self::OutPrice,
        Self::InPrice,
        Self::Context,
        Self::Provider,
    ];

    fn header(self) -> &'static str {
        match self {
            Self::Model => "MODEL",
            Self::Provider => "PROVIDER",
            Self::Reason => "REASON",
            Self::Input => "INPUT",
            Self::Context => "CONTEXT",
            Self::MaxOut => "MAX OUT",
            Self::Accounts => "ACCOUNTS",
            Self::InPrice => "$IN/M",
            Self::OutPrice => "$OUT/M",
        }
    }

    fn fixed_width(self) -> usize {
        match self {
            Self::Model => 0,
            Self::Provider => 12,
            Self::Reason => 7,
            Self::Input => 11,
            Self::Context => 8,
            Self::MaxOut => 8,
            Self::Accounts => 14,
            Self::InPrice => 8,
            Self::OutPrice => 8,
        }
    }

    fn right(self) -> bool {
        matches!(self, Self::Context | Self::MaxOut | Self::InPrice | Self::OutPrice)
    }
}

fn view_name(view: PickerView) -> &'static str {
    match view {
        PickerView::Default => "default",
        PickerView::All => "all",
        PickerView::Limits => "limits",
    }
}

fn view_cols(view: PickerView) -> &'static [PickerCol] {
    match view {
        PickerView::Default => &PICKER_DEFAULT_COLS,
        PickerView::All => &PICKER_ALL_COLS,
        PickerView::Limits => &PICKER_LIMITS_COLS,
    }
}

fn picker_needed(cols: &[PickerCol]) -> usize {
    let others: usize = cols.iter().filter(|col| **col != PickerCol::Model).map(|col| col.fixed_width()).sum();
    let gaps = cols.len().saturating_sub(1);
    PICKER_MARK_W + others + gaps + PICKER_MODEL_MIN
}

fn picker_layout(view: PickerView, w: usize) -> Vec<(PickerCol, usize)> {
    let mut cols = view_cols(view).to_vec();
    while picker_needed(&cols) > w {
        let Some(drop) = PickerCol::DROP.iter().find(|col| cols.contains(*col)) else {
            break;
        };
        cols.retain(|col| col != drop);
    }
    let others: usize = cols.iter().filter(|col| **col != PickerCol::Model).map(|col| col.fixed_width()).sum();
    let gaps = cols.len().saturating_sub(1);
    let model = w.saturating_sub(PICKER_MARK_W + others + gaps).clamp(PICKER_MODEL_MIN, PICKER_MODEL_MAX);
    cols.into_iter()
        .map(|col| {
            let width = if col == PickerCol::Model { model } else { col.fixed_width() };
            (col, width)
        })
        .collect()
}

fn picker_cell(col: PickerCol, option: &PickerOption) -> String {
    let facts = option.facts.as_ref();
    match col {
        PickerCol::Model => option_model(option).to_owned(),
        PickerCol::Provider => option_provider(option),
        PickerCol::Reason => match facts.and_then(|facts| facts.reasoning) {
            Some(true) => "yes".to_owned(),
            Some(false) => "no".to_owned(),
            None => "-".to_owned(),
        },
        PickerCol::Input => join_or_dash(facts.map(|facts| facts.input.as_slice())),
        PickerCol::Context => facts.and_then(|facts| facts.context_window).map_or_else(|| "-".to_owned(), fmt_tokens),
        PickerCol::MaxOut => facts
            .and_then(|facts| facts.max_tokens)
            .map_or_else(|| "-".to_owned(), |tokens| fmt_tokens(u64::from(tokens))),
        PickerCol::Accounts => join_or_dash(facts.map(|facts| facts.accounts.as_slice())),
        PickerCol::InPrice => fmt_price(facts.and_then(|facts| facts.input_price)),
        PickerCol::OutPrice => fmt_price(facts.and_then(|facts| facts.output_price)),
    }
}

fn option_model(option: &PickerOption) -> &str {
    option.facts.as_ref().map_or(option.key.as_str(), |facts| facts.id.as_str())
}

fn option_provider(option: &PickerOption) -> String {
    match &option.facts {
        Some(facts) if !facts.provider.is_empty() => facts.provider.clone(),
        _ => models::model_provider_label(&option.key),
    }
}

fn join_or_dash(items: Option<&[String]>) -> String {
    let text = items.map(|items| items.join(",")).unwrap_or_default();
    if text.is_empty() { "-".to_owned() } else { text }
}

fn fmt_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{}M", tokens / 1_000_000)
    } else if tokens >= 1000 {
        format!("{}k", tokens / 1000)
    } else {
        tokens.to_string()
    }
}

fn fmt_price(nano: Option<i64>) -> String {
    match nano {
        None => "-".to_owned(),
        Some(0) => "0.00".to_owned(),
        Some(n) if n > 0 && n < 10_000_000 => "<0.01".to_owned(),
        Some(n) => format!("{:.2}", n as f64 / 1e9),
    }
}

/// The last `/` segment of a model id with its `claude-` prefix dropped: the mock's `short_model`.
fn short_model(model: &str) -> &str {
    let tail = model.rsplit('/').next().unwrap_or(model);
    tail.strip_prefix("claude-").unwrap_or(tail)
}

/// The focused-cell style: `Theme::focus` in `mock_design.rs`, which is private there.
fn focus(th: &Theme) -> Style {
    th.bold(Slot::Focus).add_modifier(Modifier::REVERSED)
}
