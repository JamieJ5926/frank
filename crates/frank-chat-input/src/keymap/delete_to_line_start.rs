use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.deleteToLineStart",
    "Delete from the cursor to the start of the line",
    &["ctrl+u"],
);
