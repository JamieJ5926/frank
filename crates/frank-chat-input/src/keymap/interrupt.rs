use super::entries::ActionSpec;

pub const SPEC: ActionSpec =
    ActionSpec::new("app.interrupt", "Cancel the running reply", &["escape"]);
