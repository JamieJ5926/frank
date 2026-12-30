//! The Usage tab's token block: the heading with the overall cache hit rate, the range line, the cache
//! hit rate per provider and model, the range's graph, the by-model, by-seat and by-lane token tables,
//! and the shown range's bucket bars. `usage::render` draws it only while `config::token_usage()` is Some.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Sparkline};
use ratatui::Frame;

use super::{format_tokens_u64, heading, usage_graph, Theme};
use crate::ui::config::{TokenBucketView, TokenRangeView, TokenRow, TokenView};
use crate::ui::kit;

/// Cells a bar takes.
const BAR_WIDTH: usize = 12;
/// Cells a number column takes, and the cost column.
const NUM_WIDTH: usize = 8;
const COST_WIDTH: usize = 12;
const NARROW_COST_WIDTH: usize = 9;
/// Cells the key column keeps at least before the layout goes narrow.
const KEY_MIN: usize = 12;
const NUM_LABELS: [&str; 6] = ["calls", "input", "output", "cache r", "cache w", "reason"];
const NARROW_LABELS: [&str; 4] = ["input", "output", "cache r", "cache w"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Wide,
    /// Narrow shows the first `n` of the four token columns and a 9-cell cost.
    Narrow(usize),
}

fn layout(width: usize) -> Layout {
    if width >= fixed_width(Layout::Wide) + KEY_MIN {
        return Layout::Wide;
    }
    let n = (0..=NARROW_LABELS.len()).rev().find(|&n| width >= fixed_width(Layout::Narrow(n)) + KEY_MIN).unwrap_or(0);
    Layout::Narrow(n)
}

fn number_labels(layout: Layout) -> Vec<&'static str> {
    match layout {
        Layout::Wide => NUM_LABELS.to_vec(),
        Layout::Narrow(n) => NARROW_LABELS[..n].to_vec(),
    }
}

fn cost_width(layout: Layout) -> usize {
    match layout {
        Layout::Wide => COST_WIDTH,
        Layout::Narrow(_) => NARROW_COST_WIDTH,
    }
}

/// Cells the number and cost columns take, without the key.
fn fixed_width(layout: Layout) -> usize {
    number_labels(layout).len() * (NUM_WIDTH + 1) + cost_width(layout) + 1
}

/// Draws the token block at the top of `area` and returns the rows below it. The heading and range
/// line come first, then the cache rates, then the graph, then the tables, each at its natural height.
/// The heading, cache rates, totals, tables and bucket rows are the shown range's; no range draws the heading only.
pub(super) fn render_block(frame: &mut Frame<'_>, area: Rect, view: &TokenView, theme: Theme) -> Rect {
    let width = area.width as usize;
    let shown = (!view.ranges.is_empty()).then(|| usage_graph::shown_range(&view.ranges));
    let right = shown.map_or_else(String::new, |range| format!("last {}{}", range.label, usage_graph::scale_note(&view.ranges)));
    let title = shown.map_or_else(|| "Tokens".to_owned(), |range| format!("Tokens · cache {:.1}%", hit_rate(&range.totals)));
    let mut head = vec![heading(&title, width, &right, theme)];
    head.extend(usage_graph::range_line(&view.ranges, theme));
    let head_rows = head.len();
    let cache = shown.map_or_else(Vec::new, |range| cache_rows(&range.by_model, width, theme));
    let cache_len = cache.len();
    let columns = usage_graph::columns(&view.ranges, width, theme);
    let graph_rows = match &columns {
        Some(lines) => lines.len(),
        None => usage_graph::height(&view.ranges, width),
    };
    let tail = shown.map_or_else(Vec::new, |range| tail_rows(range, theme, width));
    let tail_len = tail.len();
    frame.render_widget(Paragraph::new(head), Rect { height: head_rows as u16, ..area });
    frame.render_widget(Paragraph::new(cache), Rect { y: area.y + head_rows as u16, height: cache_len as u16, ..area });
    let graph_y = head_rows + cache_len;
    if graph_rows > 0 {
        let graph = Rect { y: area.y + graph_y as u16, height: graph_rows as u16, ..area };
        match columns {
            Some(lines) => frame.render_widget(Paragraph::new(lines), graph),
            None => usage_graph::draw(frame.buffer_mut(), graph, &view.ranges, theme),
        }
    }
    let mut below = graph_y + graph_rows;
    if let Some(range) = shown {
        let label = "cost ";
        let label_w = kit::cell_width(label);
        let total = match range.totals.paid_cost_nano_usd {
            Some(_) => format!(" {}", cost_text(range.totals.paid_cost_nano_usd)),
            None => " n/a".to_owned(),
        };
        let total_w = kit::cell_width(&total);
        let row_y = area.y + below as u16;
        let spark_w = (area.width as usize).saturating_sub(label_w + total_w);
        if spark_w == 0 {
            let row = Line::from(vec![
                Span::styled(label, Style::default().fg(theme.dim)),
                Span::styled(total, Style::default().fg(theme.text)),
            ]);
            frame.render_widget(Paragraph::new(row), Rect { y: row_y, height: 1, ..area });
        } else {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(label, Style::default().fg(theme.dim)))),
                Rect { x: area.x, y: row_y, width: label_w as u16, height: 1 },
            );
            // Sparkline draws its first `width` values unclipped, so the row is clipped to the frame and
            // the oldest buckets that do not fit are skipped: the row shows the newest buckets.
            let spark = Rect { x: area.x + label_w as u16, y: row_y, width: spark_w as u16, height: 1 }.intersection(frame.area());
            let skip = range.series.len().saturating_sub(spark.width as usize);
            let spark_data = range.series.iter().skip(skip).map(|b| b.cost_nano_usd.unwrap_or(0).max(0) as u64);
            let sparkline = Sparkline::default().data(spark_data).style(Style::default().fg(theme.text));
            frame.render_widget(sparkline, spark);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(total, Style::default().fg(theme.text)))),
                Rect { x: area.x + (label_w + spark_w) as u16, y: row_y, width: total_w as u16, height: 1 },
            );
        }
        below += 1;
    }
    frame.render_widget(Paragraph::new(tail), Rect { y: area.y + below as u16, height: tail_len as u16, ..area });
    let used = (below + tail_len) as u16;
    Rect { y: area.y + used, height: area.height.saturating_sub(used), ..area }
}

