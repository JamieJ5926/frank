use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.copySelection",
    "Copy the selected text",
    &["alt+c"],
);
