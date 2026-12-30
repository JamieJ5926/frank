use std::{
    borrow::Cow,
    sync::{Mutex, PoisonError},
};

use crossterm::event::KeyCode;
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

use crate::ui::{
    device_view::{BoxData, DevicesView},
    kit,
};

fn text(text: impl Into<String>, color: Color) -> Span<'static> {
    Span::styled(text.into(), Style::default().fg(color))
}
/// The gate text colour and the warm and ok meter colours on a device line.
const GATE: Color = Color::Rgb(215, 135, 255);
const METER_WARM: Color = Color::Rgb(255, 215, 95);
const METER_OK: Color = Color::Rgb(135, 215, 135);

/// The meter colour for a fraction: green below 60%, warm to 85%, hot above.
fn meter_color(fraction: f64) -> Color {
    if fraction >= 0.85 {
        kit::ALERT
    } else if fraction >= 0.6 {
        METER_WARM
    } else {
        METER_OK
    }
}

/// One meter on a device line: the label, the bar and a right-aligned percent. An absent reading shows
/// `n/a` padded to the same width, with no bar and no `%`.
fn meter(label: &str, reading: Option<f64>, cells: usize) -> Vec<Span<'static>> {
    let mut spans = vec![text(format!("{label} "), kit::MUTE)];
    let Some(fraction) = reading else {
        let width = if cells > 0 { cells + 5 } else { 4 };
        spans.push(text(format!("{:<width$}", "n/a", width = width), kit::DIM));
        return spans;
    };
    let colour = meter_color(fraction);
    if cells > 0 {
        let scaled = (fraction.clamp(0.0, 1.0) * cells as f64).round() as usize;
        let filled = if fraction > 0.0 { scaled.clamp(1, cells) } else { 0 };
        spans.push(text("━".repeat(filled), colour));
        spans.push(text("╌".repeat(cells - filled), kit::REMAINDER));
        spans.push(Span::raw(" "));
    }
    spans.push(text(format!("{:>3}%", (fraction.clamp(0.0, 1.0) * 100.0).round() as i64), colour));
    spans
}

/// One framed box: title and right text on the top rule, `body` clipped to the inner width.
fn framed(title: &str, right: &str, title_color: Color, stroke: Color, body: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    let inner = width.saturating_sub(4);
    let rule = width.saturating_sub(kit::cell_width(title) + kit::cell_width(right) + 7);
    let frame = Style::default().fg(stroke);
    let mut lines = vec![Line::from(vec![
        Span::styled("╭─ ", frame),
        Span::styled(title.to_owned(), Style::default().fg(title_color).add_modifier(Modifier::BOLD)),
        Span::styled(format!(" {} {right} ─╮", "─".repeat(rule.saturating_sub(1))), frame),
    ])];
    for row in body {
        let mut spans = vec![Span::styled("│ ", frame)];
        spans.extend(kit::fit_line(row, inner).spans);
        spans.push(Span::styled(" │", frame));
        lines.push(kit::fit_line(Line::from(spans), width));
    }
    lines.push(Line::from(Span::styled(format!("╰{}╯", "─".repeat(width.saturating_sub(2))), frame)));
    lines
}

/// The narrowest the name column on a device line gets: the mockup's `fit(name, 9)`. [`name_cells`]
/// widens it for longer names.
const NAME_CELLS: usize = 9;

/// The bar cells on a device line at a panel width: `(width - 50) / 3`, capped at 12, and 0 (no bar) under 3.
fn bar_cells(width: usize) -> usize {
    let cells = (width.saturating_sub(50) / 3).min(12);
    if cells < 3 { 0 } else { cells }
}

/// The name column's cells for a view at `width`: the longest label plus one space, no wider than what the
/// widest rest of a row (meters and gate) leaves, and never under [`NAME_CELLS`].
fn name_cells(view: &DevicesView, width: usize) -> usize {
    let longest = view.boxes.iter().map(|d| kit::cell_width(&device_label(d)) + 1).max().unwrap_or(0);
    let rest = view.boxes.iter().map(|d| device_line(d, width, NAME_CELLS).width() - NAME_CELLS).max().unwrap_or(0);
    longest.min(width.saturating_sub(rest)).max(NAME_CELLS)
}

