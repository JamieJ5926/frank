use serde::{Deserialize, Serialize};

/// Reads the session's subagents switch, or sets it, as /subagents does.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Subagents {
    #[serde(default)]
    pub on: Option<bool>,
}
