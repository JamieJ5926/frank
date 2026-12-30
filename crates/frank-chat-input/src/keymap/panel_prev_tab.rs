use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.panelPrevTab",
    "Show the previous side panel tab",
    &["[", "ctrl+["],
);
