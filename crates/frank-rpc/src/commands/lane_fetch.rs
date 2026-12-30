use serde::{Deserialize, Serialize};

/// Fetches the branch of a lane this daemon mirrors from another machine, and checks the
/// fetched head against the head that machine reported. Answered by `ServerMsg::LaneFetched`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneFetch {
    pub lane: String,
}
