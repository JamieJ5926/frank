use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.cursorWordRight",
    "Move the cursor one word right",
    &["alt+right", "ctrl+right", "alt+f"],
);
