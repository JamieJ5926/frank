use serde::{Deserialize, Serialize};

/// One call on the shared task board of the parent session `parent`, made as `lane`. Answered
/// by `ServerMsg::Board` with the whole board after the call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Board {
    pub parent: String,
    pub lane: String,
    pub call: frank_lanes::board::Call,
}
