use super::entries::ActionSpec;

/// Opens the small popup of this project's newest chats, without stopping a running reply.
pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.recentChats",
    "Jump to a recent chat",
    &["alt+q"],
);
