use serde::{Deserialize, Serialize};

/// The profile the session resolved, as `/profile` prints it.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetProfile {}
