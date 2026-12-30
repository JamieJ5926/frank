use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Asks for the saved session as another daemon takes it in with `Target::Carry`. Answered by
/// [`SavedLines`]. Refused while a turn runs, and while agents, background jobs or services run,
/// because they report to this daemon and not to the one the chat goes to.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLines {}

/// A session file: where it is on the daemon's machine, its raw JSONL lines, the header first, and
/// what the chat holds beside them.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedLines {
    pub file: PathBuf,
    pub lines: Vec<String>,
    pub state: ChatState,
}

/// What a chat holds in memory only, so its session file does not say it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChatState {
    /// The entry the next one becomes a child of. It is not the file's last line after a `/tree` move,
    /// or when that line was added off the active branch. `None` leaves it at the last line.
    pub leaf: Option<String>,
    pub plan: bool,
    pub vibe: bool,
    pub fast: bool,
}
