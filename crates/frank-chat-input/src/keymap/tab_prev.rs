use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.tabPrev",
    "Switch to the previous top bar tab",
    &["alt+["],
);
