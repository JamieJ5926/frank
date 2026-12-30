use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.session.toggleSort",
    "Toggle the session list sort order",
    &["ctrl+s"],
);
