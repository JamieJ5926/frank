use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};

use crate::ui::{
    device_view::BoxData,
    kit,
};

/// The strip's bars are 5 cells, or 10 from `STRIP_WIDE_WIDTH` columns (the mockup's meterLine: n = w>=80 ? 10 : 5).
const STRIP_BAR_CELLS: usize = 5;
const STRIP_WIDE_BAR_CELLS: usize = 10;
const STRIP_WIDE_WIDTH: usize = 80;
/// The strip's gate meter draws this many cells when the gate has no data (the mockup's three slots).
const STRIP_GATE_CELLS: usize = 3;
/// The mockup draws the strip's gpu cell only from this many columns (its meterLine: w >= 58).
const STRIP_GPU_WIDTH: usize = 58;
/// Spaces between the strip's meters.
const STRIP_GAP: usize = 2;

fn text(text: impl Into<String>, color: Color) -> Span<'static> {
    Span::styled(text.into(), Style::default().fg(color))
}

/// One strip meter as the mockup's meterLine draws it: the label, the bar, then the value after one space.
/// `reading` is the fraction, its value text and its value colour; `None` draws an empty bar and `n/a` in DIM.
fn strip_meter(label: &str, reading: Option<(f64, String, Color)>, stops: &[[u8; 3]], bar_cells: usize) -> Vec<Span<'static>> {
    let (fraction, value, color) = reading.unwrap_or((0.0, "n/a".to_owned(), kit::DIM));
    let mut spans = vec![text(label, kit::DIM)];
    spans.extend(kit::bar(fraction, bar_cells, stops).spans);
    spans.push(text(format!(" {value}"), color));
    spans
}

/// The strip's gate meter: one cell per slot, gold where used, as the mockup's meterLine draws it.
fn strip_gate(slots: Option<(u32, u32)>) -> Vec<Span<'static>> {
    let Some((used, total)) = slots else {
        return strip_meter("gate ", None, &kit::COOL, STRIP_GATE_CELLS);
    };
    let mut spans = vec![text("gate ", kit::DIM)];
    spans.extend((0..total).map(|slot| text("■", if slot < used { Color::Rgb(255, 215, 0) } else { kit::REMAINDER })));
    spans.push(text(format!(" {used}/{total}"), kit::INFO));
    spans
}

/// The one-line meter strip at the foot of Agents: cpu, mem, gate and gpu of the local machine, clipped to `width`.
/// The gpu cell appears from `STRIP_GPU_WIDTH` columns.
pub(super) fn strip(d: &BoxData, width: usize) -> Line<'static> {
    let bar_cells = if width >= STRIP_WIDE_WIDTH { STRIP_WIDE_BAR_CELLS } else { STRIP_BAR_CELLS };
    let mut meters = vec![
        strip_meter("cpu ", d.cpu_hist.last().map(|&cpu| (cpu, format!("{:.0}%", cpu * 100.0), kit::heat_color(cpu))), &kit::HEAT, bar_cells),
        strip_meter("mem ", d.mem.map(|(used, total)| (if total == 0. { 0. } else { used / total }, format!("{used:.1}G"), kit::INFO)), &kit::COOL, bar_cells),
        strip_gate(d.gate_slots),
    ];
    if width >= STRIP_GPU_WIDTH {
        meters.push(strip_meter("gpu ", d.gpu.as_ref().map(|gpu| (gpu.util, format!("{:.0}%", gpu.util * 100.0), kit::heat_color(gpu.util))), &kit::HEAT, bar_cells));
    }
    let mut spans = Vec::new();
    for (index, meter) in meters.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" ".repeat(STRIP_GAP)));
        }
        spans.extend(meter);
    }
    super::agents::clip_tree_line(Line::from(spans), width)
}

