use serde::{Deserialize, Serialize};

/// Whether a move to `entry_id` leaves messages behind, the case `/tree` offers a summary for.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeavesMessages {
    pub entry_id: String,
}
