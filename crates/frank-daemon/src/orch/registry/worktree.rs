//! Which lanes' worktrees stand on disk, and which a revive can continue. Moved out of
//! `orch/registry.rs`, to hold the bloat ratchet; `registry` re-exports the free function, so callers
//! do not change.
//! Source: moved from crates/frank-daemon/src/orch/registry.rs (lines 244-261 before this commit)

use std::path::Path;

use super::{Lane, LaneState};
use crate::lane_workspace::lane_root;

/// Whether a lane's worktree is kept under `lane_dir` (the lane's dir in the lanes root): a read-only
/// lane has none to keep, a write lane keeps one only when `wt/.git` exists. A `.wip-rebuilding`
/// marker (written in the lane dir BEFORE the checkout is added) means a rebuild's saved-work
/// replay never finished: the checkout is half-built and does not count as kept, so the next
/// resume rebuilds it (and replays again) instead of reusing it without the saved work.
pub fn worktree_kept(lane_dir: &Path, write: bool) -> bool {
    let wt = lane_dir.join("wt");
    !write || (wt.join(".git").exists() && !lane_dir.join(".wip-rebuilding").exists())
}

impl Lane {
    /// Whether `frank lane revive` can continue this lane: it ended without finishing (failed,
    /// cancelled or out of budget, which includes a lane a daemon restart settled after it saved a
    /// session) and has that session to resume. A write lane's folder may be gone already: revive
    /// checks out its branch and reapplies the wip commit, so its chat is what is needed. A
    /// completed lane finished its work, so it reads false and the Agents tab does not file it as
    /// idle. A mirror's session lives on another machine, so it reads false too.
    pub fn revivable_in(&self, lanes_root: &Path) -> bool {
        matches!(
            self.state,
            LaneState::Failed | LaneState::Cancelled | LaneState::Budget
        ) && self.transcript.is_some()
            && self.remote.is_none()
            && (self.write || self.worktree_kept_in(lanes_root))
    }

    /// Whether this lane's worktree stands under `lanes_root/<id>`, or — for a write lane whose
    /// worktree still sits under an older lanes root — under the root the repository of its `cwd`
    /// or `project` registers ([`lane_root`]). Shared and read-only lanes keep no worktree of their
    /// own and read true. A write lane with no branch and no start head ran in place outside a
    /// repository, so it reads true while its `cwd` exists. A write lane whose folder was retired
    /// reads true when its branch exists or it has a transcript to revive, since revive recreates
    /// the worktree from the branch with the wip commit reapplied.
    pub fn worktree_kept_in(&self, lanes_root: &Path) -> bool {
        if !self.write || self.shares_checkout {
            return true;
        }
        if self.branch.is_none() && self.start_head.is_none() {
            return self.cwd.as_deref().is_some_and(Path::is_dir);
        }
        if self.branch.is_some() || self.transcript.is_some() {
            return true;
        }
        let root = lane_root(
            lanes_root,
            &[self.cwd.as_deref(), self.project.as_deref()],
            &self.id,
        );
        worktree_kept(&root.join(&self.id), true)
    }
}
