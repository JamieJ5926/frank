use super::entries::ActionSpec;

pub const SPEC: ActionSpec =
    ActionSpec::new("tui.editor.cursorLeft", "Move the cursor left", &["left"]);
