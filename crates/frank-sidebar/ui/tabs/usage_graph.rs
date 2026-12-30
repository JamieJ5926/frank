use std::cell::Cell;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

use super::usage_graph_bars::Per;
use super::{format_tokens_u64, usage_graph_bars, usage_graph_gauge, usage_graph_line, usage_graph_spark, Theme};
use crate::ui::config::{usage_view, TokenRangeView};

#[derive(Clone, Copy)]
enum Graph {
    Stacked,
    StackedNoCache,
    Time,
    TimeNoCache,
    Grouped,
    Line,
    Spark,
    Gauge,
}

const GRAPHS: [Graph; 8] = [
    Graph::Stacked,
    Graph::StackedNoCache,
    Graph::Time,
    Graph::TimeNoCache,
    Graph::Grouped,
    Graph::Line,
    Graph::Spark,
    Graph::Gauge,
];

impl Graph {
    fn name(self) -> &'static str {
        match self {
            Graph::Stacked => "stacked",
            Graph::StackedNoCache => "stacked no cache",
            Graph::Time => "time",
            Graph::TimeNoCache => "time no cache",
            Graph::Grouped => "grouped",
            Graph::Line => "line",
            Graph::Spark => "spark",
            Graph::Gauge => "gauge",
        }
    }
}

thread_local! {
    static GRAPH_STEPS: Cell<usize> = const { Cell::new(0) };
    static RANGE_STEPS: Cell<usize> = const { Cell::new(0) };
}

/// The configured graph, then one step per `n` press. An unknown name falls back to Stacked.
fn shown_graph() -> Graph {
    let (_, graph_name) = usage_view();
    let default = GRAPHS.iter().position(|graph| graph.name() == graph_name).unwrap_or(0);
    GRAPHS[default.wrapping_add(GRAPH_STEPS.with(Cell::get)) % GRAPHS.len()]
}

/// The configured range, then one step per `r` press. `ranges` must not be empty.
pub(crate) fn shown_range(ranges: &[TokenRangeView]) -> &TokenRangeView {
    let (range_label, _) = usage_view();
    let default = ranges.iter().position(|range| range.label == range_label).unwrap_or(0);
    &ranges[default.wrapping_add(RANGE_STEPS.with(Cell::get)) % ranges.len()]
}

pub(super) fn cycle_graph() {
    GRAPH_STEPS.with(|steps| steps.set(steps.get().wrapping_add(1)));
}

pub(super) fn cycle_range() {
    RANGE_STEPS.with(|steps| steps.set(steps.get().wrapping_add(1)));
}

pub(super) fn range_line(ranges: &[TokenRangeView], theme: Theme) -> Option<Line<'static>> {
    if ranges.is_empty() {
        return None;
    }
    let shown = shown_range(ranges).label.as_str();
    let mut spans = vec![Span::styled("range ", Style::default().fg(theme.dim))];
    for (index, range) in ranges.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" "));
        }
        let style = if range.label == shown {
            Style::default().fg(theme.header).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.text)
        };
        let text = if range.label == shown { format!("[{}]", range.label) } else { range.label.clone() };
        spans.push(Span::styled(text, style));
    }
    spans.push(Span::styled(
        format!("  r range  n graph {}", shown_graph().name()),
        Style::default().fg(theme.dim),
    ));
    Some(Line::from(spans))
}

/// The scale a no-cache step draws against, named on the heading row: the range line has no room for it
/// at 62 cells. Empty for every other step.
pub(super) fn scale_note(ranges: &[TokenRangeView]) -> String {
    if ranges.is_empty() {
        return String::new();
    }
    let range = shown_range(ranges);
    let scale = match shown_graph() {
        Graph::StackedNoCache => usage_graph_bars::peak(range, Per::Model, true),
        Graph::TimeNoCache => usage_graph_bars::peak(range, Per::Bucket, true),
        _ => return String::new(),
    };
    format!(" · scale {} without cache read", format_tokens_u64(scale))
}

