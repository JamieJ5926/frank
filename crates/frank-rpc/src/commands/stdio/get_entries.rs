use serde::{Deserialize, Serialize};

use super::get_messages::Paging;

/// The session entries after `since`, windowed by [`Paging`].
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetEntries {
    pub since: Option<String>,
    #[serde(flatten)]
    pub paging: Paging,
}
