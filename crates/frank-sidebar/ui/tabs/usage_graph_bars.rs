//! The Usage tab's bar graphs. Graph A is the stacked columns: one column per model, most used first
//! (the default), or one per bucket of the shown range. Each column is stacked bottom up in the four
//! segment colours, drawn on one scale with a labelled y-axis, the labels under the columns and the
//! legend. Graph C, grouped bars, is one group per model drawn by BarChart. Both use the segment colours
//! of the legend.

use std::cmp::Reverse;
use std::collections::HashSet;

use ratatui::buffer::Buffer;
use ratatui::layout::{Direction, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Bar, BarChart, BarGroup, Paragraph, Widget};

use super::{format_tokens_u64, Theme};
use crate::ui::config::{TokenRangeView, TokenRow};
use crate::ui::kit;

/// Segment colours in segment order: input, output, cache read, cache write.
pub(crate) const PALETTE: [Color; 4] = [
    Color::Indexed(117),
    Color::Indexed(78),
    Color::Indexed(216),
    Color::Indexed(177),
];
const SEGMENT_NAMES: [&str; 4] = ["input", "output", "cache read", "cache write"];
/// The segment the no-cache step leaves out.
const CACHE_READ: usize = 2;
/// Plot rows of graph A. A row is 8 levels (eighths), so a column is `LEVELS` levels tall at most.
const PLOT_ROWS: usize = 8;
const LEVELS: u64 = 8 * PLOT_ROWS as u64;
/// Cells between two columns. A bucket column is at most `BUCKET_COLUMN` cells wide. A model column is as wide
/// as its widest label, but at least `MODEL_COLUMN` and at most the free width (see `model_columns`).
const GAP: usize = 1;
const BUCKET_COLUMN: usize = 6;
const MODEL_COLUMN: usize = 10;
/// Cells between two bucket labels. A bucket label holds a space of its own (`11-19 15:00`), so one
/// cell between two labels reads as one run of text.
const BUCKET_LABEL_GAP: usize = 2;
/// Cells the y-axis takes beside its labels: a space and the axis line.
const AXIS: usize = 2;
/// Rows graph C takes per model: four bars, then the group label row. With `bar_width` 1,
/// `bar_gap` 0 and `group_gap` 1, `render_horizontal` advances 4 bar rows plus the group gap row
/// per group, and draws the group label on that gap row. The last group needs its label row too.
const GROUPED_ROWS: usize = 5;

/// What one column of graph A stands for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Per {
    Model,
    Bucket,
}

/// Graph A's lines for `range` at `width` cells: the column chart, the empty line when no column holds a
/// token, or no line at all when the y-axis takes the whole width.
pub(super) fn stacked_lines(range: &TokenRangeView, per: Per, no_cache: bool, width: usize, theme: Theme) -> Vec<Line<'static>> {
    match plan(range, per, no_cache, width) {
        Plan::Empty => vec![empty_line(range, theme)],
        Plan::Narrow => Vec::new(),
        Plan::Columns(columns) => columns.lines(no_cache, theme),
    }
}

/// The total graph A draws against: the largest column in the shown mode, over every column of `per`.
pub(super) fn peak(range: &TokenRangeView, per: Per, no_cache: bool) -> u64 {
    items(range, per, no_cache).iter().map(|(sections, _)| total(sections)).max().unwrap_or(0)
}

/// Graph C's height: `GROUPED_ROWS` rows per model (see `GROUPED_ROWS`), then the legend row.
/// One dim row when there are no models.
pub(super) fn grouped_height(range: &TokenRangeView, _width: usize) -> usize {
    if range.by_model.is_empty() {
        1
    } else {
        GROUPED_ROWS * range.by_model.len() + 1
    }
}

