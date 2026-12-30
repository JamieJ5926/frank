use super::entries::ActionSpec;

// No default key: shift+tab already belongs to app.thinking.cycle.
pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.panelFocusPrevTab",
    "Focus the side panel on the previous tab",
    &[],
);
