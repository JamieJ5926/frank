use super::entries::ActionSpec;

// No default key: ctrl+e belongs to tui.editor.cursorLineEnd.
pub const SPEC: ActionSpec = ActionSpec::new("app.chat.inputFocus", "Focus the input", &[]);
