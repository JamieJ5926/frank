use serde::{Deserialize, Serialize};

use super::get_messages::Paging;

/// Every session entry, windowed by [`Paging`].
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetTree {
    #[serde(flatten)]
    pub paging: Paging,
}
