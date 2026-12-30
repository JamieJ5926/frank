use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::agents::clip_tree_line;
use super::models_roles_edit_table::{dim, emphasis};
use super::models_roles_view::{
    EDIT_MODEL_FLOOR, EDIT_MODEL_SPAN, EDIT_THINKING_SPAN, THINK_W,
};
use crate::ui::kit;

const ROLE_W: usize = 20;
const PROVIDER_W: usize = 10;
const SOURCE_W: usize = 14;
const FALLBACK_W: usize = 9;
/// The overview's Role floor: Role 12 with Model 5 leaves the 37-cell thinking strip whole at the
/// 58-column content width of the 60-column docked panel. The edit table keeps its own `ROLE_MIN`.
const OVERVIEW_ROLE_MIN: usize = 12;

/// Column widths for the six sized overview cells, fitted to `width`. The detail columns drop
/// whole from the outside in (Source, Fallbacks, then Provider) before Role and Model shrink to
/// their floors, and Thinking clips only below that: at the 58-column content width of the
/// 60-column docked panel the mark, Role 12, Model 5 and the 37-cell thinking strip fill the row.
fn overview_widths(width: usize, model_w: usize) -> [usize; 6] {
    /// The selection mark and its space before the first cell.
    const PREFIX_W: usize = 2;
    let mut widths = [ROLE_W, PROVIDER_W, model_w, THINK_W, SOURCE_W, FALLBACK_W];
    let total = |widths: &[usize; 6]| {
        let shown = widths.iter().filter(|&&w| w > 0).count();
        PREFIX_W + widths.iter().sum::<usize>() + shown.saturating_sub(1)
    };
    for column in [4, 5, 1] {
        if total(&widths) > width {
            widths[column] = 0;
        }
    }
    let mut deficit = total(&widths).saturating_sub(width);
    for (column, floor) in [(0, OVERVIEW_ROLE_MIN), (2, EDIT_MODEL_FLOOR)] {
        let taken = deficit.min(widths[column].saturating_sub(floor));
        widths[column] -= taken;
        deficit -= taken;
    }
    if deficit > 0 {
        widths[3] = widths[3].saturating_sub(deficit);
    }
    widths
}
/// One overview line as spans. The six sized cells are clipped and padded to their column width, columns that do not fit are left out, and the Thinking cell is
/// `thinking` if given, otherwise padded text. Subrole is the last cell and has no width, so the
/// viewport ends it.
pub(super) fn overview_line(
    cells: [&str; 7],
    thinking: Option<Vec<Span<'static>>>,
    model_w: usize,
    width: usize,
) -> Line<'static> {
    let widths = overview_widths(width, model_w);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut thinking = thinking;
    let mut shown = 0;
    for (index, (cell, width)) in cells[..6].iter().zip(widths).enumerate() {
        if width == 0 {
            continue;
        }
        if shown > 0 {
            spans.push(Span::raw(" "));
        }
        shown += 1;
        if index == 3 {
            if let Some(strip) = thinking.take() {
                spans.extend(fit_spans(strip, width));
                continue;
            }
        }
        let text = kit::clip(cell, width);
        let style = if index == 1 {
            Style::default()
                .fg(crate::ui::kit::provider_color(cell.trim()))
                .add_modifier(Modifier::DIM)
        } else {
            Style::default()
        };
        spans.push(Span::styled(text, style));
    }
    spans.push(Span::raw(" "));
    spans.push(Span::raw(cells[6].to_owned()));
    Line::from(spans)
}

/// Fit a row of spans to `width` cells: clip at the edge and pad with spaces so the Thinking
/// column stays aligned.
fn fit_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let mut fitted = clip_tree_line(Line::from(spans), width).spans;
    let used: usize = fitted.iter().map(|span| kit::cell_width(&span.content)).sum();
    if used < width {
        fitted.push(Span::raw(" ".repeat(width - used)));
    }
    fitted
}

/// One row of spans for the thinking strip: each level in `levels` joined by a space, the
/// `current` level drawn in emphasis and every other level dim. With no current level every level
/// is dim.
pub(super) fn thinking_strip(levels: &[&str], current: Option<&str>) -> Vec<Span<'static>> {
    let lit = emphasis().add_modifier(Modifier::UNDERLINED);
    let dim_style = dim();
    let mut spans = Vec::with_capacity(levels.len() * 2);
    for (index, level) in levels.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" "));
        }
        let style = if current == Some(*level) { lit } else { dim_style };
        spans.push(Span::styled((*level).to_owned(), style));
    }
    spans
}

/// Replace the edit table row's Thinking cell with `spans`, narrowing the Model cell by `steal`
/// cells so the row keeps the table's total width. The strip is fitted to the Thinking column's
/// widened width.
pub(super) fn replace_thinking_cell(
    mut line: Line<'static>,
    steal: usize,
    spans: Vec<Span<'static>>,
) -> Line<'static> {
    if EDIT_THINKING_SPAN >= line.spans.len() {
        return line;
    }
    let model = line.spans[EDIT_MODEL_SPAN].content.to_string();
    let model_w = kit::cell_width(&model).saturating_sub(steal);
    line.spans[EDIT_MODEL_SPAN].content = kit::clip(model.trim_end(), model_w).into();
    let thinking_w = kit::cell_width(&line.spans[EDIT_THINKING_SPAN].content) + steal;
    line.spans
        .splice(EDIT_THINKING_SPAN..EDIT_THINKING_SPAN + 1, fit_spans(spans, thinking_w));
    line
}
