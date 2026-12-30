use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.cursorRight",
    "Move the cursor right",
    &["right", "ctrl+f"],
);
