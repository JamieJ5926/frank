use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneCancel {
    pub lane: String,
    /// The session asking, when a chat sends the cancel; a lane another session owns is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}
