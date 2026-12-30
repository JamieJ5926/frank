use serde::{Deserialize, Serialize};

/// Continue every listed lane under its own id, each with `text`. The daemon answers with one
/// outcome per lane: refusals first, then lanes resumed, then unknown ids. A lane counted as
/// resumed has its first run started.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneRevive {
    pub lanes: Vec<String>,
    pub text: String,
}
