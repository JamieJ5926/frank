//! Graph D of the Usage tab's token block: a braille line chart of total tokens per bucket for one range.
//! Lifted from `frank-tui/src/charts.rs` `line_chart_rows`; the chart has no border and its y axis is labelled 0 and the peak.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Axis, Chart, Dataset, GraphType, Paragraph, Widget};

use super::{format_tokens_u64, Theme};
use crate::ui::config::TokenRangeView;

/// Rows the line chart takes.
const GRAPH_ROWS: usize = 8;

/// The rows the graph takes for `range`, one when it has no buckets.
pub(super) fn height(range: &TokenRangeView, _width: usize) -> usize {
    if range.series.is_empty() {
        1
    } else {
        GRAPH_ROWS
    }
}

/// Paints the line chart of `range` into `area`, or the dim `no calls in <label>` row when it has no buckets.
pub(super) fn draw(buf: &mut Buffer, area: Rect, range: &TokenRangeView, theme: Theme) {
    if range.series.is_empty() {
        let message = format!("no calls in {}", range.label);
        Paragraph::new(Line::from(Span::styled(message, Style::default().fg(theme.dim)))).render(area, buf);
        return;
    }
    let points: Vec<(f64, f64)> = range.series.iter().enumerate().map(|(index, bucket)| (index as f64, bucket.total as f64)).collect();
    let peak = range.series.iter().map(|bucket| bucket.total).max().unwrap_or(0).max(1);
    let last = range.series.len().saturating_sub(1).max(1) as f64;
    let dataset = Dataset::default()
        .marker(Marker::Braille)
        .graph_type(GraphType::Line)
        .style(Style::default().fg(theme.text))
        .data(&points);
    let chart = Chart::new(vec![dataset])
        .x_axis(Axis::default().bounds([0.0, last]))
        .y_axis(Axis::default().bounds([0.0, peak as f64]).labels(vec!["0".to_string(), format_tokens_u64(peak)]))
        .legend_position(None);
    chart.render(area, buf);
}
