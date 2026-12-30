use serde::{Deserialize, Serialize};

/// Lifecycle section shared by agent-tree wire rows and orchestration snapshots.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSection {
    #[default]
    Active,
    Completed,
}