/// Graph C: one group of four bars per model, scaled to the largest bar, then the legend row.
pub(super) fn grouped_draw(buf: &mut Buffer, area: Rect, range: &TokenRangeView, theme: Theme) {
    if range.by_model.is_empty() {
        Paragraph::new(empty_line(range, theme)).render(area, buf);
        return;
    }
    let groups: Vec<BarGroup<'_>> = range
        .by_model
        .iter()
        .map(|row| BarGroup::with_label(row.key.as_str(), grouped_bars(row)))
        .collect();
    let chart = BarChart::grouped(groups)
        .direction(Direction::Horizontal)
        .bar_width(1)
        .bar_gap(0)
        .group_gap(1)
        .label_style(Style::default().fg(theme.text));
    let chart_area = Rect {
        height: area.height.saturating_sub(1),
        ..area
    };
    chart.render(chart_area, buf);
    let legend_area = Rect {
        y: area.y + chart_area.height,
        height: area.height.min(1),
        ..area
    };
    Paragraph::new(legend_line(theme, false)).render(legend_area, buf);
}

/// What graph A draws for one range at one width.
enum Plan {
    /// No column holds a token.
    Empty,
    /// The y-axis takes the whole width, or no column fits.
    Narrow,
    Columns(Columns),
}

/// The column chart's layout, computed once from the range and the width.
struct Columns {
    /// The top and middle y-axis ticks: the scale's peak and half of it, in the compact token form.
    top: String,
    mid: String,
    /// Cells the tick labels take, right-aligned.
    label_width: usize,
    /// Cells one column takes, and the cells from one column's start to the next.
    column_width: usize,
    pitch: usize,
    /// Cells the labels keep between them.
    label_gap: usize,
    /// The drawn columns, left to right, as their section edges (see `edges`).
    columns: Vec<[u64; 5]>,
    /// The label of each drawn column: a bucket's time, or a model's name fitted and centred in its column.
    labels: Vec<String>,
    /// The note under the labels when columns are left out.
    note: Option<String>,
}

/// The layout of graph A. Every column is drawn against the largest column of the shown mode, so the
/// scale is the range's, not the drawn columns'. Buckets keep the newest that fit; models keep the most
/// used that fit, and the note says how many are left out.
fn plan(range: &TokenRangeView, per: Per, no_cache: bool, width: usize) -> Plan {
    let items = items(range, per, no_cache);
    let peak = items.iter().map(|(sections, _)| total(sections)).max().unwrap_or(0);
    if peak == 0 {
        return Plan::Empty;
    }
    let top = format_tokens_u64(peak);
    let mid = format_tokens_u64(peak / 2);
    let label_width = kit::cell_width(&top).max(kit::cell_width(&mid));
    let plot_width = width.saturating_sub(label_width + AXIS);
    if plot_width == 0 {
        return Plan::Narrow;
    }
    let count = items.len();
    let (drawn, column_width, label_gap, labels) = match per {
        Per::Bucket => {
            let fit = (plot_width + GAP) / count;
            let (column_width, drawn) = if fit >= 2 {
                ((fit - GAP).min(BUCKET_COLUMN), count)
            } else {
                (1, ((plot_width + GAP) / (1 + GAP)).min(count))
            };
            let labels = items[count - drawn..].iter().map(|(_, label)| label.clone()).collect();
            (drawn, column_width, BUCKET_LABEL_GAP, labels)
        }
        Per::Model => match model_columns(&items, plot_width) {
            Some((drawn, column_width, labels)) => (drawn, column_width, GAP, labels),
            None => return Plan::Narrow,
        },
    };
    let shown = match per {
        Per::Bucket => &items[count - drawn..],
        Per::Model => &items[..drawn],
    };
    Plan::Columns(Columns {
        top,
        mid,
        label_width,
        column_width,
        pitch: column_width + GAP,
        label_gap,
        columns: shown.iter().map(|(sections, _)| edges(*sections, peak)).collect(),
        labels,
        note: (drawn < count).then(|| match per {
            Per::Bucket => format!("newest {drawn} of {count}"),
            Per::Model => format!("+{} more models", count - drawn),
        }),
    })
}

