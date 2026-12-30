use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Steer {
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<frank_types::ImageContent>,
    /// The id the client minted for this submission, as `Prompt`'s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Cancels or backgrounds the running tool calls now, rather than waiting for them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
}
