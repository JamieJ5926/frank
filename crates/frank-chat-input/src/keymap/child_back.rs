use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.childBack",
    "Return to the parent child or the root chat",
    &["alt+u"],
);
