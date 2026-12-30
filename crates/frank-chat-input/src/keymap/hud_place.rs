use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.hudPlace",
    "Move the minimised panel to its next place (Strip mode)",
    &["alt+o"],
);
