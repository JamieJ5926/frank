use super::entries::ActionSpec;

pub const SPEC: ActionSpec =
    ActionSpec::new("app.history.search", "Search prompt history", &["ctrl+r"]);
