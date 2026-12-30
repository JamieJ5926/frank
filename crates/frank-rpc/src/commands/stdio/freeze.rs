use serde::{Deserialize, Serialize};

/// What `/freeze` asks of the session's edit limit.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Freeze {
    Show,
    Set { dir: String },
    Off,
}
