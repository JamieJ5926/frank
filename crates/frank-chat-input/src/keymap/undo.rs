use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.undo",
    "Undo the last edit",
    &["ctrl+-", "ctrl+z"],
);
