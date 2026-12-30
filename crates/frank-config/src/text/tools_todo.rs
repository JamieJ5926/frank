use serde::Deserialize;

/// The `[tools.todo]` section: the strings the `todo` tool prints.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TodoText {
    /// The phase a flat `init` gets when it names none.
    pub default_phase_name: String,
    /// A call whose arguments do not parse.
    pub invalid_args: String,
    pub block_target: String,
    pub unblock_target: String,
    pub missing_list: String,
    /// The reason an unfinished task of a lane's list gets when its new init leaves it out.
    pub left_out_by_new_list: String,
    pub duplicate_phase: String,
    pub duplicate_task: String,
    pub missing_phase: String,
    pub missing_items: String,
    pub task_exists: String,
    pub missing_task: String,
    /// A task named by an invented `task-<n>` id.
    pub task_not_found_id: String,
    /// A task named while the list holds no tasks at all.
    pub task_not_found_empty: String,
    pub task_not_found: String,
    /// An op that names one task whose status it does not apply to.
    pub wrong_status: String,
    /// What marks a task id reference, so the tool can name the content rule instead.
    pub task_id_prefix: String,
    pub phase_not_found: String,
    /// The five status labels the summary prints.
    pub status_pending: String,
    pub status_in_progress: String,
    pub status_completed: String,
    pub status_abandoned: String,
    pub status_blocked: String,
    pub errors_prefix: String,
    pub empty_list: String,
    pub cleared_list: String,
    pub remaining_none: String,
    pub remaining_header: String,
    pub remaining_row: String,
    pub blocked_count: String,
    pub overall: String,
    /// The note on the active-phase line when later phases hold done work.
    pub ahead_note: String,
    pub active_phase: String,
    pub phase_row: String,
    pub checkbox_done: String,
    pub checkbox_open: String,
    pub in_progress_tag: String,
    pub dropped_tag: String,
    pub blocked_reason_tag: String,
    pub blocked_tag: String,
    pub summary_row: String,
    /// The one-line ack a mutating op returns: `{target} {state}. {open} open, {done} done of {total}.`
    pub ack: String,
    /// The ack state for an `append`.
    pub ack_added: String,
    /// The ack state for an `rm`.
    pub ack_removed: String,
    /// The ack target when the op covers several tasks with no single subject: `{count} tasks`.
    pub ack_all: String,
    /// The ack target when the op names a phase: `{count} tasks in {phase}`.
    pub ack_phase: String,
}
