//! The gradient bar and percent a Frank unit row draws, shaded by the Frank unit's state.

use ratatui::style::Style;
use ratatui::text::Span;

use crate::ui::kit;

/// The btop-style gradient stops of a row's bar. A row's bar shades by its Frank unit's state.
const STOPS_RUN: [[u8; 3]; 3] = [[110, 170, 230], [150, 130, 230], [200, 120, 220]];
const STOPS_GATE: [[u8; 3]; 2] = [[215, 205, 100], [230, 150, 80]];
const STOPS_DONE: [[u8; 3]; 2] = [[120, 200, 130], [95, 215, 135]];
/// The percent's colour: red at 0, amber at half, green at 100.
const PCT_STOPS: [[u8; 3]; 3] = [[225, 85, 80], [215, 205, 100], [120, 200, 130]];

pub(super) fn frank_stops(frank_state: &str) -> &'static [[u8; 3]] {
    match frank_state {
        "done" => &STOPS_DONE,
        "gate" => &STOPS_GATE,
        _ => &STOPS_RUN,
    }
}

/// `cells` cells of `kit::bar`, a space, then the percent right-aligned in four cells.
pub(super) fn bar_and_percent(pct: u32, cells: usize, stops: &[[u8; 3]]) -> Vec<Span<'static>> {
    let fraction = f64::from(pct) / 100.0;
    let mut spans = kit::bar(fraction, cells, stops).spans;
    let colour = kit::rgb_color(kit::lerp(&PCT_STOPS, fraction));
    spans.push(Span::raw(" "));
    spans.push(Span::styled(format!("{pct:>3}%"), Style::default().fg(colour)));
    spans
}