/// One line per device as the mockup draws it: the name (`⌂` after this machine's) fitted to `name_cells`
/// (the view's [`name_cells`], so rows align), then
/// the cpu, mem and gpu bars and the gate's running count. The bars take [`bar_cells`] at `width`.
/// The feed sends no queued gate count, so the gate shows its running count only. An unreachable device
/// reads `n/a` for every meter; its error and last ok time follow on their own lines.
fn device_line(d: &BoxData, width: usize, name_cells: usize) -> Line<'static> {
    device_line_cells(d, name_cells, bar_cells(width), "  ", 3)
}

/// The gate field on a device line: `gate <running>` when a slot is held, `gate idle` with none, and
/// `gate n/a` for a device that sends no gate slots or cannot be reached.
fn gate_field(d: &BoxData) -> (String, Color) {
    let live = d.reachable;
    match d.gate_slots {
        Some((used, _)) if live && used > 0 => (format!("gate {used}"), GATE),
        Some(_) if live => ("gate idle".to_owned(), kit::DIM),
        _ => ("gate n/a".to_owned(), kit::DIM),
    }
}

/// The device name with this machine's ` ⌂` appended.
fn device_label(d: &BoxData) -> Cow<'_, str> {
    if d.subtitle == "this device" { format!("{} ⌂", d.name).into() } else { d.name.as_str().into() }
}

/// [`device_label`] fitted to `name_cells` as the mockup's `fit` does: cut, then padded to the full width.
fn device_name(d: &BoxData, name_cells: usize) -> String {
    let name = device_label(d);
    let cut = kit::clip(&name, name_cells);
    let pad = name_cells.saturating_sub(kit::cell_width(&cut));
    format!("{cut}{}", " ".repeat(pad))
}

/// [`device_line`]'s fields at a given name width, bar size and gap between meters: the name fitted to
/// `name_cells`, the first `meters` of the cpu, mem and gpu meters, and the whole gate field.
/// [`device_line`] calls it with [`bar_cells`] at its width, two spaces and all three meters.
fn device_line_cells(d: &BoxData, name_cells: usize, cells: usize, gap: &'static str, meters: usize) -> Line<'static> {
    let mut spans = vec![text(device_name(d, name_cells), kit::device_color(&d.name))];
    let live = d.reachable;
    let cpu = if live { d.cpu_hist.last().copied() } else { None };
    let mem = if live { d.mem.filter(|(_, total)| *total > 0.0).map(|(used, total)| used / total) } else { None };
    let gpu = if live { d.gpu.as_ref().map(|gpu| gpu.util) } else { None };
    for (index, (label, reading)) in [("cpu", cpu), ("mem", mem), ("gpu", gpu)].into_iter().take(meters).enumerate() {
        if index > 0 {
            spans.push(Span::raw(gap));
        }
        spans.extend(meter(label, reading, cells));
    }
    spans.push(Span::raw(gap));
    let (gate, color) = gate_field(d);
    spans.push(text(gate, color));
    Line::from(spans)
}

/// The device lines stack one under another at every width. An unreachable device's error and last ok
/// time sit on lines of their own, so a narrow panel width cannot clip them off the meter line.
fn devices(view: &DevicesView, w: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let name_cells = name_cells(view, w);
    for d in &view.boxes {
        lines.push(device_line(d, w, name_cells));
        if !d.reachable {
            if let Some(error) = &d.error {
                lines.push(Line::from(text(format!("  error: {error}"), kit::ALERT)));
            }
            if let Some(last) = &d.last_ok {
                lines.push(Line::from(text(format!("  last ok {last}"), kit::DIM)));
            }
        }
    }
    lines
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueSort { Waited, Held, Holder, Machine }

impl QueueSort {
    fn label(self) -> &'static str {
        match self {
            Self::Waited => "waited",
            Self::Held => "held",
            Self::Holder => "holder",
            Self::Machine => "machine",
        }
    }
    fn next(self) -> Self {
        match self {
            Self::Waited => Self::Held,
            Self::Held => Self::Holder,
            Self::Holder => Self::Machine,
            Self::Machine => Self::Waited,
        }
    }
    fn prev(self) -> Self {
        match self {
            Self::Waited => Self::Machine,
            Self::Held => Self::Waited,
            Self::Holder => Self::Held,
            Self::Machine => Self::Holder,
        }
    }
}

/// One row of the build queue the host publishes from the daemon feed's `build_queue` section: a
/// holder that waits for a build slot (`waited_secs`) or holds one (`held_secs`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildRow {
    pub holder: String,
    pub command: String,
    pub machine: Option<String>,
    pub waited_secs: Option<u64>,
    pub held_secs: Option<u64>,
    /// Plain words why a waiting row waits; absent for a held row.
    pub reason: Option<String>,
}

