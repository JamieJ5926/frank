use serde::{Deserialize, Serialize};

/// The window a transcript read asks for: the entries below `before_index` (the whole list when
/// absent), in at most `max_bytes` (the daemon's own budget when absent, and never more than it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Paging {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
}

/// Every message of the transcript, windowed by [`Paging`].
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetMessages {
    #[serde(flatten)]
    pub paging: Paging,
}
