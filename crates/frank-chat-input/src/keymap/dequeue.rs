use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.message.dequeue",
    "Restore queued messages to the editor",
    &["alt+up"],
);
