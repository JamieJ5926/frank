use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.themeToggle",
    "Switch between the light and dark theme",
    &["ctrl+l"],
);
