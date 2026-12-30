use serde::{Deserialize, Serialize};

/// Lands a lane's branch through the daemon. The daemon always runs the lane's gate before it lands
/// the branch; the client has no switch for it. A client sends it only to a daemon that names
/// [`CAP_LANE_LAND`](crate::protocol::CAP_LANE_LAND). Answered by `ServerMsg::LaneLanded`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneLand {
    pub lane: String,
}
