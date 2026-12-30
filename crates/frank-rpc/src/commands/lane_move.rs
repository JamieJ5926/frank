use serde::{Deserialize, Serialize};

/// Stops a running lane here and continues it on `machine` as a new lane; see
/// `LaneRuntime::move_lane`. Answered by `ServerMsg::LaneSpawned` with the new lane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneMove {
    pub lane: String,
    pub machine: String,
    /// The session asking; a lane another session owns is refused. Absent is never refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}
