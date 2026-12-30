//! Why the gate or the landing refused a head. Each refusal pushes nothing.

use std::ffi::OsStr;
use std::fmt;

use crate::bounded::Expired;

/// The refusal for a command that could not be run: `TimedOut` when it expired, else `fail` on the program's error.
pub(crate) fn failed_step(err: &anyhow::Error, fail: &impl Fn(String) -> Refusal, program: &str) -> Refusal {
    match err.downcast_ref::<Expired>() {
        Some(expired) => Refusal::TimedOut(expired.to_string()),
        None => fail(format!("{program}: {err:#}")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The worktree has uncommitted changes to tracked files; the names are the files.
    Dirty(Vec<String>),
    /// A profile command changed the gate's clone: the names are the paths that differ from the gated head.
    Changed(Vec<String>),
    /// The branch or the trunk moved while the gate ran, so the gated head is no longer the one to land.
    Moved(String),
    /// The profile's check failed; the text is the end of its output.
    CheckFailed(String),
    /// Merging the trunk into the head conflicted.
    Conflict(String),
    /// A hold ref names the head; neither gating nor landing proceeds until the hold is lifted.
    Held(String),
    /// A commit in `trunk..HEAD` was not authored and committed as `gate.identity`; the text names the commit.
    Identity(String),
    /// One or more changed paths are neither a build input nor ignored by any trunk profile.
    Unclassified(Vec<String>),
    /// The report of the head's lane does not show its done-when ran, and no PASS stands in for it; the text is the
    /// report check's own.
    Report(String),
    /// Something the gate needs could not be read or written.
    Failed(String),
    /// A profile command or a git call ran past its limit and was killed; the text names it and the limit in seconds.
    TimedOut(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Dirty(files) => write!(f, "DIRTY uncommitted changes: {}", files.join(", ")),
            Refusal::Changed(files) => write!(f, "RED tree changed by a command: {}", files.join(", ")),
            Refusal::Moved(why) => write!(f, "MOVED {why}"),
            Refusal::CheckFailed(out) => write!(f, "RED check failed: {out}"),
            Refusal::Conflict(files) => write!(f, "CONFLICT merging the trunk: {files}"),
            Refusal::Held(head) => write!(f, "HELD {head}: a hold ref blocks this head"),
            Refusal::Identity(why) => write!(f, "IDENTITY {why}"),
            Refusal::Unclassified(files) => write!(
                f,
                "UNCLASSIFIED changed paths outside buildInputs and ignore: {}",
                files.join(", ")
            ),
            Refusal::Report(why) => write!(f, "REPORT {why}"),
            Refusal::Failed(why) => write!(f, "FAILED {why}"),
            Refusal::TimedOut(why) => write!(f, "TimedOut {why}"),
        }
    }
}

impl std::error::Error for Refusal {}

/// Turns an infrastructure error into a refusal. A command that ran past its limit is `TimedOut`, not `Failed`.
pub(crate) fn failed(err: anyhow::Error) -> Refusal {
    match err.downcast_ref::<Expired>() {
        Some(expired) => Refusal::TimedOut(expired.to_string()),
        None => Refusal::Failed(format!("{err:#}")),
    }
}

/// The env var that opts a process inside lane tools in to landing anyway. Only the root or the scheduled lander
/// sets it; a lane tool sets it never.
pub const LAND_FROM_LANE_ENV: &str = "FRANK_LAND_FROM_LANE";

/// The refusal a land issued from inside lane tools gets, or `None` when the land may proceed: `None` when the
/// process is not inside lane tools (`lane_socket` unset or empty) and when it opted in with `opt_in` set to `1`.
/// Callers print it as `REFUSED LANE ...`.
pub fn lane_land_refusal(lane_socket: Option<&OsStr>, opt_in: Option<&OsStr>) -> Option<String> {
    let in_lane = lane_socket.is_some_and(|socket| !socket.is_empty());
    let opted_in = opt_in.is_some_and(|opt_in| opt_in == OsStr::new("1"));
    (in_lane && !opted_in).then(|| {
        "LANE land runs from the root or the scheduled lander; a lane stops at READY <sha> and sends root LANDABLE <branch> <sha> <unit>. This process runs inside lane tools (FRANK_LANE_DAEMON_SOCKET is set); send root LANDABLE <branch> <sha> <unit> instead of landing.".to_string()
    })
}
