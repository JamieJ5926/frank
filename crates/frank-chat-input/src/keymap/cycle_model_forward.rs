use super::entries::ActionSpec;

pub const SPEC: ActionSpec =
    ActionSpec::new("app.model.cycleForward", "Cycle to next model", &["ctrl+p"]);
