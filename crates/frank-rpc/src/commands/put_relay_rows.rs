use frank_types::Model;
use serde::{Deserialize, Serialize};

/// The models the key holder serves over its relay socket, sent by the placing daemon to a machine
/// whose `[machines]` row carries `relaySocket`, with that row's socket path on the machine. The
/// receiver writes `<agent_dir>/relay.toml` and answers `ServerMsg::Ok`. No row carries a
/// credential: `Model` has no credential field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PutRelayRows {
    pub relay_socket: String,
    pub rows: Vec<Model>,
}
