use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetCommands {
    /// The client's slash-command names, which an extension command may not shadow, as `mirror`
    /// takes them. Absent or empty: the extension commands as the registry already settled them.
    #[serde(default)]
    pub builtin: Vec<String>,
}
