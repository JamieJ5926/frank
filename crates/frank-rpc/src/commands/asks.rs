use serde::{Deserialize, Serialize};

/// Lists the asks waiting for an answer, in the session named here, else in every session.
/// Answered by `ServerMsg::Asks`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Asks {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}
