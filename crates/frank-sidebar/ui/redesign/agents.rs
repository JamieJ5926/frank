//! The docked Agents body: the mock's counts header and hint over the live tree. A value the feed does not carry draws
//! the mock's `-`. No fixture const is read on this path.

use ratatui::Frame;
use ratatui::layout::Rect;

use crate::mock_design::{Row, Slot, Theme, paint as paint_row, running_row, with_docked_theme};
use crate::ui::kit::wrap_parts;
use crate::ui::tabs::agents::{
    AgentCounts, agent_counts, draw_tree_below_head, fold_settled_on, header_lines, lift_active_on, tab_nodes,
};

/// Paints the redesign's live tree: the counts, the key hint, then the shared Agents rows.
pub(super) fn paint_tree(frame: &mut Frame<'_>, area: Rect) {
    let counts = tab_nodes().map(|nodes| agent_counts(&nodes));
    let head = with_docked_theme(|th| {
        let rows = head_rows(th, counts.as_ref(), usize::from(area.width));
        let buf = frame.buffer_mut();
        for (line, row) in rows.iter().take(usize::from(area.height)).enumerate() {
            paint_row(buf, th, area, area.y + line as u16, row);
        }
        rows.len().min(usize::from(area.height)) as u16
    });
    // The tree maps clicks and scrolls from the area it is given, so it starts under the last head row painted.
    draw_tree_below_head(frame, Rect { y: area.y + head, height: area.height - head, ..area }, false);
}

/// The counts (`header_lines`), then the key hint broken between its clauses, each on as many rows as `width` needs. The
/// fold and lift flags read the tab's own state.
fn head_rows(th: &Theme, counts: Option<&AgentCounts>, width: usize) -> Vec<Row> {
    let flag = |on: bool| if on { "on" } else { "off" };
    let hint = format!(
        "↑↓ move · Enter open · ←→ fold · click fold · z fold settled: {} · a lift active: {}",
        flag(fold_settled_on()),
        flag(lift_active_on()),
    );
    let hint = wrap_parts(&hint.split(" · ").collect::<Vec<_>>(), " · ", width, width);
    let mut rows: Vec<Row> =
        header_lines(counts, false, true, width).into_iter().map(|line| running_row(th, Row::new(), line)).collect();
    rows.extend(hint.into_iter().map(|text| Row::new().s(text, th.fg(Slot::Faint))));
    rows
}
