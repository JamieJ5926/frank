//! Pie chart of token share by model for the Usage tab, drawn beside or above its legend.
//! The legend rows show model, tokens and percent of total tokens; the By-model rows are unchanged.

use std::collections::BTreeMap;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use serde_json::Value;
use tui_piechart::{PieChart, PieSlice};

use super::usage::{format_tokens_u64, number, row_model_tokens, text};
use crate::panel_data::usage_db::{UsageRow, UsageSnapshot};
use crate::ui::kit;

/// Panel width at or above which the pie sits beside the rows.
pub const WIDE_MIN_WIDTH: u16 = 100;
/// Narrowest panel that gets any pie. Below this the rows show alone.
pub const MIN_WIDTH: u16 = 40;
/// Shortest panel for a beside-the-rows pie.
pub const MIN_HEIGHT: u16 = 8;
/// Shortest panel for a pie above the rows.
pub const NARROW_MIN_HEIGHT: u16 = 20;
/// Rows given to the pie when it sits above the rows.
const PIE_ROWS: u16 = 12;

/// Slice palette: one colour per model, in pie order. Colours repeat only past 12 models.
const PALETTE: [Color; 12] = [
    Color::Indexed(216),
    Color::Indexed(78),
    Color::Indexed(117),
    Color::Indexed(177),
    Color::Indexed(81),
    Color::Indexed(203),
    Color::Indexed(220),
    Color::Indexed(141),
    Color::Indexed(114),
    Color::Indexed(209),
    Color::Indexed(153),
    Color::Indexed(183),
];

/// Model -> tokens, the same per-model totals the journal-backed By-model rows show. `None` marks
/// a model with a row missing a count: it gets no slice and its tokens show as n/a, as in By-model.
pub type ModelTotals = BTreeMap<String, Option<u64>>;

/// Whether a journal row is a failed request.
pub(super) fn row_failed(row: &UsageRow) -> bool {
    let outcome = text(row, &["outcome"]).unwrap_or("ok");
    row.fields.get("failed").and_then(Value::as_bool) == Some(true)
        || outcome == "degraded"
        || outcome == "error"
        || number(row, &["failure_status"]).is_some_and(|status| status != 0)
        || number(row, &["status", "status_code", "statusCode"])
            .is_some_and(|status| !(200..300).contains(&status))
}

/// A failed request that reports no usage at all. It has nothing to add to a sum, so it must not
/// turn one into n/a. A successful row, or a failed one with any count or cost, is still summed.
pub(super) fn unbilled_failure(row: &UsageRow) -> bool {
    row_failed(row)
        && number(row, &["input_tokens", "inputTokens", "prompt_tokens"]).is_none()
        && number(row, &["output_tokens", "outputTokens", "completion_tokens"]).is_none()
        && number(row, &["cached_tokens"]).is_none()
        && !row.fields.contains_key("cost_usd")
}

/// Per-model tokens over the journal rows. A model with any row missing a count becomes `None`.
pub fn journal_model_totals(snapshot: &UsageSnapshot) -> ModelTotals {
    let mut models = ModelTotals::new();
    for row in snapshot.dump.requests.iter().filter(|row| !unbilled_failure(row)) {
        let model = text(row, &["model"]).unwrap_or("unknown");
        let entry = models.entry(model.to_owned()).or_insert(Some(0));
        *entry = match (*entry, row_model_tokens(row)) {
            (Some(sum), Some(tokens)) => Some(sum.saturating_add(tokens)),
            _ => None,
        };
    }
    models
}

/// Where the pie and the rows go. `pie` is None when the pie is not drawn.
pub struct Split {
    pub pie: Option<Rect>,
    pub rows: Rect,
}

/// Wide (width >= 100): pie on the left 2/5, rows on the right.
/// Narrow: pie PIE_ROWS tall on top, legend below, when the block is taller than its `rows`
/// legend lines. A legend-only block is exactly `rows` tall, so it gets no pie.
/// `block` is what `block_height` returned, so this never re-checks the panel size.
pub fn split(block: Rect, rows: u16) -> Split {
    if block.width >= WIDE_MIN_WIDTH {
        let pie_width = block.width.saturating_mul(2) / 5;
        return Split {
            pie: Some(Rect {
                width: pie_width,
                ..block
            }),
            rows: Rect {
                x: block.x + pie_width + 1,
                width: block.width.saturating_sub(pie_width + 1),
                ..block
            },
        };
    }
    if block.height <= rows {
        return Split {
            pie: None,
            rows: block,
        };
    }
    Split {
        pie: Some(Rect {
            height: PIE_ROWS,
            ..block
        }),
        rows: Rect {
            y: block.y + PIE_ROWS,
            height: block.height.saturating_sub(PIE_ROWS),
            ..block
        },
    }
}

