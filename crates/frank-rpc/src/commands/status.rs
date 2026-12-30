use serde::{Deserialize, Serialize};

/// Asks the daemon for its pid, build, uptime and socket. Answered by
/// `ServerMsg::DaemonStatus`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {}
