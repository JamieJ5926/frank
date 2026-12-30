//! v2's todo roster as old Frank's Todos tab. The tab paints `todo_live`'s cache, so the chat
//! replaces that cache each paint. Old Frank filled it from a `todo_snapshots` daemon op, which
//! v2 does not serve.

use frank_sidebar::todo_live::{self, Item, Phase};
use frank_panel_wire::{TodoItemStatus, TodoPhaseView};

use super::super::Ui;

/// Old Frank's own status names. The painters in `crates/sidebar/ui/tabs/todos.rs` match in_progress, blocked, partial, done and removed; pending takes their default arm.
fn status(status: TodoItemStatus) -> &'static str {
    match status {
        TodoItemStatus::Pending => "pending",
        TodoItemStatus::InProgress => "in_progress",
        TodoItemStatus::Completed => "done",
        TodoItemStatus::Abandoned => "removed",
        TodoItemStatus::Blocked => "blocked",
    }
}

pub(super) fn publish(ui: &Ui<'_>) {
    let Some(document) = ui.document.as_ref() else {
        return;
    };
    publish_phases(document.todos.as_deref().unwrap_or_default());
}

/// `frank panel` has no chat document, so its feed hands the daemon's todo list here too.
pub(crate) fn publish_phases(todos: &[TodoPhaseView]) {
    let phases: Vec<Phase> = todos
        .iter()
        .map(|phase| Phase {
            name: phase.phase.clone(),
            items: phase
                .items
                .iter()
                .map(|item| Item {
                    text: item.text.clone(),
                    status: status(item.status).to_owned(),
                    reason: item.blocker.clone(),
                    started_at: None,
                    blocked_since: None,
                })
                .collect(),
        })
        .collect();
    let reason = if phases.is_empty() {
        "no todos in the current session".to_owned()
    } else {
        String::new()
    };
    todo_live::publish(phases, reason);
}