/// Complete models with tokens, in map order. A model with an incomplete row has no slice.
fn slice_models(totals: &ModelTotals) -> impl Iterator<Item = (&str, u64)> {
    totals.iter().filter_map(|(model, tokens)| match tokens {
        Some(tokens) if *tokens > 0 => Some((model.as_str(), *tokens)),
        _ => None,
    })
}

fn render_pie(frame: &mut Frame<'_>, area: Rect, totals: &ModelTotals) {
    let slices: Vec<PieSlice<'_>> = slice_models(totals)
        .enumerate()
        .map(|(index, (model, tokens))| {
            PieSlice::new(model, tokens as f64, PALETTE[index % PALETTE.len()])
        })
        .collect();
    if slices.is_empty() || area.is_empty() {
        return;
    }
    frame.render_widget(PieChart::new(slices).show_legend(false), area);
}
/// Rows the pie block takes from the top of an `area_height` panel for `rows` legend lines at
/// `width`. 0 draws nothing: no model tokens, below `MIN_WIDTH`, or a block that would leave the
/// rows above it no height. Wide: `max(rows, MIN_HEIGHT)`, pie beside the legend. Narrow:
/// `PIE_ROWS + rows` with the pie above the legend when the panel reaches `NARROW_MIN_HEIGHT`,
/// else `rows` (legend only). A nonzero result is always below `area_height`.
fn block_height(width: u16, area_height: u16, rows: u16) -> u16 {
    if rows == 0 || width < MIN_WIDTH {
        return 0;
    }
    let wanted = if width >= WIDE_MIN_WIDTH {
        rows.max(MIN_HEIGHT)
    } else if area_height >= NARROW_MIN_HEIGHT {
        PIE_ROWS.saturating_add(rows)
    } else {
        rows
    };
    if wanted < area_height { wanted } else { 0 }
}

/// Draws the pie block and its legend at the top of `area`, and returns the rows below it for
/// the caller's rows. Returns `area` unchanged when there is nothing to draw. Legend text uses
/// `text`; slice swatches keep their palette colours.
pub fn render_block(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &UsageSnapshot,
    text: Color,
) -> Rect {
    let totals = journal_model_totals(snapshot);
    let total = total_tokens(&totals);
    let rows = shown_count(&totals);
    let height = block_height(area.width, area.height, rows);
    if height == 0 {
        return area;
    }
    let block = Rect {
        y: area.y,
        height,
        ..area
    };
    let parts = split(block, rows);
    if let Some(pie) = parts.pie {
        render_pie(frame, pie, &totals);
    }
    frame.render_widget(
        Paragraph::new(legend_lines(&totals, total, text)),
        parts.rows,
    );
    Rect {
        y: area.y + height,
        height: area.height - height,
        ..area
    }
}

fn shown_count(totals: &ModelTotals) -> u16 {
    let count = totals.values().filter(|tokens| !matches!(tokens, Some(0))).count();
    u16::try_from(count).unwrap_or(u16::MAX)
}

fn total_tokens(totals: &ModelTotals) -> u64 {
    totals
        .values()
        .flatten()
        .fold(0, |sum, tokens| sum.saturating_add(*tokens))
}

fn legend_lines(totals: &ModelTotals, total: u64, text: Color) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut slice = 0;
    for (model, tokens) in totals {
        match tokens {
            Some(0) => {}
            Some(tokens) => {
                lines.push(legend_line(slice, model, *tokens, total, text));
                slice += 1;
            }
            None => lines.push(na_line(model, text)),
        }
    }
    lines
}

/// A model with an incomplete journal row: no slice, and its tokens show as n/a, as in By-model.
fn na_line(model: &str, text: Color) -> Line<'static> {
    let label = format!("  {:<20} {:>8}", kit::clip(model, 20), "n/a");
    Line::from(Span::styled(label, Style::default().fg(text)))
}

/// One legend row: a swatch in the slice colour, the model, its tokens and its share of the total.
fn legend_line(index: usize, model: &str, tokens: u64, total: u64, text: Color) -> Line<'static> {
    let share = tokens as f64 * 100.0 / total as f64;
    let label = format!(
        "{:<20} {:>8} {:>5.1}%",
        kit::clip(model, 20),
        format_tokens_u64(tokens),
        share,
    );
    Line::from(vec![
        Span::styled("■ ", Style::default().fg(PALETTE[index % PALETTE.len()])),
        Span::styled(label, Style::default().fg(text)),
    ])
}
