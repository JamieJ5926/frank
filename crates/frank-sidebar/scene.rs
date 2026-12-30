//! Vendor-agnostic chat scene state.
//!
//! Plain display data only: no ratatui, no `frank_tui` dependency.

/// Who produced a chat line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ChatRole {
    User,
    Assistant,
    System,
    Tool,
    Thinking,
    Compaction,
    /// A synthetic steer the agent sent to keep the turn going.
    Steer,
    Hook,
}

/// One rendered chat message: author role plus body text and optional tool metadata.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChatLine {
    pub role: ChatRole,
    pub text: String,
    #[serde(default)]
    pub tool: Option<ToolLink>,
    /// Unix-epoch milliseconds of the source event; `None` for unknown (`0`) or rows that carry no time.
    #[serde(default)]
    pub ts_ms: Option<u64>,
    /// True only for a prompt the user typed; the Up/Down recall walks these.
    #[serde(default)]
    pub prompt: bool,
    /// Parsed `irc:relay` card data; `None` for every other row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub irc: Option<crate::irc_relay::IrcRelay>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ToolLink {
    pub call_id: String,
    pub name: String,
    pub args: String,
    pub result: Option<ToolResultLink>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ToolResultLink {
    pub content: String,
    pub failed: bool,
}

impl ChatLine {
    /// Creates a plain chat line without tool metadata.
    pub fn new(role: ChatRole, text: impl Into<String>) -> Self {
        Self {
            role,
            text: text.into(),
            tool: None,
            ts_ms: None,
            prompt: false,
            irc: None,
        }
    }
}
