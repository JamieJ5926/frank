use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.settings.prevTab",
    "Previous settings group",
    &["shift+tab"],
);
