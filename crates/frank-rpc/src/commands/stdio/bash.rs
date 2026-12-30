use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Bash {
    pub command: String,
    pub exclude_from_context: Option<bool>,
}
