use serde::{Deserialize, Serialize};

/// Asks the daemon to stop and exit. Answered by `ServerMsg::Ok` before the socket closes. A
/// stop refuses new connections from that moment; with no work in flight it exits at once,
/// and SIGTERM or SIGINT is what drains under `daemon.drainSecs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stop {}

/// Asks the daemon to hand its lanes to the next daemon and exit at once. A handover refuses new
/// turns and lanes, then stops without waiting for the lanes it has and without cancelling them,
/// so every running lane keeps its `Running` row and the daemon that starts next continues each
/// one from its transcript. The restart path asks for this; a plain stop sends [`Stop`] and
/// drains. Answered by `ServerMsg::Ok` before the socket closes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Handover {
    /// The asking client's build sha. The daemon refuses an ask that names none or names a build
    /// other than the installed binary's build under `update.binDir`, so only the installed binary
    /// hands a daemon over (an earlier issue).
    pub build: Option<String>,
}
