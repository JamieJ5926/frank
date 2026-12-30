use serde::{Deserialize, Serialize};

/// The lane rows. With `lane` it is that one lane's row: the roster's, else the archived one. Without
/// it, every roster row. The key is `lane`, not `id`: a request already carries `id` (protocol::Request).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lanes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    /// Set by a daemon that lists this daemon's lanes on its panel, ignored with `lane`. The reply
    /// then holds the running top-level rows and every row under these lane ids (the ones the caller
    /// mirrors, empty when it mirrors none), and a settled row under them carries no `lastTool` and no
    /// `data`, which no panel draws. An older daemon ignores it and sends every row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_or_under: Option<Vec<String>>,
}
