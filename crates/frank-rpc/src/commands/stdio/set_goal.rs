use serde::{Deserialize, Serialize};

/// Appends one `goal` session entry: the goal as the client's round driver left it.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetGoal {
    pub record: serde_json::Value,
}
