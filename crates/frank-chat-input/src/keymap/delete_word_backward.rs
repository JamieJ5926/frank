use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.deleteWordBackward",
    "Delete the word before the cursor",
    &["ctrl+w", "alt+backspace"],
);
