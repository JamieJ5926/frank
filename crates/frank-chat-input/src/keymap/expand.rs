use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.tools.expand",
    "Expand or collapse tool output",
    &["ctrl+x"],
);
