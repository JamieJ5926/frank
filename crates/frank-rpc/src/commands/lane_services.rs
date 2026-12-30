use serde::{Deserialize, Serialize};

/// Lists the running `persist` services in the daemon's job journals, ended lanes and chat sessions
/// included, or with `stop`, named `OWNER/NAME`, kills that one's process group. Answered by
/// `ServerMsg::LaneServices`: every running service, or the one it stopped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneServices {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<String>,
}

/// One running `persist` service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceRow {
    /// The lane or chat session that started it.
    pub owner: String,
    pub name: String,
    pub pgid: u32,
    pub command: String,
}
