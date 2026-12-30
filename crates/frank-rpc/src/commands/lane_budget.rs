use serde::{Deserialize, Serialize};

use crate::protocol::LaneBudget;

/// Sets the caps `budget` names on `lane`, or only reads them when it names none; see
/// `LaneRuntime::set_budget`. The daemon works out the caller from the connection; `by` is the lane
/// the client says it is, absent for the root and an operator, and can only narrow that.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetLaneBudget {
    pub lane: String,
    #[serde(default)]
    pub budget: LaneBudget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}
