use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.panelArrows",
    "Show or hide the panel arrows",
    &["ctrl+space"],
);
