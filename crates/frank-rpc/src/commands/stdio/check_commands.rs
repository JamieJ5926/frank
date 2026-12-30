use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckCommands {
    /// The messages a held run is about to send, each checked for a `/name` the chat does not know.
    #[serde(default)]
    pub texts: Vec<String>,
}
