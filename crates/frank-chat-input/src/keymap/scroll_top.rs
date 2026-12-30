use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.scrollTop",
    "Scroll to the top of the chat",
    &["ctrl+home"],
);
