use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.tabNext",
    "Switch to the next top bar tab",
    &["alt+]"],
);
