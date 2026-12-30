use serde::{Deserialize, Serialize};

/// The `/resume` picker's delete: removes the session file at `path`, which may not be this chat's.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSessionFile {
    pub path: String,
}
