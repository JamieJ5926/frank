use serde::{Deserialize, Serialize};

/// The `/resume` picker's preview: the last messages of the session at `path`, and the message
/// `query` matches in it.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewSessionFile {
    pub path: String,
    pub query: Option<String>,
}
