use serde::{Deserialize, Serialize};

/// `/session delete`: removes the session's files and opens an empty session in their place.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSession {}
