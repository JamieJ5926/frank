use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.scrollBottom",
    "Scroll to the bottom of the chat",
    &["ctrl+end"],
);
