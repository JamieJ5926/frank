use serde::{Deserialize, Serialize};

/// Every session file in the project, or on this machine, for the `/resume` picker.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionFiles {
    pub all_projects: bool,
}
