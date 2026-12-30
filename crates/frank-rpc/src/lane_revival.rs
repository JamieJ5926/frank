//! The wire types and checks of `frank lane revive`: the answer each lane of a batch gets, the restart
//! marks a batch revive reads, and the refusal a client gives when a daemon cannot take the worktree flag.

use serde::{Deserialize, Serialize};

use frank_types::LaneState;

use crate::protocol::{
    Capabilities, LANE_REVIVE_WORKTREE, LaneRow, PROTOCOL_MINOR, PROTOCOL_VERSION,
};

/// One lane's answer to a batch revive: the row it continues under its own id, or why it did not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevivalOutcome {
    pub lane: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row: Option<Box<LaneRow>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// What the `error` of a lane a daemon start settled begins with. The daemon writes it and
/// `frank lane revive --batch` reads it back, so the two cannot drift.
pub const RESTART_STOP: &str = "stopped by a daemon restart";

/// The error prefix of a lane a daemon start could not resume, which `give_up` settles it with. The
/// daemon holds such a lane as a restart casualty, with its settled children, when it saved a session.
/// `frank lane revive --batch` takes only [`RESTART_STOP`] lanes, so this one is not revived in place.
pub const NOT_RESUMED: &str = "the daemon restarted and the lane was not resumed";

/// Whether the daemon start that followed a crash or a `kill -9` settled a lane with this state and
/// error, as opposed to a lane that failed, was cancelled or ran out of budget on its own. The daemon
/// and `frank lane revive --batch` both ask this, so the two cannot drift.
pub fn restart_stopped(state: LaneState, error: Option<&str>) -> bool {
    state == LaneState::Failed && error.is_some_and(|error| error.starts_with(RESTART_STOP))
}

impl LaneRow {
    /// Whether the daemon start that followed a crash or a `kill -9` settled this lane.
    pub fn stopped_by_restart(&self) -> bool {
        restart_stopped(self.state, self.error.as_deref())
    }
}

/// The refusal a client gives, before it sends a revive with `require_worktree`, when the daemon's
/// hello does not name [`LANE_REVIVE_WORKTREE`]. None when it does.
pub fn lane_revive_worktree_refusal(daemon_minor: u32, daemon: &Capabilities) -> Option<String> {
    (!daemon.has(LANE_REVIVE_WORKTREE)).then(|| {
        format!(
            "this daemon speaks protocol {PROTOCOL_VERSION} minor {daemon_minor}, which cannot refuse a revive whose worktree is gone; this client speaks minor {PROTOCOL_MINOR}. Restart the daemon with this build, or revive without --require-worktree"
        )
    })
}
