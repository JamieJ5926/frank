use serde::{Deserialize, Serialize};

use super::get_messages::Paging;

/// Every conversation message on the current branch, root to leaf, compaction ignored, windowed by
/// [`Paging`].
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchMessages {
    #[serde(flatten)]
    pub paging: Paging,
}
