use serde::{Deserialize, Serialize};

/// Ends the session named here for good: it leaves the daemon's table, so no later command reloads
/// or evicts it back in, and its session file stays on disk. Answers `ServerMsg::Ok`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Close {
    pub session: String,
}
