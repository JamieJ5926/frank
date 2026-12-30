use serde::{Deserialize, Serialize};

/// The round prompt template `goal.prompt` resolves, for a client that starts a goal.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetGoalPrompt {}