/// The tables and the bucket rows of the shown range, below the graph.
fn tail_rows(range: &TokenRangeView, theme: Theme, width: usize) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    rows.push(table_line("model", table_labels(width), "cost", width, theme.header, Modifier::BOLD));
    rows.extend(range.by_model.iter().map(|row| tally_line(&row.key, row, width, theme)));
    rows.push(table_line("seat", table_labels(width), "cost", width, theme.header, Modifier::BOLD));
    rows.extend(range.by_seat.iter().map(|row| tally_line(&row.key, row, width, theme)));
    if !range.by_lane.is_empty() {
        rows.push(table_line("by lane", table_labels(width), "cost", width, theme.header, Modifier::BOLD));
        rows.extend(range.by_lane.iter().map(|row| tally_line(lane_label(&row.key), row, width, theme)));
    }
    if !range.series.is_empty() {
        rows.push(heading_line(bucket_heading(range.bucket_ms), width, theme));
        rows.extend(bar_rows(&range.series, width, theme));
    }
    rows
}

/// The heading over the bucket rows, named by the bucket width in milliseconds.
fn bucket_heading(bucket_ms: u64) -> &'static str {
    match bucket_ms {
        300_000 => "per 5 min (UTC)",
        3_600_000 => "per hour (UTC)",
        86_400_000 => "per day (UTC)",
        _ => "per bucket (UTC)",
    }
}

/// Cache reads over every prompt token, as frank usage prints it. Zero when there is no prompt.
pub(crate) fn hit_rate(row: &TokenRow) -> f64 {
    cache_percent(row.input, row.cache_read, row.cache_write)
}

fn cache_percent(input: u64, cache_read: u64, cache_write: u64) -> f64 {
    let prompt = input + cache_read + cache_write;
    if prompt == 0 {
        0.0
    } else {
        100.0 * cache_read as f64 / prompt as f64
    }
}

/// The cache hit rate of each provider, each followed by its models indented under it. A model key's
/// provider is the part before its first '/', and a provider's rate is its models' cache reads over
/// their prompt tokens added together. The `other` row `fold_rest` makes past the row cap is no provider:
/// it gets one line of its own, after the providers.
fn cache_rows(models: &[TokenRow], width: usize, theme: Theme) -> Vec<Line<'static>> {
    let mut providers: Vec<(&str, Vec<&TokenRow>)> = Vec::new();
    let mut other = None;
    for row in models {
        if row.key == "other" {
            other = Some(row);
            continue;
        }
        let provider = row.key.split_once('/').map_or("unknown", |(provider, _)| provider);
        match providers.iter_mut().find(|(name, _)| *name == provider) {
            Some((_, rows)) => rows.push(row),
            None => providers.push((provider, vec![row])),
        }
    }
    let mut lines = Vec::new();
    for (provider, rows) in &providers {
        let (input, cache_read, cache_write) = rows
            .iter()
            .fold((0u64, 0u64, 0u64), |(input, read, write), row| (input + row.input, read + row.cache_read, write + row.cache_write));
        lines.push(cache_line(provider, cache_percent(input, cache_read, cache_write), "", theme.text, width));
        for row in rows {
            let model = row.key.split_once('/').map_or(row.key.as_str(), |(_, model)| model);
            lines.push(cache_line(model, hit_rate(row), "  ", theme.dim, width));
        }
    }
    if let Some(row) = other {
        lines.push(cache_line("other", hit_rate(row), "", theme.text, width));
    }
    lines
}

