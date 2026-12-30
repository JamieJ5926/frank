//! The Inbox's Replies folder rows: root-chat assistant replies, as the panel reads them.

use serde::{Deserialize, Serialize};

/// One root-chat reply the Inbox tab's Replies folder lists: the session entry it came from, when
/// it was written in milliseconds since the epoch, and its text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyLine {
    pub entry_id: String,
    pub time_ms: u64,
    pub text: String,
}
