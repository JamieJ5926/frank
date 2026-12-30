//! Graph F of the Usage tab's token ranges: a sparkline of tokens over time for one range. The
//! series is stretched to the graph width, then a caption row names the peak and the bucket.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Sparkline, Widget};

use super::{format_tokens_u64, Theme};
use crate::ui::config::TokenRangeView;

/// Rows the sparkline takes.
const BAR_ROWS: u16 = 2;
/// Bucket widths the ranges use, in milliseconds.
const FIVE_MINUTES_MS: u64 = 5 * 60 * 1000;
const HOUR_MS: u64 = 60 * 60 * 1000;
const DAY_MS: u64 = 24 * HOUR_MS;

/// Rows the graph takes: the bars, then the caption. One row when the range has no calls.
pub(super) fn height(range: &TokenRangeView, _width: usize) -> usize {
    if range.series.is_empty() {
        1
    } else {
        usize::from(BAR_ROWS) + 1
    }
}

/// Draws the sparkline into the top rows of `area`, then the caption under it.
pub(super) fn draw(buf: &mut Buffer, area: Rect, range: &TokenRangeView, theme: Theme) {
    if range.series.is_empty() {
        let line = Line::from(Span::styled(format!("no calls in {}", range.label), Style::default().fg(theme.dim)));
        Paragraph::new(line).render(Rect { height: 1, ..area }, buf);
        return;
    }
    let peak = range.series.iter().map(|bucket| bucket.total).max().unwrap_or(0).max(1);
    let buckets = range.series.len();
    let width = usize::from(area.width);
    // Each column takes the bucket whose centre is nearest its own centre, so a short series repeats
    // its buckets across the width and a long one skips some.
    let values = (0..width).map(|column| range.series[(2 * column + 1) * buckets / (2 * width)].total);
    let sparkline = Sparkline::default().data(values).max(peak).style(Style::default().fg(theme.text));
    sparkline.render(Rect { height: BAR_ROWS, ..area }, buf);
    let caption = format!("peak {} per {}", format_tokens_u64(peak), bucket_name(range.bucket_ms));
    Paragraph::new(Line::from(Span::styled(caption, Style::default().fg(theme.dim))))
        .render(Rect { y: area.y + BAR_ROWS, height: 1, ..area }, buf);
}

/// The unit a bucket of `bucket_ms` is named by in the caption.
pub(super) fn bucket_name(bucket_ms: u64) -> &'static str {
    match bucket_ms {
        FIVE_MINUTES_MS => "5 min",
        HOUR_MS => "hour",
        DAY_MS => "day",
        _ => "bucket",
    }
}
