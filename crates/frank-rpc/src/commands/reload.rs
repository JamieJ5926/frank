use serde::{Deserialize, Serialize};

/// The last sentence of a refused reload's error, from the daemon's settings check:
/// `--force` reloads past that refusal.
pub const FORCE_HINT: &str = "`frank daemon reload --force` reloads anyway.";

/// Makes the daemon exec the installed build. An explicit reload ignores `daemon.reloadMinIntervalSecs`
/// and answers `up_to_date` when the installed sha is the running one, unless `force` is set. Otherwise
/// it parks each running turn at its next model request, waiting at most `daemon.drainSecs`, hands the lanes
/// over without a wait, pushes `ServerMsg::Reloading` to every subscriber, and execs. Answered by `ServerMsg::ReloadReport`; a started reload whose drain ends in a
/// cancel or a refusal then answers an error with the request's id, and the exec closes the connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reload {
    #[serde(default)]
    pub force: bool,
    /// `frank daemon restart` asks for the installed build (`update.binDir`) even while `daemon.binary` exists.
    /// A minor-45 daemon omits it, so it reads as false and execs `daemon.binary` as before.
    #[serde(default)]
    pub installed: bool,
    /// Who asked: the asking session's transcript (`LAND_TRANSCRIPT`) or the CLI's pid, then the command,
    /// and the client's captured caller chain (pid, parent chain, cwd, lane-variable flags). The daemon
    /// names it in the exit line of an explicit reload and, sanitised, as a restart row's sixth column.
    /// An older client omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
}

/// What `Op::Reload` decided: the build already running, or the build the daemon is moving from and to.
/// The strings are the short build shas `frank status` prints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReloadOutcome {
    UpToDate {
        build: String,
    },
    Reloading {
        from: String,
        to: String,
        /// The running turns the drain parks: sessions with a turn running or queued, the asking
        /// turn included when the reload is asked from a turn. Zero means the command waits for the
        /// new image to answer; more means the daemon execs once each is parked or at `daemon.drainSecs`.
        #[serde(default)]
        turns: usize,
        /// The daemon's own budget, in milliseconds, for the wait before it execs: the drain, the exec
        /// notice and the lane-fact write wait, from the settings this daemon started with. 0 from a daemon
        /// too old to send it, and then the client falls back to its own estimate.
        #[serde(default)]
        wait_ms: u64,
    },
}
