use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchSession {
    /// The session to open: an id the daemon looks up in the session directories it reads,
    /// or a path a client on the daemon's own machine names. pi's `sessionPath`, which this
    /// replaces so a client that holds no path of the daemon's machine can name a session.
    pub session: String,
    /// The sender attaches a differently named session itself, so a session the daemon holds is
    /// only named in the reply, and the connection keeps its session until that attach succeeds.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resolve_only: bool,
}
