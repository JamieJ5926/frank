use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.deleteWordForward",
    "Delete the word after the cursor",
    &["alt+d", "alt+delete"],
);
