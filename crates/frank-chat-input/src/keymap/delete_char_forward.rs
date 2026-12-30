use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.deleteCharForward",
    "Delete the character after the cursor",
    &["delete", "ctrl+d"],
);
