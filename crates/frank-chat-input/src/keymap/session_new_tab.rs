use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.session.newTab",
    "Open the session under the cursor in a new terminal tab",
    &["ctrl+n"],
);