/// The model columns that fit `plot_width`: as many of the most used models as their labels allow. A label is
/// the model's name without its provider and without the family word its names share (`family_dropped`). A
/// column is as wide as its widest label, at least `MODEL_COLUMN` and at most the free width, so a label is
/// widened into free width before it is cut. A label still too wide is cut at a `-` (`fit_label`). When a label
/// cannot fit, or two would read the same, one model fewer is drawn and the note counts it. Returns the models
/// drawn, the column width and the labels centred in it.
fn model_columns(items: &[([u64; 4], String)], plot_width: usize) -> Option<(usize, usize, Vec<String>)> {
    (1..=items.len()).rev().find_map(|drawn| {
        let free = ((plot_width + GAP) / drawn).checked_sub(GAP)?;
        let bare: Vec<&str> = items[..drawn].iter().map(|(_, key)| model_name(key)).collect();
        // Two providers serving one model name would share a label, so such models keep their provider.
        let distinct_bare: HashSet<&str> = bare.iter().copied().collect();
        let names: Vec<&str> = if distinct_bare.len() == bare.len() {
            bare
        } else {
            items[..drawn].iter().map(|(_, key)| key.as_str()).collect()
        };
        let names = family_dropped(&names);
        let widest = names.iter().map(|name| kit::cell_width(name)).max().unwrap_or(0);
        let column = free.min(MODEL_COLUMN.max(widest));
        let labels: Vec<String> = names.iter().map(|name| fit_label(name, column)).collect::<Option<_>>()?;
        let distinct: HashSet<&String> = labels.iter().collect();
        (distinct.len() == labels.len())
            .then(|| (drawn, column, labels.iter().map(|label| centred(label, column)).collect()))
    })
}

/// A model's name without its provider: the part after the first `/`, so a vendor-prefixed model keeps its vendor.
fn model_name(key: &str) -> &str {
    key.split_once('/').map_or(key, |(_, name)| name)
}

/// The names with the family word they share dropped: the first word, up to a `-`, that two or more names start
/// with, when each of those names keeps a rest that starts with a letter and the names stay distinct.
/// `claude-opus-4-5` and `claude-sonnet-4-5` become `opus-4-5` and `sonnet-4-5`; `gpt-5` and `gpt-5-mini` keep
/// their words, since their rests are `5` and `5-mini`.
fn family_dropped<'a>(names: &[&'a str]) -> Vec<&'a str> {
    for word in names.iter().filter_map(|name| name.split_once('-').map(|(word, _)| word)) {
        let prefix = format!("{word}-");
        let members = names.iter().filter(|name| name.starts_with(&prefix)).count();
        let rests_are_words = names
            .iter()
            .filter_map(|name| name.strip_prefix(prefix.as_str()))
            .all(|rest| rest.starts_with(|c: char| c.is_ascii_alphabetic()));
        if members < 2 || !rests_are_words {
            continue;
        }
        let stripped: Vec<&'a str> = names
            .iter()
            .map(|&name| name.strip_prefix(prefix.as_str()).unwrap_or(name))
            .collect();
        let distinct: HashSet<&str> = stripped.iter().copied().collect();
        if distinct.len() == stripped.len() {
            return stripped;
        }
    }
    names.to_vec()
}

/// `name` when it fits `width` cells, else its longest prefix that ends before a `-`, with `…` where the dash
/// was. `None` when no such prefix fits.
fn fit_label(name: &str, width: usize) -> Option<String> {
    if kit::cell_width(name) <= width {
        return Some(name.to_owned());
    }
    name.match_indices('-')
        .rev()
        .map(|(at, _)| format!("{}\u{2026}", &name[..at]))
        .find(|label| kit::cell_width(label) <= width)
}

