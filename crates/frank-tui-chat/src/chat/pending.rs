//! The pending rows: queued steering and follow-up messages drawn between the transcript and the busy
//! status row. A blank spacer row comes first, then one row per queued message, steering before
//! follow-ups (the order the agent takes them in), then the hint rows naming the dequeue and
//! promote keys. A row starts in the first column, has its own prefix and colour per kind, and
//! shows only the first line of its message, with a count of the lines it leaves out. Nothing is
//! queued means no rows at all.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::Line,
    widgets::Paragraph,
};

use super::look::Look;
use super::model::PendingRows;
use super::select_list::cut;
use frank_fmt::text::fill;
use frank_tui::utils::visible_width;

/// Marks a row cut short to fit. Same mark the footer and the approval row draw.
const ELLIPSIS: &str = "…";

/// Rows the pending block takes: a spacer, one per queued message and one per hint, or none when nothing
/// is queued.
#[must_use]
pub fn pending_height(pending: &PendingRows<'_>) -> u16 {
    let queued = pending.steering.len() + pending.follow_up.len();
    if queued == 0 {
        return 0;
    }
    u16::try_from(queued + 1 + pending.hints.len()).unwrap_or(u16::MAX)
}

/// Draws the pending block on `area`. An empty area draws nothing.
pub fn draw_pending(frame: &mut Frame<'_>, area: Rect, pending: &PendingRows<'_>, look: &Look) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let lines = pending_lines(pending, look, usize::from(area.width));
    frame.render_widget(Paragraph::new(lines), area);
}

/// The spacer, then the rows cut to `width` columns. Empty when nothing is queued.
fn pending_lines(pending: &PendingRows<'_>, look: &Look, width: usize) -> Vec<Line<'static>> {
    if pending.steering.is_empty() && pending.follow_up.is_empty() {
        return Vec::new();
    }
    let styled = |colour: u8| {
        Style::default()
            .fg(Color::Indexed(colour))
            .add_modifier(look.pending_style)
    };
    let mut lines = vec![Line::default()];
    let kinds = [
        (
            pending.steering,
            &look.theme.pending_steering_prefix,
            look.theme.pending_steering_colour,
        ),
        (
            pending.follow_up,
            &look.theme.pending_follow_up_prefix,
            look.theme.pending_follow_up_colour,
        ),
    ];
    for (messages, prefix, colour) in kinds {
        lines.extend(
            messages
                .iter()
                .map(|text| Line::styled(message_row(text, prefix, look, width), styled(colour))),
        );
    }
    lines.extend(
        pending
            .hints
            .iter()
            .map(|hint| Line::styled(cut(hint, width, ELLIPSIS), styled(look.theme.thinking))),
    );
    lines
}

/// `prefix`, the first line of `text` cut to the room left, and the count of later lines when the
/// message has any. The count is never the part that is cut.
fn message_row(text: &str, prefix: &str, look: &Look, width: usize) -> String {
    let first = text.lines().next().unwrap_or("");
    let later = text.lines().count().saturating_sub(1);
    let more = if later == 0 {
        String::new()
    } else {
        fill(
            &look.theme.pending_more_lines,
            &[("count", &later.to_string())],
        )
    };
    let room = width
        .saturating_sub(visible_width(prefix) + visible_width(&more))
        .max(1);
    format!("{prefix}{}{more}", cut(first, room, ELLIPSIS))
}

/// The queued rows as the painter draws them, uncut: one string per steering message, then one per
/// follow-up (prefix, first line, count of later lines), then the hint rows. The native surface sends
/// these; Tern lays out the text.
pub(super) fn row_texts(pending: &PendingRows<'_>, look: &Look) -> Vec<String> {
    let steering = pending
        .steering
        .iter()
        .map(|text| message_row(text, &look.theme.pending_steering_prefix, look, usize::MAX));
    let follow_up = pending
        .follow_up
        .iter()
        .map(|text| message_row(text, &look.theme.pending_follow_up_prefix, look, usize::MAX));
    steering
        .chain(follow_up)
        .chain(pending.hints.iter().cloned())
        .collect()
}
