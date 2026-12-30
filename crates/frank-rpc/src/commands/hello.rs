use serde::{Deserialize, Serialize};

use crate::protocol::ClientRoot;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    /// The client's minor version. Absent from a client older than minor 1.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub minor: u32,
    /// M5 reservation: the machine name, read from a `[machines]` table row. Default
    /// unset. Never read from HOSTNAME, and never written to a session file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// The host token, for a listener that is not the local socket. A TCP hello must match
    /// the file `daemon.tokenFile` names; the Unix socket ignores this field. `frank host token` prints it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// The client has no picker and answers every ask with an empty answer. The daemon sends
    /// such a client an ask only when no interactive client is attached to the session, so it
    /// never beats a person to the answer. Absent from an interactive client.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub headless: bool,
    /// The client only follows the session and never answers an ask, as the daemon's panel feed
    /// does: the daemon sends it no ask, does not count it as an attached client and does not let
    /// it hold a session loaded. Absent from a client that can answer. Minor 76.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub observer: bool,
    /// The foreign harness this client speaks for, when one does. Absent from a client that is not a
    /// foreign root, so a daemon that predates the field reads the hello it always did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_root: Option<ClientRoot>,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}
