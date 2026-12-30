use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.panelTreeToggle",
    "Expand or collapse the side panel tree",
    &["alt+t"],
);
