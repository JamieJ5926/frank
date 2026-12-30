use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.scrollPageDown",
    "Scroll the chat down one page",
    &["pageDown"],
);
