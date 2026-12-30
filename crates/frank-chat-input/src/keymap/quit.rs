use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new("app.exit", "Quit", &["ctrl+c"]);
