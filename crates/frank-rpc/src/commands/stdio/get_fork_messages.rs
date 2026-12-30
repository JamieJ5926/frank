use serde::{Deserialize, Serialize};

use super::get_messages::Paging;

/// The user messages a fork can start from, windowed by [`Paging`].
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetForkMessages {
    #[serde(flatten)]
    pub paging: Paging,
}
