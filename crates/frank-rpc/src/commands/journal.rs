use serde::{Deserialize, Serialize};

/// The session as its raw JSONL entry lines, so branches and compaction entries move with it.
/// Answered by `ServerMsg::Journal`. With `lane` it is that lane's session on this daemon, a
/// lane being no connection's bound session; without it the op is an M5 reservation. With `after`
/// (the `journal_after` capability) the answer is only the whole lines from that byte offset on,
/// so a copy that holds the first `after` bytes takes only what the lane wrote since.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Journal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
}
