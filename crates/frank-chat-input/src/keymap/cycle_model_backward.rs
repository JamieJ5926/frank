use super::entries::ActionSpec;

// pi binds cycleBackward to alt+p on Windows only; Frank binds shift+ctrl+p everywhere.
pub const SPEC: ActionSpec = ActionSpec::new(
    "app.model.cycleBackward",
    "Cycle to previous model",
    &["shift+ctrl+p"],
);
