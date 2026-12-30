use super::entries::ActionSpec;

pub const SPEC: ActionSpec =
    ActionSpec::new("app.chat.tab1", "Switch to top bar tab 1", &["alt+1"]);
