use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.cursorLineStart",
    "Move the cursor to the start of the line",
    &["home", "ctrl+a"],
);