/// Each column of `per` with its sections in the shown mode, in drawing order. A bucket is oldest first.
/// A model is ordered by its total tokens, most used first, whatever the mode.
fn items(range: &TokenRangeView, per: Per, no_cache: bool) -> Vec<([u64; 4], String)> {
    match per {
        Per::Bucket => range
            .series
            .iter()
            .map(|bucket| {
                let sections = [bucket.input, bucket.output, bucket.cache_read, bucket.cache_write];
                (shown(sections, no_cache), bucket.label.clone())
            })
            .collect(),
        Per::Model => {
            let mut models: Vec<&TokenRow> = range.by_model.iter().collect();
            models.sort_by_key(|row| Reverse(total(&segments(row))));
            models
                .into_iter()
                .map(|row| (shown(segments(row), no_cache), row.key.clone()))
                .collect()
        }
    }
}

impl Columns {
    fn drawn(&self) -> usize {
        self.columns.len()
    }

    fn lines(&self, no_cache: bool, theme: Theme) -> Vec<Line<'static>> {
        let tick = Style::default().fg(theme.dim);
        let axis = Style::default().fg(theme.line);
        let plot = self.drawn() * self.pitch - GAP;
        let margin = " ".repeat(self.label_width + AXIS);
        let mut lines = Vec::new();
        for row in 0..PLOT_ROWS {
            let label = if row == 0 {
                self.top.as_str()
            } else if row == PLOT_ROWS / 2 {
                self.mid.as_str()
            } else {
                ""
            };
            let level = 8 * (PLOT_ROWS - 1 - row) as u64;
            let mut spans = vec![
                Span::styled(format!("{label:>w$}", w = self.label_width), tick),
                Span::styled(" │", axis),
            ];
            for (index, edges) in self.columns.iter().enumerate() {
                if index > 0 {
                    spans.push(Span::raw(" ".repeat(GAP)));
                }
                spans.push(match glyph(edges, level) {
                    Some(glyph) => {
                        let mut style = Style::default().fg(PALETTE[glyph.fg]);
                        if let Some(bg) = glyph.bg {
                            style = style.bg(PALETTE[bg]);
                        }
                        Span::styled(kit::SPARK_GLYPHS[glyph.fill as usize - 1].repeat(self.column_width), style)
                    }
                    None => Span::raw(" ".repeat(self.column_width)),
                });
            }
            lines.push(Line::from(spans));
        }
        // The baseline is the top eighth of its row, the line the columns' bottoms stand on.
        lines.push(Line::from(vec![
            Span::styled(format!("{:>w$}", 0, w = self.label_width), tick),
            Span::styled(format!(" └{}", "▔".repeat(plot)), axis),
        ]));
        // A label starts at its column and steps over the labels it would touch.
        let longest = self.labels.iter().map(|label| kit::cell_width(label)).max().unwrap_or(0);
        let step = (longest + self.label_gap).div_ceil(self.pitch);
        let mut text = vec![' '; plot];
        for (index, label) in self.labels.iter().enumerate().step_by(step) {
            let start = index * self.pitch;
            if start + kit::cell_width(label) <= plot {
                for (cell, ch) in text[start..].iter_mut().zip(label.chars()) {
                    *cell = ch;
                }
            }
        }
        lines.push(Line::from(vec![
            Span::raw(margin.clone()),
            Span::styled(text.into_iter().collect::<String>(), tick),
        ]));
        if let Some(note) = &self.note {
            lines.push(Line::from(Span::styled(format!("{margin}{note}"), tick)));
        }
        lines.push(legend_line(theme, no_cache));
        lines
    }
}

/// `label` centred in `width` cells.
fn centred(label: &str, width: usize) -> String {
    let pad = width.saturating_sub(kit::cell_width(label)) / 2;
    format!("{}{label}", " ".repeat(pad))
}

/// The sections a column draws. The no-cache step zeroes cache read, so that section draws nothing and
/// the scale is the other three.
fn shown(mut sections: [u64; 4], no_cache: bool) -> [u64; 4] {
    if no_cache {
        sections[CACHE_READ] = 0;
    }
    sections
}

fn total(sections: &[u64; 4]) -> u64 {
    sections.iter().fold(0, |sum, &value| sum.saturating_add(value))
}

