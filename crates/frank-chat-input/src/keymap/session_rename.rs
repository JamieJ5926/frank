use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.session.rename",
    "Rename the session under the cursor",
    &["ctrl+r"],
);
