//! The `error <reason>` line a selected failed row draws directly under itself in the Agents tree,
//! built here and placed by the tree paint in agents.rs.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::agents::{state_color, Node};

/// The `error <reason>` line for a failed or cancelled row, clipped to `width`; `None` for any other row or
/// a failed or cancelled row with no reason.
pub(super) fn error_line(n: &Node, width: usize) -> Option<Line<'static>> {
    if !matches!(n.state, "fail" | "cancelled") || n.error.is_empty() {
        return None;
    }
    let label = "error ";
    let room = width.saturating_sub(crate::ui::kit::cell_width(label));
    Some(Line::from(vec![
        Span::styled(label, Style::default().fg(Color::Indexed(245))),
        Span::styled(crate::ui::kit::clip(&n.error, room), Style::default().fg(state_color("fail"))),
    ]))
}

