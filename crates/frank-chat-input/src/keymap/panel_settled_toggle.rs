use super::entries::ActionSpec;

pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.panelSettledToggle",
    "Cycle the side panel's Agents tab: every agent or only the running, waiting, queued and stalled agents, and with panel.waitingView on, then only the waiting agents",
    &["alt+s"],
);
