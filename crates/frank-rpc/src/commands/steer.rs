use serde::{Deserialize, Serialize};

/// Queues `text` onto the steer queue of the session named here, else of the one `Open` bound.
/// Answers `ServerMsg::Ok`; with no running turn it is an error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Steer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub text: String,
    /// The id the client minted for this submission, echoed as `Prompt`'s is.
    #[serde(default, rename = "clientId", skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}
