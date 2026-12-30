use serde::{Deserialize, Serialize};

/// Ask the key holder to send its relay rows to the named machine before a chat attaches there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShipRelays {
    pub machine: String,
    /// The carried chat's provider/id, which must be among the rows sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}
