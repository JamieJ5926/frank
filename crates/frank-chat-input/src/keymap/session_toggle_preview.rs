use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.session.togglePreview",
    "Show or hide the session preview",
    &["ctrl+o"],
);
