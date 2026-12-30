use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.thinking.expand",
    "Expand or collapse thinking blocks",
    &["alt+x"],
);
