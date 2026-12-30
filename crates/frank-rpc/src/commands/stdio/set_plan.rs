use serde::{Deserialize, Serialize};

/// Turns plan mode on or off for the session, as `/plan` does.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetPlan {
    pub on: bool,
}
