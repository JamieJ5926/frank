use serde::{Deserialize, Serialize};

/// The `/resume` picker's search: the sessions whose name, path or text matches `query`, in this
/// project or in every one.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchSessionFiles {
    pub query: String,
    pub all_projects: bool,
}
