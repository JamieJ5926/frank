use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.session.delete",
    "Delete the session under the cursor",
    &["ctrl+d"],
);
