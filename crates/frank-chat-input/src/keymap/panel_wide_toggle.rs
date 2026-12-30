use super::entries::ActionSpec;

// alt+w: ctrl+g is app.chat.editor, pi's open-external-editor key, and old Frank's bare `w`
// widens the focused column.
pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.panelWideToggle",
    "Widen the side panel or return it to its normal width",
    &["alt+w"],
);