/// The column chart's lines for the shown range at `width`, when the shown style is a column chart (`stacked` or
/// `time`, with or without cache read). The other styles draw with a widget of their own, so they give None. The
/// lines are laid out once, and the caller paints them as they are.
pub(super) fn columns(ranges: &[TokenRangeView], width: usize, theme: Theme) -> Option<Vec<Line<'static>>> {
    if ranges.is_empty() {
        return None;
    }
    let range = shown_range(ranges);
    let (per, no_cache) = match shown_graph() {
        Graph::Stacked => (Per::Model, false),
        Graph::StackedNoCache => (Per::Model, true),
        Graph::Time => (Per::Bucket, false),
        Graph::TimeNoCache => (Per::Bucket, true),
        Graph::Grouped | Graph::Line | Graph::Spark | Graph::Gauge => return None,
    };
    Some(usage_graph_bars::stacked_lines(range, per, no_cache, width, theme))
}

/// The rows of a widget style at `width`. The column charts are laid out by `columns`, which the caller uses.
pub(super) fn height(ranges: &[TokenRangeView], width: usize) -> usize {
    if ranges.is_empty() {
        return 0;
    }
    let range = shown_range(ranges);
    match shown_graph() {
        Graph::Stacked | Graph::StackedNoCache | Graph::Time | Graph::TimeNoCache => {
            unreachable!("the column charts are laid out by `columns`")
        }
        Graph::Grouped => usage_graph_bars::grouped_height(range, width),
        Graph::Line => usage_graph_line::height(range, width),
        Graph::Spark => usage_graph_spark::height(range, width),
        Graph::Gauge => usage_graph_gauge::height(range, width),
    }
}

/// Draws the shown widget style in `area` of `buf`. The column charts are drawn from the lines `columns` gives.
pub(super) fn draw(buf: &mut Buffer, area: Rect, ranges: &[TokenRangeView], theme: Theme) {
    if ranges.is_empty() {
        return;
    }
    let range = shown_range(ranges);
    match shown_graph() {
        Graph::Stacked | Graph::StackedNoCache | Graph::Time | Graph::TimeNoCache => {
            unreachable!("the column charts are drawn from the lines `columns` gives")
        }
        Graph::Grouped => usage_graph_bars::grouped_draw(buf, area, range, theme),
        Graph::Line => usage_graph_line::draw(buf, area, range, theme),
        Graph::Spark => usage_graph_spark::draw(buf, area, range, theme),
        Graph::Gauge => usage_graph_gauge::draw(buf, area, range, theme),
    }
}

/// The shown style's name, what it draws, then the scale note when it has one. Empty for an empty range list.
pub(crate) fn caption(ranges: &[TokenRangeView]) -> String {
    if ranges.is_empty() {
        return String::new();
    }
    let range = shown_range(ranges);
    let graph = shown_graph();
    let what = match graph {
        Graph::Stacked | Graph::StackedNoCache => "one column per model".to_owned(),
        Graph::Time | Graph::TimeNoCache => format!("one column per {}, UTC", usage_graph_spark::bucket_name(range.bucket_ms)),
        Graph::Grouped => "four bars per model".to_owned(),
        Graph::Line | Graph::Spark => format!("all tokens per {}", usage_graph_spark::bucket_name(range.bucket_ms)),
        Graph::Gauge => "cache rate per model".to_owned(),
    };
    format!("{} · {what}{}", graph.name(), scale_note(ranges))
}

/// The shown graph at `width` cells, drawn into a buffer of its own: the column charts as their lines, the
/// widget styles through `draw`. Zero rows for an empty range list or zero width.
pub(crate) fn picture(ranges: &[TokenRangeView], width: u16, theme: Theme) -> Buffer {
    if ranges.is_empty() || width == 0 {
        return Buffer::empty(Rect::new(0, 0, width, 0));
    }
    if let Some(lines) = columns(ranges, usize::from(width), theme) {
        let area = Rect::new(0, 0, width, u16::try_from(lines.len()).unwrap_or(u16::MAX));
        let mut buf = Buffer::empty(area);
        Paragraph::new(lines).render(area, &mut buf);
        return buf;
    }
    let area = Rect::new(0, 0, width, u16::try_from(height(ranges, usize::from(width))).unwrap_or(u16::MAX));
    let mut buf = Buffer::empty(area);
    draw(&mut buf, area, ranges, theme);
    buf
}
