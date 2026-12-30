use serde::{Deserialize, Serialize};

/// Ends the running turn of the session named here, else of the one `Open` bound, with an
/// aborted stop reason. Answers `ServerMsg::Ok`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cancel {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}
