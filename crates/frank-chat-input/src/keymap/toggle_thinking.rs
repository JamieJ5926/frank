use super::entries::ActionSpec;

pub const SPEC: ActionSpec =
    ActionSpec::new("app.thinking.toggle", "Toggle thinking blocks", &["ctrl+t"]);
