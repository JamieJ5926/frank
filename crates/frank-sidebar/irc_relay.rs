//! `irc:relay` custom-message rows: the shared parse.
//!
//! The writer is `Orchestration::journal_irc_relay`; the content JSON keys are
//! `id`, `from`, `to`, `body`, `reply_to` (string or null) and `ts_ms` (number).

/// One relayed IRC message, parsed from `irc:relay` content.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IrcRelay {
    pub id: String,
    pub from: String,
    pub to: String,
    pub body: String,
    pub reply_to: Option<String>,
    pub ts_ms: u64,
}

impl IrcRelay {
    /// Parses `irc:relay` content JSON; `None` when it does not match the contract shape.
    pub fn parse(content: &str) -> Option<IrcRelay> {
        serde_json::from_str(content).ok()
    }

}
