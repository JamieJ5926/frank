use serde::{Deserialize, Serialize};

/// The `/resume` picker's rename: sets the name of the session at `path`, which may not be this chat's.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameSessionFile {
    pub path: String,
    pub name: String,
}
