use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.cursorLineEnd",
    "Move the cursor to the end of the line",
    &["end", "ctrl+e"],
);
