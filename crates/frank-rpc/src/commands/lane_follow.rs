use serde::{Deserialize, Serialize};

/// Waits until `lane` settles, then answers with its row (`lanes` reply with that one row). A lane the daemon
/// restarted after it failed is followed to the restart, and the row answered is the restart's, whose id differs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneFollow {
    pub lane: String,
}
