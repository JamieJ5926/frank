use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.agentsChatSplitToggle",
    "Toggle the Agents tree and lane chat side by side",
    &["alt+/"],
);