/// `value` of `whole`, in levels of `height`, rounded to the nearest level.
fn share(value: u64, whole: u64, height: u64) -> u64 {
    let (value, whole, height) = (u128::from(value), u128::from(whole), u128::from(height));
    ((value * height + whole / 2) / whole) as u64
}

/// The section edges of one column, in levels from the baseline: `edges[k]` is where the first `k` sections
/// end, so section `k` fills `edges[k + 1] - edges[k]` levels. The column is `share(total, peak, LEVELS)`
/// levels tall, at least one. Each edge starts at the nearest level of its exact position, so every section is
/// within a level of its height. Then the terminal's limit applies: a cell shows two colours (see `leave_out`).
fn edges(sections: [u64; 4], peak: u64) -> [u64; 5] {
    let total = total(&sections);
    if total == 0 {
        return [0; 5];
    }
    let height = share(total, peak, LEVELS).max(1);
    let mut edges = [0u64; 5];
    let mut sum = 0;
    for (edge, value) in edges[1..].iter_mut().zip(sections) {
        sum += value;
        *edge = share(sum, total, height);
    }
    // A non-zero section that rounds to nothing takes a level from the largest section, when that section
    // still rounds to within a level of its height and every cell still shows two colours.
    let largest = (0..4).max_by_key(|&k| (sections[k], Reverse(k))).unwrap_or(0);
    for section in 0..4 {
        if sections[section] == 0 || edges[section + 1] > edges[section] {
            continue;
        }
        let drawn = edges[largest + 1] - edges[largest];
        if u128::from(drawn) * u128::from(total) < u128::from(sections[largest]) * u128::from(height) {
            continue;
        }
        let mut moved = edges;
        if largest > section {
            for edge in &mut moved[section + 1..=largest] {
                *edge += 1;
            }
        } else {
            for edge in &mut moved[largest + 1..=section] {
                *edge -= 1;
            }
        }
        if shows_two(&moved) {
            edges = moved;
        }
    }
    for floor in (0..height).step_by(8) {
        let ceiling = (floor + 8).min(height);
        let allowed = if ceiling - floor == 8 { 2 } else { 1 };
        while sections_in(&edges, floor, ceiling).count() > allowed {
            let thinnest = sections_in(&edges, floor, ceiling)
                .min_by_key(|&k| edges[k + 1].min(ceiling) - edges[k].max(floor))
                .unwrap_or(0);
            leave_out(&mut edges, &sections, thinnest, floor, ceiling);
        }
    }
    edges
}

/// The sections with some height inside the cell `floor..ceiling`.
fn sections_in(edges: &[u64; 5], floor: u64, ceiling: u64) -> impl Iterator<Item = usize> + '_ {
    (0..4).filter(move |&k| edges[k] < edges[k + 1] && edges[k] < ceiling && edges[k + 1] > floor)
}

/// Whether every cell of a column with these edges shows at most two sections, and its partial top cell one.
fn shows_two(edges: &[u64; 5]) -> bool {
    let height = edges[4];
    (0..height).step_by(8).all(|floor| {
        let ceiling = (floor + 8).min(height);
        let allowed = if ceiling - floor == 8 { 2 } else { 1 };
        sections_in(edges, floor, ceiling).count() <= allowed
    })
}

