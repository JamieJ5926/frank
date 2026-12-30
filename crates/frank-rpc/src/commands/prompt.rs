use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Prompt {
    pub text: String,
    /// The id the client minted for this submission. The daemon echoes it on the `submitted`
    /// message for the user message this text landed as, so the client retires the row it drew
    /// optimistically instead of matching on the text. Absent from a client that keeps no such
    /// row.
    #[serde(default, rename = "clientId", skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}
