//! Which lanes root a lane or a source directory sits under, and the mail identity of a resumed
//! lane; moved out of its parent unchanged.
//!
//! Source: moved from crates/frank-daemon/src/lanes/runtime/resume.rs

use super::*;

impl LaneRuntime {
    /// The lanes root that holds `owner`'s directory: `workspace_root`, unless the lane's worktree
    /// still sits under an older root that git registers ([`crate::lane_workspace::lane_root`]).
    /// The row's `cwd` then `project` name the repository whose worktree registry is read.
    pub(in crate::lanes::runtime) fn lane_root(&self, owner: &str, row: &Lane) -> PathBuf {
        crate::lane_workspace::lane_root(
            &self.workspace_root,
            &[row.cwd.as_deref(), row.project.as_deref()],
            owner,
        )
    }

    /// The lanes root `source` sits under: `workspace_root`, unless a canonical ancestor of `source`
    /// is `<root>/<lane id>/wt`, this daemon holds a row for that lane id (live or archived), and
    /// [`Self::lane_root`] for that row is `<root>`: the root git registers for the row's own
    /// repository. Requiring both keeps another daemon's worktrees, and a user's checkout that
    /// happens to be named so, behaving as before.
    pub(in crate::lanes::runtime) fn source_root(&self, source: &Path) -> PathBuf {
        let dir = source.canonicalize().unwrap_or_else(|_| source.to_path_buf());
        let orch = self.orch.borrow();
        for wt in dir.ancestors() {
            if wt.file_name().and_then(|name| name.to_str()) != Some("wt") {
                continue;
            }
            let Some(lane_dir) = wt.parent() else {
                continue;
            };
            let Some(id) = lane_dir.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(root) = lane_dir.parent() else {
                continue;
            };
            let Some(row) = orch.lane_or_archived(id) else {
                continue;
            };
            let registered = self.lane_root(id, &row);
            if registered.canonicalize().unwrap_or(registered) == root {
                return root.to_path_buf();
            }
        }
        self.workspace_root.clone()
    }
}

/// The hub agent and parent a resumed lane's mail is registered under, as its spawn registered them.
/// A `task`-spawned lane (`session` set) keeps its child id as its agent, so it reports to its parent
/// and not to a hub inbox named by the session id. Its parent is the one the spawn passed. An operator
/// lane, and an auto- or operator-revive lane (`revived_from` set, not by a task), resumes as an
/// operator lane. A task revive keeps the task identity.
pub(in crate::lanes::runtime) fn mail_identity(row: &Lane) -> (Option<String>, Option<String>) {
    match row.session {
        // Every task spawn and revive names the child in `label`; an older row may not, and its lane id
        // still keeps it off the operator path.
        Some(_) if row.revived_from.is_none() || row.is_task_revive() => (
            Some(row.label.clone().unwrap_or_else(|| row.id.clone())),
            row.parent.clone(),
        ),
        _ => (None, row.parent.clone()),
    }
}
