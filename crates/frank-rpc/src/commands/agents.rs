use serde::{Deserialize, Serialize};

/// Answered by `ServerMsg::Agents`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Agents {}
