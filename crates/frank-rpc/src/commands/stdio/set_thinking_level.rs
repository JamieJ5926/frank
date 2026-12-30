use frank_types::ThinkingLevel;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetThinkingLevel {
    pub level: ThinkingLevel,
}
