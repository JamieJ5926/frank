//! Gauge graph for the Usage tab's graph block: one gauge per model, filled to its cache-hit share in the shown range.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Gauge, Widget};

use super::Theme;
use super::usage_tokens::hit_rate;
use crate::ui::config::{TokenRangeView, TokenRow};

/// Rows the gauges take: one per model, or the one dim "no calls" row.
pub(super) fn height(range: &TokenRangeView, _width: usize) -> usize {
    range.by_model.len().max(1)
}

pub(super) fn draw(buf: &mut Buffer, area: Rect, range: &TokenRangeView, theme: Theme) {
    if range.by_model.is_empty() {
        let text = format!("no calls in {}", range.label);
        let style = Style::default().fg(theme.dim).add_modifier(Modifier::DIM);
        Line::from(Span::styled(text, style)).render(Rect { height: 1, ..area }, buf);
        return;
    }
    for (index, row) in range.by_model.iter().take(area.height as usize).enumerate() {
        let rect = Rect { y: area.y + index as u16, height: 1, ..area };
        draw_gauge(buf, rect, row, theme);
    }
}

fn draw_gauge(buf: &mut Buffer, area: Rect, row: &TokenRow, theme: Theme) {
    let pct = hit_rate(row);
    let share = if pct.is_nan() { 0.0 } else { (pct / 100.0).clamp(0.0, 1.0) };
    let label = Span::styled(format!("{} {pct:.0}%", row.key), Style::default().fg(theme.text));
    let gauge = Gauge::default().ratio(share).label(label).use_unicode(true);
    gauge.render(area, buf);
}
