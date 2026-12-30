use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.home",
    "Open the daemon sessions and agents view",
    &["alt+h"],
);
