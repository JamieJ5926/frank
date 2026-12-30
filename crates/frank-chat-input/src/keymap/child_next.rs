use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.childNext",
    "Open the next child session",
    &["alt+n"],
);
