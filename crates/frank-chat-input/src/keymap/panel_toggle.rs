use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.panelToggle",
    "Show, cycle or hide the side panel",
    &["ctrl+b"],
);
