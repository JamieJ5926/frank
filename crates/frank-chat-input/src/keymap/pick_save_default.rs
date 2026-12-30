use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.pick.saveDefault",
    "Save the highlighted pick as the default",
    &["ctrl+p"],
);
