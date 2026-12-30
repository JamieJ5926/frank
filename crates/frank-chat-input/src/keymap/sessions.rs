use super::entries::ActionSpec;

/// Opens the session picker `/resume` opens, without stopping a running reply.
pub const SPEC: ActionSpec = ActionSpec::new(
    "app.chat.sessions",
    "Open the session picker",
    &["alt+0"],
);
