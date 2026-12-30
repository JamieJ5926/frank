use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.message.promote",
    "Turn the newest queued follow-up into a steering message",
    &["enter"],
);
