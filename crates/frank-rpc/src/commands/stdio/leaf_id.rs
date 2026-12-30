use serde::{Deserialize, Serialize};

/// The leaf id `/tree` opens on.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeafId {}
