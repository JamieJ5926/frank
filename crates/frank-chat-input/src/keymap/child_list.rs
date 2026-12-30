use super::entries::ActionSpec;

pub const SPEC: ActionSpec =
    ActionSpec::new("app.chat.childList", "List child sessions", &["alt+a"]);
