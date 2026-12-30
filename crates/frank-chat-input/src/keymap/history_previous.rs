use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.historyPrevious",
    "Recall the previous prompt",
    &["up"],
);
