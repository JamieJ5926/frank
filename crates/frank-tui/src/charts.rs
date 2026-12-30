//! The line chart's text painter: ratatui's `Chart` is drawn into a buffer and each cell's symbol is
//! read back as one row of text, so the chat and the gallery paint the same chart.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::symbols::Marker;
use ratatui::widgets::{Axis, Block, Chart, Dataset, GraphType, Widget};

/// The chart of `points` at `width` by `height` cells, one string per row, with `title` on a
/// bordered block. Empty `points` give one row naming the title and `no points`; a zero width or
/// height gives no rows.
pub fn line_chart_rows(title: &str, points: &[(f64, f64)], width: u16, height: u16) -> Vec<String> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    if points.is_empty() {
        return vec![format!("{title}: no points")];
    }
    let dataset = Dataset::default()
        .marker(Marker::Braille)
        .graph_type(GraphType::Line)
        .data(points);
    let chart = Chart::new(vec![dataset])
        .block(Block::bordered().title(title))
        .x_axis(Axis::default().bounds(bounds(points.iter().map(|point| point.0))))
        .y_axis(Axis::default().bounds(bounds(points.iter().map(|point| point.1))))
        .legend_position(None);
    let area = Rect::new(0, 0, width, height);
    let mut buffer = Buffer::empty(area);
    chart.render(area, &mut buffer);
    (0..height)
        .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
        .collect()
}

/// The axis range of `values`, widened by one on each side when they are all equal, so a flat
/// series still has a range to draw.
fn bounds(values: impl Iterator<Item = f64>) -> [f64; 2] {
    let (low, high) = values.fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), value| {
        (low.min(value), high.max(value))
    });
    if (high - low).abs() < f64::EPSILON {
        [low - 1.0, high + 1.0]
    } else {
        [low, high]
    }
}
