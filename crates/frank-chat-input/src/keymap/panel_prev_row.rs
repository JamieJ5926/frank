use super::entries::ActionSpec;

// Acts only while the side panel is open and the input is empty, so up and down keep their
// prompt-history meaning.
pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.panelPrevRow",
    "Move to the previous side panel row",
    &["alt+k"],
);
