use super::*;
use frank_session::session::store_caps::resolve_transcript;
use frank_session::session::transcript_offload::refuse_moved;

impl LaneRuntime {
    /// The settled lane a revive continues: it must not be running, its session file must be the one
    /// the spawn resumes and still be there, plain or compressed, and no later lane may already continue
    /// it. A task revive's lane must also belong to the spawning parent. Returns that lane's width cap,
    /// which the revive keeps when its request names none. A mirrored lane is refused in `admit`, with
    /// its machine named.
    pub(super) fn check_revive_source(
        &self,
        prior: &str,
        resume: Option<&Path>,
        parent: Option<&str>,
        by: Reviver,
    ) -> Result<Option<WidthCap>, SpawnFailure> {
        self.orch.borrow_mut().restore(prior);
        let orch = self.orch.borrow();
        let Some(lane) = orch.lane(prior) else {
            return Err(format!("no lane {prior} to revive").into());
        };
        // A task child is revived only by the lane that spawned it, or by a lane that revived that
        // spawner (its `revived_from` chain). An operator revives any lane.
        if by == Reviver::Task && !task_parent_accepts(&orch, lane.parent.as_deref(), parent) {
            return Err(format!("lane {prior} belongs to another parent").into());
        }
        if let Some(successor) = orch.successor_anywhere(prior) {
            return Err(format!("{successor} already resumes this session").into());
        }
        if lane.state == LaneState::Running {
            return Err(format!("lane {prior} is still running: use `frank lane send`").into());
        }
        let unsaved =
            || SpawnFailure::from(format!("lane {prior} did not save the session file this spawn resumes"));
        let Some(file) = resume.filter(|file| lane.transcript.as_deref() == Some(*file)) else {
            return Err(unsaved());
        };
        // A mirrored lane's file is on its own machine, and `admit` refuses it by that name.
        if lane.remote.is_none() && resolve_transcript(file).is_none() {
            refuse_moved(file).map_err(|error| SpawnFailure::from(format!("{error:#}")))?;
            return Err(unsaved());
        }
        let width_cap = lane.width_cap.clone();
        drop(orch);
        self.release_open_session(file)?;
        Ok(width_cap)
    }

    /// Allocates the workspace of a write lane revived from the worktree lane `origin_id`. It reopens
    /// that lane's worktree on the origin's branch, and the revived lane's row names that branch too.
    pub(super) async fn allocate_revived(
        &self,
        lane: &str,
        mut request: LaneWorkspaceRequest,
        origin_id: String,
    ) -> Result<Result<LaneWorkspace, AllocError>, tokio::task::JoinError> {
        let (owner_id, branch, persisted_start, root) = {
            let orch = self.orch.borrow();
            match orch.lane_or_archived(&origin_id) {
                Some(row) => {
                    let owner = super::resume::workspace_owner(&orch, &row);
                    let root = self.lane_root(&owner, &row);
                    (owner, row.branch.clone(), row.start_head.clone(), root)
                }
                None => (origin_id.clone(), None, None, self.workspace_root.clone()),
            }
        };
        if let Some(branch) = branch {
            self.orch.borrow_mut().set_branch(lane, branch);
        }
        request.root = root;
        tokio::task::spawn_blocking(move || {
            LaneWorkspace::allocate_revive(request, &owner_id, persisted_start)
        })
        .await
    }
}
