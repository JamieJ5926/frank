use serde::{Deserialize, Serialize};

/// Moves one settled lane out of the roster into the archive; a running lane is refused. Answered
/// by `ServerMsg::Ok`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneForget {
    pub lane: String,
}
