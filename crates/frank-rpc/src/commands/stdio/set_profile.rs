use serde::{Deserialize, Serialize};

/// Switches the session to profile `name`, as `/profile <name>` does. The switch is the
/// session's own; `save` also writes `activeProfile` to the global settings file.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetProfile {
    pub name: String,
    #[serde(default)]
    pub save: bool,
}
