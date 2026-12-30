use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Lists the playbooks a run in `cwd` loads, found as that run finds them. With `name`, only that
/// one, with its text. Answered by `ServerMsg::Playbooks`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Playbooks {
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaybookOrigin {
    /// The user's own: the agent directory, a profile of theirs or a `playbooks` settings entry.
    Yours,
    /// From inside the project's folder.
    Project,
    /// Shipped with Frank.
    Builtin,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaybookRow {
    pub name: String,
    /// Its title and, where it says one, when to use it.
    pub about: String,
    pub origin: PlaybookOrigin,
    pub path: PathBuf,
    /// The file without its frontmatter; only for a `name` request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// The file as it is; only for a `name` request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}
