use super::entries::ActionSpec;

// Acts only while the side panel is open and the input is empty, so up and down keep their
// prompt-history meaning.
pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.panelNextRow",
    "Move to the next side panel row",
    &["alt+j"],
);
