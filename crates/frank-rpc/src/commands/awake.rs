use serde::{Deserialize, Serialize};

/// What `frank awake` asks the daemon to do with its sleep hold. `On` and `Off` pin the hold on or
/// off over the configured `daemon.keepAwake` for the running daemon; `Status` changes nothing.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AwakeAction {
    On,
    Off,
    Status,
}

/// Asks the daemon for its sleep hold. Answered by `ServerMsg::Awake` with the state after the action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Awake {
    pub action: AwakeAction,
}
