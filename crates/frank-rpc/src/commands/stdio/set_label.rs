use serde::{Deserialize, Serialize};

/// `/tree`'s label key: appends a label for `entry_id`. A blank or absent `label` clears it.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetLabel {
    pub entry_id: String,
    pub label: Option<String>,
}
