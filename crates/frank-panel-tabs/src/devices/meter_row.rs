//! The meter row: a label, a bar of the theme's glyphs, and a value, each in its theme colour.

use frank_tui_chat::chat::PanelLook;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

/// Cells in a percent bar. Look-changing floor: moving it changes the meter. Not config unless the user asks.
pub const BAR_CELLS: usize = 12;
/// Label column width: the longest label, `local models`, and one cell of gap.
const LABEL_CELLS: usize = 13;
/// The share of a bar from which the warm colour applies, and then the hot colour.
const WARM_FROM: f64 = 0.6;
const HOT_FROM: f64 = 0.85;

/// The colour a percent meter takes at `fraction`.
pub fn ramp(look: &PanelLook, fraction: f64) -> u8 {
    if fraction >= HOT_FROM {
        look.theme.panel_meter_hot
    } else if fraction >= WARM_FROM {
        look.theme.panel_meter_warm
    } else {
        look.theme.panel_meter_ok
    }
}

/// A bar of `BAR_CELLS` cells filled to `fraction`, in `colour`. The unfilled cells are dim.
pub fn bar_spans(look: &PanelLook, fraction: f64, colour: u8) -> Vec<Span<'static>> {
    let filled = (fraction.clamp(0.0, 1.0) * BAR_CELLS as f64).round() as usize;
    let full = Style::default().fg(Color::Indexed(colour));
    let empty = Style::default().fg(Color::Indexed(look.theme.panel_tab_dim));
    (0..BAR_CELLS)
        .map(|cell| {
            if cell < filled {
                Span::styled(look.theme.panel_meter_full.clone(), full)
            } else {
                Span::styled(look.theme.panel_meter_empty.clone(), empty)
            }
        })
        .collect()
}

/// One cell per gate slot: a held slot in the warm colour, a free one dim.
pub fn slot_spans(look: &PanelLook, used: u32, total: u32) -> Vec<Span<'static>> {
    let held = Style::default().fg(Color::Indexed(look.theme.panel_meter_warm));
    let free = Style::default().fg(Color::Indexed(look.theme.panel_tab_dim));
    (0..total)
        .map(|slot| {
            if slot < used {
                Span::styled(look.theme.panel_meter_full.clone(), held)
            } else {
                Span::styled(look.theme.panel_meter_empty.clone(), free)
            }
        })
        .collect()
}

/// One meter row. `bar` is empty when the figure is absent, so no bar is drawn for it.
pub fn meter(look: &PanelLook, label: &str, bar: Vec<Span<'static>>, value: &str) -> Line<'static> {
    let mut spans = vec![Span::styled(
        format!("{label:<LABEL_CELLS$}"),
        Style::default().fg(Color::Indexed(look.theme.panel_label)),
    )];
    if !bar.is_empty() {
        spans.extend(bar);
        spans.push(Span::raw(" "));
    }
    spans.push(Span::styled(
        value.to_owned(),
        Style::default().fg(Color::Indexed(look.theme.panel_value)),
    ));
    Line::from(spans)
}
