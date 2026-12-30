use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.historyNext",
    "Recall the next prompt",
    &["down"],
);
