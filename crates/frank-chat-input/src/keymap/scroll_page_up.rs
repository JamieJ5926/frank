use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.scrollPageUp",
    "Scroll the chat up one page",
    &["pageUp"],
);
