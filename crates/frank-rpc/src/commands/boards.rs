use serde::{Deserialize, Serialize};

/// Every shared task board the daemon holds, one per parent session. Answered by
/// `ServerMsg::Boards`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Boards {}