/// The build queue the host last handed over: `None` when the document's `build_queue` field was
/// absent, `Some` with that document's whole list otherwise.
static BUILD_QUEUE: Mutex<Option<Vec<BuildRow>>> = Mutex::new(None);

/// Replaces the build queue the build-queue box draws. Replace-all: the host calls this on each
/// feed, with `None` when the document carries no `build_queue`.
pub fn set_build_queue(queue: Option<Vec<BuildRow>>) {
    *BUILD_QUEUE.lock().unwrap_or_else(PoisonError::into_inner) = queue;
}

pub(crate) fn build_queue() -> Option<Vec<BuildRow>> {
    BUILD_QUEUE.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Seconds as `{n}s` under a minute, `{m}m{s:02}s` under an hour, else `{h}h{m:02}m`.
fn secs_text(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, secs % 3600 / 60)
    }
}

#[derive(Clone)]
struct QueueView {
    sort: QueueSort,
    reversed: bool,
    filter: String,
    editing: bool,
}

static QUEUE: Mutex<QueueView> = Mutex::new(QueueView { sort: QueueSort::Waited, reversed: false, filter: String::new(), editing: false });

fn queue_view() -> std::sync::MutexGuard<'static, QueueView> {
    QUEUE.lock().expect("queue view poisoned")
}

/// Whether the build queue's filter line is open, so the pane routes every key to it.
pub fn editing() -> bool {
    QUEUE.lock().expect("queue view poisoned").editing
}

/// The queue's typed filter and whether its line is open, for a design that draws the queue itself.
pub(crate) fn queue_filter() -> (String, bool) {
    let queue = queue_view();
    (queue.filter.clone(), queue.editing)
}

/// Routes a key to the build queue's sort and filter state. Returns true when the key was taken.
pub fn handle_key(key: KeyCode) -> bool {
    let mut queue = QUEUE.lock().expect("queue view poisoned");
    if queue.editing {
        match key {
            KeyCode::Char(c) => queue.filter.push(c),
            KeyCode::Backspace => {
                queue.filter.pop();
            }
            KeyCode::Enter => queue.editing = false,
            KeyCode::Esc => {
                queue.filter.clear();
                queue.editing = false;
            }
            _ => {}
        }
        return true;
    }
    match key {
        KeyCode::Right => queue.sort = queue.sort.next(),
        KeyCode::Left => queue.sort = queue.sort.prev(),
        KeyCode::Char('r') => queue.reversed = !queue.reversed,
        KeyCode::Char('f') => queue.editing = true,
        _ => return false,
    }
    true
}

/// The build queue as a process-list table: one row per ticket the daemon feed's `build_queue`
/// carries, sorted and filtered by the box's keys. When the wire field is absent (`None`), the box
/// names the missing source instead of drawing empty counts.
fn queue_box(width: usize, view: &QueueView) -> Vec<Line<'static>> {
    let arrow = if view.reversed { "↑" } else { "↓" };
    let mut right = String::new();
    let mut body = Vec::new();
    match build_queue() {
        None => body.push(Line::from(text("build queue: no daemon feed", kit::DIM))),
        Some(queue) => {
            let held = queue.iter().filter(|row| row.held_secs.is_some()).count();
            right.push_str(&format!("{held} held · {} queued · ", queue.len() - held));
            body.push(Line::from(queue_header(view)));
            let rows = queue_rows(&queue, view);
            if rows.is_empty() {
                body.push(Line::from(text("no live build tickets", kit::DIM)));
            }
            for row in rows {
                body.push(Line::from(Span::raw(queue_line(row))));
            }
        }
    }
    right.push_str(&format!("‹ sort {} {arrow} ›", view.sort.label()));
    if view.editing || !view.filter.is_empty() {
        right.push_str(" · filter ");
        right.push_str(&view.filter);
        if view.editing {
            right.push('_');
        }
    }
    framed("build queue", &right, kit::HEADER, kit::LINE, body, width)
}

