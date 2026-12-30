use serde::{Deserialize, Serialize};

/// Esc on a running `/btw`: ends the side question without touching the turn.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelBtw {}
