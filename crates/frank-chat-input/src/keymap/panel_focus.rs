use super::entries::ActionSpec;

// alt+g: ctrl+f is tui.editor.cursorRight, ctrl+o is app.session.togglePreview, and no mockup hint
// names a focus key.
pub const SPEC: ActionSpec =
    ActionSpec::new("app.chat.panelFocus", "Focus the side panel", &["alt+g"]);
