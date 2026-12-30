use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.message.followUp",
    "Queue a follow-up message",
    &["ctrl+q"],
);
