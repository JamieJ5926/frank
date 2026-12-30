use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.panelNextTab",
    "Show the next side panel tab",
    &["]", "ctrl+]"],
);