/// One cache rate row: the name, indented by `indent`, then its rate to one decimal place.
fn cache_line(name: &str, percent: f64, indent: &str, color: Color, width: usize) -> Line<'static> {
    Line::from(Span::styled(kit::clip(&format!("{indent}{name} {percent:.1}%"), width), Style::default().fg(color)))
}

fn table_labels(width: usize) -> Vec<String> {
    number_labels(layout(width)).into_iter().map(str::to_owned).collect()
}

/// The lane part of a `<parent>#<child>` lane key, or the key itself.
fn lane_label(key: &str) -> &str {
    key.rsplit_once('#').map_or(key, |(_, lane)| lane)
}

/// Cost text: the panel's cost rule, `usage::cost_text`, applied to a nano-dollar count.
fn cost_text(nano: Option<i64>) -> String {
    match nano {
        None => "n/a".to_owned(),
        Some(n) => super::cost_text(n as f64 / 1e9),
    }
}

fn tally_line(key: &str, row: &TokenRow, width: usize, theme: Theme) -> Line<'static> {
    let all = [row.calls, row.input, row.output, row.cache_read, row.cache_write, row.reasoning].map(format_tokens_u64);
    let numbers = match layout(width) {
        Layout::Wide => all.to_vec(),
        Layout::Narrow(n) => all[1..1 + n].to_vec(),
    };
    let cost = cost_text(row.paid_cost_nano_usd);
    let text = columns(key, numbers, &cost, width);
    Line::from(Span::styled(text, Style::default().fg(theme.text)))
}

fn heading_line(text: &str, width: usize, theme: Theme) -> Line<'static> {
    Line::from(Span::styled(
        kit::clip(text, width),
        Style::default().fg(theme.header).add_modifier(Modifier::BOLD),
    ))
}

/// One bar per row, each as a share of the largest total in `bars`.
fn bar_rows(buckets: &[TokenBucketView], width: usize, theme: Theme) -> Vec<Line<'static>> {
    let peak = buckets.iter().map(|bucket| bucket.total).max().unwrap_or(0);
    buckets
        .iter()
        .map(|bucket| {
            let fraction = if peak == 0 { 0.0 } else { bucket.total as f64 / peak as f64 };
            bar_line(&bucket.label, fraction, bucket.total, width, theme)
        })
        .collect()
}

/// A label in the key column, a bar, then the total in the first number column.
fn bar_line(label: &str, fraction: f64, total: u64, width: usize, theme: Theme) -> Line<'static> {
    let key_width = key_width(width);
    let label = kit::clip(label, key_width);
    let pad = " ".repeat(key_width.saturating_sub(kit::cell_width(&label)));
    let style = Style::default().fg(theme.text);
    let mut spans = vec![Span::styled(format!("{label}{pad} "), style)];
    spans.extend(kit::bar(fraction, BAR_WIDTH, &kit::HEAT).spans);
    spans.push(Span::styled(format!(" {:>NUM_WIDTH$}", format_tokens_u64(total)), style));
    Line::from(spans)
}

fn table_line(key: &str, labels: Vec<String>, cost: &str, width: usize, color: ratatui::style::Color, modifier: Modifier) -> Line<'static> {
    let text = columns(key, labels, cost, width);
    Line::from(Span::styled(text, Style::default().fg(color).add_modifier(modifier)))
}

/// Cells the key column takes: what the number and cost columns leave of `width`.
fn key_width(width: usize) -> usize {
    width.saturating_sub(fixed_width(layout(width))).max(1)
}

/// One table line: the key, the number columns right-aligned, then the cost, clipped to `width`.
fn columns(key: &str, numbers: Vec<String>, cost: &str, width: usize) -> String {
    let key_width = key_width(width);
    let key = kit::clip(key, key_width);
    let mut line = format!("{key}{}", " ".repeat(key_width.saturating_sub(kit::cell_width(&key))));
    for number in numbers {
        line.push_str(&format!(" {number:>NUM_WIDTH$}"));
    }
    let cost_cells = cost_width(layout(width));
    line.push_str(&format!(" {cost:>cost_cells$}"));
    kit::clip(&line, width)
}

