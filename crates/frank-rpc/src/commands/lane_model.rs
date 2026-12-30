use frank_types::ThinkingLevel;
use serde::{Deserialize, Serialize};

/// Switches a running lane to `model`, and to the thinking level `thinking` when one is named; see
/// `LaneRuntime::set_model`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneModel {
    pub lane: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingLevel>,
    /// Moves the lane without pinning it: it keeps following its seat's model after the move, and takes the first
    /// entry of its seat's list whose provider is not this one. `provider off` without `--to` sends it; a client
    /// that does not is pinned, as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_off: Option<String>,
}
