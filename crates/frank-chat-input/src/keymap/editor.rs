use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.editor",
    "Open the external editor on the input text",
    &["ctrl+g"],
);
