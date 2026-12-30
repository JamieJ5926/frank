use serde::{Deserialize, Serialize};

/// Read the hub mail queued for the agent `session`, draining its cursor unless `peek`; answers `MailInbox`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MailInbox {
    pub session: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub peek: bool,
    /// Only the envelopes whose `seq` is greater than this. A follow sends the last `seq` it printed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
}

/// Send `text` to the hub agent `to` from the session's project hub; answers `Receipts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Msg {
    pub to: String,
    pub text: String,
    /// Steers the root at once, even mid tool call. This op refuses it for any other hub agent; a lane sends urgent mail to its own parent with the `hub` tool, and a parent that is working gets it as ordinary mail.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub urgent: bool,
    /// The lane a caller with no session bound speaks as. Its admission directory decides the
    /// project, and a send to that project's root is the lane's rather than the root's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    /// The directory a caller with no session bound runs in, for a caller that names no lane. It
    /// decides the project, and one outside every project is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<std::path::PathBuf>,
}
