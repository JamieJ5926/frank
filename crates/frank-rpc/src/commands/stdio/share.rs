use serde::{Deserialize, Serialize};

/// `/share`: seals this session's page and uploads it, answering the link that opens it.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Share {}
