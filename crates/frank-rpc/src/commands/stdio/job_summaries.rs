use serde::{Deserialize, Serialize};

/// The background jobs of the session, running and finished.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSummaries {}
