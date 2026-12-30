use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.deleteToLineEnd",
    "Delete from the cursor to the end of the line",
    &["ctrl+k"],
);
