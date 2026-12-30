use serde::{Deserialize, Serialize};

/// Every session the daemon holds, loaded or unloaded. Answered by `ServerMsg::Sessions`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sessions {}

/// Remove the descriptors of unloaded sessions not used within `daemon.sessionRetentionDays`.
/// Answered by `ServerMsg::SessionsPruned`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionsPrune {}
