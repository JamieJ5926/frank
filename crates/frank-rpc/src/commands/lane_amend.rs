use serde::{Deserialize, Serialize};

/// Replaces the `heading` section of the brief `lane` runs under with `text`; see
/// `LaneSpawner::amend`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneAmend {
    pub lane: String,
    pub heading: String,
    pub text: String,
}
