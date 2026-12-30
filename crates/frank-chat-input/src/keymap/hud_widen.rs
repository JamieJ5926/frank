use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.hudWiden",
    "Widen the minimised panel by 4 cells (Strip mode)",
    &["alt+="],
);
