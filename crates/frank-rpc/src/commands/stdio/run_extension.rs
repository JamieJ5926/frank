use serde::{Deserialize, Serialize};

/// One extension command's reply, run against the session.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunExtension {
    pub name: String,
    pub args: String,
}
