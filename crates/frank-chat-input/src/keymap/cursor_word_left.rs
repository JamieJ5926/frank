use super::entries::ActionSpec;

// The tui.editor word actions keep pi's ids and default keys.
pub const SPEC: ActionSpec = ActionSpec::new(
    "tui.editor.cursorWordLeft",
    "Move the cursor one word left",
    &["alt+left", "ctrl+left", "alt+b"],
);
