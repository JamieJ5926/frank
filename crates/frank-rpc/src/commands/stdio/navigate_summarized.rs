use serde::{Deserialize, Serialize};

/// `/tree` to `entry_id` with a branch summary of the branch the move leaves.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NavigateSummarized {
    pub entry_id: String,
    pub instructions: Option<String>,
}
