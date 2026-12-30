//! Helpers for tool card status and skill-read titles.

use super::look::Look;
use super::model::{TodoStatus, ToolCard};

/// The marker and colour a `todo` row of `status` draws with.
pub(super) fn status_look(status: TodoStatus, look: &Look) -> (&str, u8) {
    match status {
        TodoStatus::Pending => (
            &look.theme.todo_pending_marker,
            look.theme.todo_pending_colour,
        ),
        TodoStatus::InProgress => (
            &look.theme.todo_in_progress_marker,
            look.theme.todo_in_progress_colour,
        ),
        TodoStatus::Done => (&look.theme.todo_done_marker, look.theme.todo_done_colour),
        TodoStatus::Abandoned => (
            &look.theme.todo_abandoned_marker,
            look.theme.todo_abandoned_colour,
        ),
        TodoStatus::Blocked => (
            &look.theme.todo_blocked_marker,
            look.theme.todo_blocked_colour,
        ),
    }
}

/// Whether a card is a `read` of a skill (`skill://name`), which draws the `Skill` title under `chat.skillCards`.
pub(super) fn is_skill_read(card: &ToolCard) -> bool {
    card.name == "read" && card.args.trim().trim_matches('"').starts_with("skill://")
}
