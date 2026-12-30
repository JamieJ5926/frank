use serde::{Deserialize, Serialize};

/// Rebuilds the config generation, as `/reload` does.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Reload {}
