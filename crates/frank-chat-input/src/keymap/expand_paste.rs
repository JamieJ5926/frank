use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.expandPaste",
    "Expand the paste markers in the draft in place",
    &["alt+e"],
);