/// The queue box's column headers, the sorted column in the header colour.
fn queue_header(view: &QueueView) -> Vec<Span<'static>> {
    let columns = [
        (Some(QueueSort::Holder), format!("{:<18}", "holder")),
        (None, format!("{:<22}", "command")),
        (Some(QueueSort::Machine), format!("{:<12}", "machine")),
        (Some(QueueSort::Waited), format!("{:>8}", "waited")),
        (Some(QueueSort::Held), format!("{:>8}", "held")),
        (None, " reason".to_owned()),
    ];
    columns
        .into_iter()
        .map(|(sort, cell)| {
            let style = if sort == Some(view.sort) {
                Style::default().fg(kit::HEADER).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(kit::MUTE)
            };
            Span::styled(cell, style)
        })
        .collect()
}

/// The queue's rows kept by `view.filter` ([`keeps`]) in the order `view.sort` picks: longest waited or held first, and `view.reversed`
/// flips the order.
fn queue_rows<'a>(queue: &'a [BuildRow], view: &QueueView) -> Vec<&'a BuildRow> {
    let needle = view.filter.to_lowercase();
    let mut rows: Vec<&BuildRow> = queue
        .iter()
        .filter(|row| keeps(row, &needle))
        .collect();
    rows.sort_by(|a, b| {
        let order = match view.sort {
            QueueSort::Waited => b.waited_secs.cmp(&a.waited_secs),
            QueueSort::Held => b.held_secs.cmp(&a.held_secs),
            QueueSort::Holder => a.holder.cmp(&b.holder),
            QueueSort::Machine => a.machine.cmp(&b.machine),
        };
        if view.reversed { order.reverse() } else { order }
    });
    rows
}

/// Whether the filter keeps `row`: `needle`, in lower case, is empty or a substring of the holder, command or
/// machine, whatever their case.
pub(crate) fn keeps(row: &BuildRow, needle: &str) -> bool {
    needle.is_empty() || search_text(row).contains(needle)
}

fn search_text(row: &BuildRow) -> String {
    format!(
        "{} {} {}",
        row.holder,
        row.command,
        row.machine.as_deref().unwrap_or_default()
    )
    .to_lowercase()
}

/// One queue row in the column widths of [`queue_header`]; the reason of a waiting row runs on past the
/// held column and the box cuts it at the pane's edge.
fn queue_line(row: &BuildRow) -> String {
    let waited = row.waited_secs.map_or_else(|| "-".to_owned(), secs_text);
    let held = row.held_secs.map_or_else(|| "-".to_owned(), secs_text);
    format!(
        "{:<18}{:<22}{:<12}{:>8}{:>8} {}",
        kit::clip(&row.holder, 18),
        kit::clip(&row.command, 22),
        kit::clip(row.machine.as_deref().unwrap_or("-"), 12),
        waited,
        held,
        row.reason.as_deref().unwrap_or_default(),
    )
}

pub fn render_live(frame: &mut Frame<'_>, area: Rect) {
    let snapshots = crate::ui::devices::cache().map_or_else(Vec::new, |cache| cache.snapshot_now());
    let view = crate::ui::device_view::DevicesView::from_snapshots(&snapshots);
    render_view(frame, area, &view);
}

/// The header and every box. The tab's scroll moves the viewport over them, so the pager's total is the
/// real row count.
fn render_view(frame: &mut Frame<'_>, area: Rect, view: &DevicesView) {
    let w = usize::from(area.width);
    let mut out = vec![kit::section_header("Devices", w, &view.header_right)];
    out.extend(devices(view, w));
    let queue = queue_view().clone();
    out.extend(queue_box(w, &queue));
    frame.render_widget(Paragraph::new(out.into_iter().map(|l| kit::fit_line(l, w)).collect::<Vec<_>>()), area);
}

