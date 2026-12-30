use super::entries::ActionSpec;

pub const SPEC: ActionSpec =
    ActionSpec::new("app.message.steer", "Queue a steering message", &["alt+m"]);
