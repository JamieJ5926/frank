use serde::{Deserialize, Serialize};

/// `/branch`: forks the session at entry `seq` and makes the child current.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchAt {
    pub seq: usize,
}