/// Leaves section `k` out of the cell `floor..ceiling`: its part of the cell goes to the section beside it in
/// the cell, and every edge between them moves with it. The part is never more than the cell's thinnest section
/// (see `edges`). Each call takes one section out of the cell, so the cell's count falls by one.
fn leave_out(edges: &mut [u64; 5], sections: &[u64; 4], k: usize, floor: u64, ceiling: u64) {
    let below = (0..k).rev().find(|&j| edges[j] < edges[j + 1]);
    let above = (k + 1..4).find(|&j| edges[j] < edges[j + 1]);
    match (edges[k] > floor, edges[k + 1] < ceiling) {
        // It starts inside the cell and runs past its top: the section below takes the part from its bottom up.
        (true, false) => {
            let below = below.expect("a section above the baseline has one below it with height");
            edges[below + 1..=k].fill(ceiling);
        }
        // It ends inside the cell and starts at or below its bottom: the section above takes the part from the floor.
        (false, true) => {
            let above = above.expect("a section below the top has one above it with height");
            edges[k + 1..=above].fill(floor);
        }
        // It lies inside the cell: it collapses onto its bottom, to the section above, or onto its top, to the
        // section below, whichever is the larger.
        (true, true) => {
            let below = below.expect("a section above the baseline has one below it with height");
            let (bottom, top) = (edges[k], edges[k + 1]);
            match above {
                Some(above) if sections[above] > sections[below] => edges[k + 1..=above].fill(bottom),
                _ => edges[below + 1..=k].fill(top),
            }
        }
        (false, false) => unreachable!("a section that covers its cell is the only one in it"),
    }
}

/// One cell of a column: the lower `fill` eighths are `fg`, and the rest of the cell is `bg` when it is set.
struct Glyph {
    fill: u64,
    fg: usize,
    bg: Option<usize>,
}

/// The glyph of the cell whose bottom is `level` levels up, or `None` when the column stands below it.
/// A cell the column fills takes its two sections as its lower and upper colours, so a thin section keeps
/// its true height. A cell the column ends in takes its one section (see `edges`).
fn glyph(edges: &[u64; 5], level: u64) -> Option<Glyph> {
    let top = edges[4];
    if top <= level {
        return None;
    }
    let fill = (top - level).min(8);
    let end = level + fill;
    let mut parts = [(0u64, 0usize); 4];
    let mut count = 0;
    for (section, bounds) in edges.windows(2).enumerate() {
        let overlap = bounds[1].min(end).saturating_sub(bounds[0].max(level));
        if overlap > 0 {
            parts[count] = (overlap, section);
            count += 1;
        }
    }
    let parts = &parts[..count];
    let (lowest, highest) = (parts.first()?, parts.last()?);
    if parts.len() == 1 {
        Some(Glyph { fill, fg: lowest.1, bg: None })
    } else {
        Some(Glyph { fill: lowest.0, fg: lowest.1, bg: Some(highest.1) })
    }
}

/// Graph C's four bars for one model, each coloured by segment and labelled with its tokens.
fn grouped_bars(row: &TokenRow) -> Vec<Bar<'static>> {
    segments(row)
        .into_iter()
        .zip(PALETTE)
        .map(|(value, color)| {
            Bar::new(value)
                .style(Style::default().fg(color))
                .text_value(format_tokens_u64(value))
        })
        .collect()
}

/// Segment tokens of a model in segment order.
fn segments(row: &TokenRow) -> [u64; 4] {
    [row.input, row.output, row.cache_read, row.cache_write]
}

/// The legend row: each segment's swatch in its colour, then its name. The no-cache step leaves out cache read.
fn legend_line(theme: Theme, no_cache: bool) -> Line<'static> {
    let mut spans = Vec::new();
    for (index, (name, color)) in SEGMENT_NAMES.into_iter().zip(PALETTE).enumerate() {
        if no_cache && index == CACHE_READ {
            continue;
        }
        spans.push(Span::styled("■ ", Style::default().fg(color)));
        spans.push(Span::styled(format!("{name}  "), Style::default().fg(theme.text)));
    }
    Line::from(spans)
}

/// The line a range with no bucket to draw shows. It says `no calls` only when the range has no calls;
/// a range with calls and no tokens (a zero-token call set) says `no tokens`.
fn empty_line(range: &TokenRangeView, theme: Theme) -> Line<'static> {
    let what = if range.totals.calls == 0 { "calls" } else { "tokens" };
    Line::from(Span::styled(
        format!("no {what} in {}", range.label),
        Style::default().fg(theme.dim),
    ))
}
