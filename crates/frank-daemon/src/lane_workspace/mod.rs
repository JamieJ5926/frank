//! Lane workspaces: the checkout a lane was spawned in, or a private git worktree, branch, and
//! index. A write lane in a git repository gets its own worktree unless its spawn is `shared`,
//! whatever its `cwd` is. A shared write lane edits its parent's checkout, as a reference harness's
//! non-isolated tasks do, and the parent commits what it wrote. A write lane sets no cargo target, so
//! cargo builds in the `target` of the tree the lane edits: its worktree's, or the checkout's. A
//! read-only lane builds in `tmp/target` under its lane dir. No lane builds into the warm target.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use crate::lanes::settle::{GitEnd, run_git};

mod cargo;
mod landed;
mod lane_roots;
pub(crate) mod retire;
mod settle;
mod stash;
mod shell_git;
mod shell_guard;
mod shell_scan;
mod unsaved;

pub use cargo::cargo_refusal;
pub(crate) use cargo::AUTO_PLACED_SEATS;
use landed::{LandedBase, behind_note_text, commit_of, commits_behind, landed_base, resolve_base};
pub use lane_roots::{lane_ids_with_branch, lane_root};
pub use settle::Settle;
use settle::commit_lane_leftovers;

pub use retire::{
    holds_only_daemon_files, retire_daemon_files_dir, retire_tmp_lane_dirs, retire_verify_scratch,
    sweep_lane_targets, sweep_retired, sweep_verify_scratch, take_back,
};
pub use shell_guard::{shell_refusal, shell_refuses_git_write_in_main_worktree};
use shell_scan::{first_operand, first_operand_at, reads_only};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneCapability {
    ReadOnly,
    Write,
}
#[derive(Debug, Clone)]
pub struct LaneWorkspaceRequest {
    /// Forces a worktree for a write or read-only lane. False leaves a read-only lane, and a write
    /// lane that is shared or outside a repository, in `source` itself. A `base` always gets a worktree,
    /// because only a worktree can start at a commit.
    pub isolated: bool,
    pub source: PathBuf,
    pub lane_id: String,
    /// The lane this allocation revives, when it is a revive: its settle saved leftovers to
    /// `frank/wip/<revived_from>`, and the fresh worktree takes that tree as uncommitted changes.
    pub revived_from: Option<String>,
    pub capability: LaneCapability,
    pub root: PathBuf,
    /// The lanes root `source` sits under, used only to tell whether `source` is a lane's own
    /// worktree (`is_lane_worktree`). `root` is where the new worktree, or an in-place read-only
    /// lane's scratch dir, is made.
    pub source_root: PathBuf,
    /// The commit to start the lane's branch at. `None` starts at the tip of the checkout's default
    /// branch on its remote, fetched first, so a lane starts on what has landed rather than on the
    /// local branch the checkout sits on; a checkout with no remote starts at its `HEAD`. A failed
    /// fetch starts at the last fetched tip, else at `HEAD`, and the lane is told. A source
    /// inside another lane's worktree starts at that worktree's `HEAD` instead, so a worker builds on
    /// the commits its Frank unit made. A read-only lane with a base gets its own worktree at that commit
    /// instead of sharing the checkout; with no base and not `isolated` it starts at no commit and
    /// reads `source` as it stands.
    pub base: Option<String>,
    /// What every commit of this lane's leftover work carries: its trailer and the settle excludes.
    pub settle: Settle,
    /// How long one remote git command of the allocation may run (`task.claimPushTimeoutSecs`).
    pub fetch_timeout: std::time::Duration,
    /// Workers git's parallel checkout uses to fill a new worktree (`lanes.checkoutWorkers`). 0 leaves
    /// git's own `checkout.workers` in effect.
    pub checkout_workers: usize,
}

pub enum AllocError {
    ParentNotRepo(PathBuf),
    InvalidLaneId(String),
    /// The commit a spawn named is not in the checkout and could not be fetched.
    BaseMissing {
        base: String,
        detail: String,
    },
    Io(std::io::Error),
    Git(String),
}

impl From<std::io::Error> for AllocError {
    fn from(e: std::io::Error) -> Self {
        AllocError::Io(e)
    }
}

impl std::fmt::Display for AllocError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AllocError::ParentNotRepo(p) => write!(f, "not a git repo: {}", p.display()),
            AllocError::BaseMissing { base, detail } => {
                write!(f, "base commit {base} is unavailable: {detail}")
            }
            AllocError::InvalidLaneId(id) => write!(f, "invalid lane id: {id}"),
            AllocError::Io(e) => write!(f, "{e}"),
            AllocError::Git(s) => write!(f, "git: {s}"),
        }
    }
}

/// The same plain words as `Display`: a refused spawn formats this form for its caller.
impl std::fmt::Debug for AllocError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for AllocError {}

#[derive(Debug)]
pub enum GitError {
    StashRefused,
    MutatingRefused(String),
    Io(std::io::Error),
    Failed { status: i32, stderr: String },
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitError::StashRefused => write!(f, "git stash is refused"),
            GitError::MutatingRefused(op) => {
                write!(f, "lane workspace is read-only: git {op} is refused")
            }
            GitError::Io(e) => write!(f, "{e}"),
            GitError::Failed { status, stderr } => write!(f, "git exit {status}: {stderr}"),
        }
    }
}

impl std::error::Error for GitError {}

/// Drop retires a write lane's worktree and lane dir while retaining its branch, so commits remain
/// recoverable after settlement. A worktree lane's tmp and its worktree's cargo target sit in the
/// lane dir and go with it. Callers must join child work before
/// drop; Drop-before-wait pulls the tree from under a live child. Drop returns at once, since the
/// event-loop thread that drops a workspace must not wait on a slow delete. A workspace the caller
/// committed with `commit_leftovers` has its lane dir renamed aside by the drop itself and deleted
/// by a thread; any other is committed, renamed and deleted by a thread (see `retire.rs`). A
/// read-only lane in its checkout has only its scratch dir retired.
#[derive(Debug)]
pub struct LaneWorkspace {
    capability: LaneCapability,
    cwd: PathBuf,
    git_index_file: Option<PathBuf>,
    parent_repo: PathBuf,
    write: Option<WriteLane>,
    /// A revived lane's saved work conflicted when it was applied at allocation: the sentence its
    /// first message carries. `None` when nothing conflicted or nothing was saved.
    wip_note: Option<String>,
    /// The source lane whose saved work this workspace applied cleanly at allocation, as
    /// `(lane, exact wip sha read)`. The ref is dropped only when the lane is admitted (see
    /// [`LaneWorkspace::consume_applied_wip`]); a spawn refused after allocation leaves the ref,
    /// so a retry of the revive still finds the work.
    applied_wip: Option<(String, String)>,
    /// The lane dir `<root>/<lane id>` of a lane without a worktree of its own (a read-only or
    /// shared write lane in its checkout, or a lane outside every repository), which holds only
    /// its scratch and goes on drop. `None` for a worktree lane, whose lane dir `write` holds.
    scratch_dir: Option<PathBuf>,
    /// What the lane's first message says about code behind the remote: the checkout a read-only
    /// lane reads, or the commit a worktree started at when fetching failed or found no tip.
    /// Apart from `wip_note`, which is repeated on wake.
    behind_note: Option<String>,
}

#[derive(Debug)]
struct WriteLane {
    lane_dir: PathBuf,
    /// Set by [`LaneWorkspace::commit_leftovers`]: the lane's work had ended and the worktree held
    /// nothing uncommitted. Dropping such a workspace renames the lane dir at once instead of after
    /// a commit.
    committed: bool,
    /// The commit the lane's branch started on: at allocation the base it was cut at, at reopen
    /// the persisted allocation SHA (`persisted_start` in `reopen`): `None` for an older row that
    /// recorded none, even when the branch tip is still readable — reopen never counts from that
    /// tip. The settle push counts commits past it, so a lane that added none pushes nothing.
    /// `None` makes the settle push fall back to `lanes.reviewBase` (see `push_lane_branch` in
    /// `lanes/runtime/git.rs`).
    start_sha: Option<String>,
    /// What the retire path commits leftover work with.
    settle: Settle,
    /// True for a read-only lane's detached worktree: no lane branch exists, so its settle
    /// saves nothing (see `commit_leftovers`) and no push may read its `start_sha`. The
    /// lane-dir `.detached` marker records it across a restart (see `reopen`).
    detached: bool,
}

impl LaneWorkspace {
    /// Re-open the workspace a lane left behind when the daemon died, so a revived write lane runs
    /// in the worktree that holds its work, not a new one. `None` when nothing was left to re-open,
    /// or the worktree's rebuild never finished ([`worktree_kept`](crate::orch::registry::worktree_kept)),
    /// so the caller rebuilds it and replays the saved work.
    pub fn reopen(
        root: &Path,
        lane_id: &str,
        source: PathBuf,
        settle: &Settle,
        persisted_start: Option<String>,
    ) -> Option<Self> {
        let lane_dir = root.join(lane_id);
        retire::take_back(&lane_dir);
        if !is_valid_lane_id(lane_id) {
            return None;
        }
        if !crate::orch::registry::worktree_kept(&lane_dir, true) {
            return None;
        }
        let wt = lane_dir.join("wt");
        let (source, cwd) = match repo_place(&source) {
            Some((repo, sub)) => (repo, in_worktree(&wt, &sub)),
            None => (source, wt),
        };
        // A rebuild that replayed saved work left its `(lane, sha)` record and, on conflict, its
        // note in the lane dir: admission consumes the ref from the record, and the conflicted
        // lane reads the note in its first message. Both are one-shot reads; a corrupt record is
        // ignored and the ref stands either way.
        let applied_wip = std::fs::read_to_string(lane_dir.join(WIP_APPLIED))
            .ok()
            .and_then(|text| {
                let mut parts = text.split_whitespace();
                match (parts.next(), parts.next()) {
                    (Some(from), Some(wip)) => Some((from.to_owned(), wip.to_owned())),
                    _ => None,
                }
            });
        let wip_note = std::fs::read_to_string(lane_dir.join(WIP_NOTE))
            .ok()
            .filter(|note| !note.is_empty())
            .inspect(|_| {
                let _ = std::fs::remove_file(lane_dir.join(WIP_NOTE));
            });
        // A kept worktree whose lane dir carries the detached marker is a detached read-only
        // lane's: no branch was ever created for it, so it reopens detached and its settle
        // saves nothing. A writer whose branch was deleted has no marker, so it reopens as a
        // writer and keeps the old save-failure behaviour.
        let detached = lane_is_detached(&lane_dir);
        // The persisted allocation sha when one was recorded. When none was (a row a
        // pre-upgrade writer left, resumed with its unpublished tip already on the branch),
        // there is no start to count from here: `None` makes the settle push fall back to
        // `lanes.reviewBase`, so those commits still push. Counting from the current tip
        // would skip them. A detached lane records none either way.
        let start_sha = if detached { None } else { persisted_start };
        Some(Self {
            capability: LaneCapability::Write,
            cwd,
            git_index_file: None,
            parent_repo: source,
            wip_note,
            applied_wip,
            scratch_dir: None,
            behind_note: None,
            write: Some(WriteLane {
                lane_dir,
                committed: false,
                // A reopened lane starts counting from its persisted allocation sha; with
                // none recorded, from nothing here (the settle falls back to `reviewBase`).
                start_sha,
                settle: settle.clone(),
                detached,
            }),
        })
    }

    /// The workspace of a lane that ran without a worktree of its own (a read-only or shared write
    /// lane in a checkout, or any such lane outside every repository), after the daemon died: it
    /// has no worktree for [`Self::reopen`] to find, but its shell still gets the scratch dir under
    /// its own id. `None` for an invalid lane id. A reader outside a repository keeps the path its
    /// row names uncanonicalized, as at allocation; a writer's cwd was resolved at allocation.
    pub fn reopen_checkout(
        root: &Path,
        lane_id: &str,
        source: PathBuf,
        capability: LaneCapability,
    ) -> Option<Self> {
        if !is_valid_lane_id(lane_id) {
            return None;
        }
        let canonical = source.canonicalize().unwrap_or_else(|_| source.clone());
        let place = repo_place(&canonical);
        let (cwd, parent_repo) = match (&place, capability) {
            (Some((repo, _)), _) => (canonical, repo.clone()),
            (None, LaneCapability::ReadOnly) => (source, PathBuf::new()),
            (None, LaneCapability::Write) => (canonical, PathBuf::new()),
        };
        let lane_dir = root.join(lane_id);
        retire::take_back(&lane_dir);
        let mut workspace = Self::in_checkout(capability, cwd, parent_repo);
        workspace.scratch_dir = Some(lane_dir);
        Some(workspace)
    }

    /// Checks out a write lane's worktree again, at `lane_dir/wt`, from the lane's own branch, which
    /// a retire leaves in the parent repo. A restart calls it for a lane whose worktree is gone, so
    /// the lane resumes in place; `reopen` then finds the worktree.
    pub fn rebuild(root: &Path, lane_id: &str, source: &Path) -> Result<(), AllocError> {
        let lane_dir = root.join(lane_id);
        retire::take_back(&lane_dir);
        if !is_valid_lane_id(lane_id) {
            return Err(AllocError::InvalidLaneId(lane_id.to_owned()));
        }
        let (repo, _) =
            repo_place(source).ok_or_else(|| AllocError::ParentNotRepo(source.to_path_buf()))?;
        let wt = lane_dir.join("wt");
        std::fs::create_dir_all(&lane_dir)?;
        // A worktree whose dir is gone still holds its branch in the repo until pruned, and `add` refuses a
        // branch that a registered worktree uses.
        let pruned = parent_git(&repo).args(["worktree", "prune"]).output()?;
        if !pruned.status.success() {
            return Err(AllocError::Git(
                String::from_utf8_lossy(&pruned.stderr).into_owned(),
            ));
        }
        // The rebuilding marker sits in the lane dir, written BEFORE `worktree add`: a checkout
        // whose replay is unfinished must never be reused as kept, and a marker that cannot be
        // written (or a daemon that stops between the add and the replay) would otherwise leave
        // wt/.git standing with no replay. `worktree_kept` reads it; a leftover marker on the next
        // rebuild removes the half-built checkout first, or `add` refuses the occupied path. The
        // source wip ref is NOT dropped here: rebuild finishes before admission, so the ref --
        // recorded in the applied-wip file -- survives until a resume consumes it once admitted.
        // If clearing the marker fails, the next rebuild deletes the checkout and replays from
        // the still-present ref, so the saved work is never in exactly one dying place.
        const REBUILDING: &str = ".wip-rebuilding";
        let rebuilding_marker = lane_dir.join(REBUILDING);
        if rebuilding_marker.exists() {
            let _ = std::fs::remove_dir_all(&wt);
            let _ = parent_git(&repo).args(["worktree", "prune"]).output();
        }
        std::fs::write(&rebuilding_marker, "").map_err(|error| {
            AllocError::Git(format!(
                "lane {lane_id} rebuilt worktree not marked before checkout: {error}"
            ))
        })?;
        // A detached lane has no branch to add: its worktree is checked out detached at the
        // commit recorded at allocation, or, for a lane allocated before that record existed,
        // at the source repo's current HEAD. Either way `add --detach <wt> <sha>` creates no lane
        // branch ref, and a missing record never fails the rebuild: a detached lane's
        // uncommitted files are discarded at settle anyway (`commit_leftovers` saves nothing).
        let mut add = parent_git(&repo);
        if lane_is_detached(&lane_dir) {
            // The recorded sha counts only while this repo still holds that object; a record
            // naming a commit the repo lacks falls back to HEAD exactly as a missing one does.
            let head = detached_head(&lane_dir)
                .and_then(|sha| commit_of(&repo, &sha).ok())
                .or_else(|| commit_of(&repo, "HEAD").ok())
                .ok_or_else(|| {
                    AllocError::Git(format!(
                        "lane {lane_id} is detached and neither its recorded commit nor the source HEAD resolves, so its worktree cannot be rebuilt"
                    ))
                })?;
            add.args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "worktree",
                "add",
                "--detach",
            ])
            .arg(&wt)
            .arg(&head);
        } else {
            let branch = crate::lanes::git_peer::lane_branch(lane_id);
            add.args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "worktree",
                "add",
            ])
            .arg(&wt)
            .arg(&branch);
        }
        let out = run_worktree_add(&repo, &mut add)?;
        if !out.status.success() {
            return Err(AllocError::Git(
                String::from_utf8_lossy(&out.stderr).into_owned(),
            ));
        }
        let outcome = reapply_wip(&wt, lane_id);
        match &outcome {
            Ok(WipApply::Clean(from, wip)) => {
                record_applied_wip(&lane_dir, from, wip);
                if let Err(error) = std::fs::remove_file(&rebuilding_marker) {
                    eprintln!(
                        "frank-daemon: lane {lane_id} rebuilt-worktree marker not cleared ({error}); the wip ref still holds the saved work for a replay"
                    );
                }
            }
            Ok(WipApply::Conflicted(from, wip)) => {
                // A conflicted replay is finished: the markers are in the tree and the ref stays.
                // The note rides in a lane-dir file so the resumed lane reads it in its first
                // message (`reopen` picks it up), not only on the daemon's stderr.
                let _ = std::fs::write(lane_dir.join(WIP_NOTE), wip_note_text(from, wip));
                if let Err(error) = std::fs::remove_file(&rebuilding_marker) {
                    eprintln!(
                        "frank-daemon: lane {lane_id} rebuilt-worktree marker not cleared ({error}); conflict markers are in place and frank/wip/{lane_id} still holds the saved commit"
                    );
                } else {
                    eprintln!(
                        "frank-daemon: lane {lane_id} saved work conflicted in its rebuilt worktree; conflict markers are in place and frank/wip/{lane_id} still holds the saved commit"
                    );
                }
            }
            Err(error) => {
                // Remove the half-built worktree so no resume reuses it: the marker also stays, so
                // `worktree_kept` reports the leftover as not kept and the retry rebuilds and
                // replays again rather than resuming in it without the saved work.
                let removed_ok = match parent_git(&repo)
                    .args(["worktree", "remove", "--force"])
                    .arg(&wt)
                    .output()
                {
                    Ok(out) => out.status.success(),
                    Err(_) => false,
                };
                let gitfile = dot_git(&wt);
                if !removed_ok && gitfile.exists() {
                    let _ = std::fs::remove_dir_all(&wt);
                    let _ = parent_git(&repo).args(["worktree", "prune"]).output();
                }
                return Err(AllocError::Git(format!(
                    "lane {lane_id} saved work not restored into its rebuilt worktree: {error}; frank/wip/{lane_id} still holds it"
                )));
            }
        }
        Ok(())
    }

    /// A lane that runs in the checkout it was spawned in: no worktree and no branch.
    fn in_checkout(capability: LaneCapability, cwd: PathBuf, parent_repo: PathBuf) -> Self {
        Self {
            capability,
            cwd,
            git_index_file: None,
            parent_repo,
            wip_note: None,
            applied_wip: None,
            scratch_dir: None,
            behind_note: None,
            write: None,
        }
    }

    /// The sentence this lane's first message carries when the checkout it reads is behind the
    /// remote default branch, or its worktree may have started behind it.
    pub fn behind_note(&self) -> Option<&str> {
        self.behind_note.as_deref()
    }

    /// The sentence this lane's first message carries when its revived saved work conflicted at
    /// allocation, or `None` when nothing conflicted.
    pub fn wip_note(&self) -> Option<&str> {
        self.wip_note.as_deref()
    }

    /// Drops the source lane's wip ref this workspace applied at allocation, compare-and-delete
    /// on the exact sha read. Call once the lane is admitted (its job is live): a spawn refused
    /// before admission drops the workspace without calling this, so the ref survives for the
    /// retry. A newer save that advanced the ref keeps it. The lane-dir record is cleared with
    /// it, so a later `reopen` does not delete a newer save under the same name. Git runs on the
    /// blocking pool, since callers are on the daemon's event loop; it runs in the source
    /// repository, which outlives a lane that settles first, and a daemon that dies before it ran
    /// leaves the record for `reopen`. Call inside a tokio runtime, and await the returned job
    /// before the lane runs: a lane rebuilt under its source's name saves to the same ref, finds
    /// the tree already there and writes nothing, so a delete landing after that save loses it.
    pub fn consume_applied_wip(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        self.applied_wip.take().map(|(from, wip)| {
            let repo = self.parent_repo.clone();
            let record = self.write.as_ref().map(|write| write.lane_dir.join(WIP_APPLIED));
            tokio::task::spawn_blocking(move || {
                drop_applied_wip(&repo, &from, &wip);
                if let Some(record) = record {
                    let _ = std::fs::remove_file(record);
                }
            })
        })
    }

    /// Whether the lane has a worktree of its own, which settling commits into and removes.
    pub fn has_worktree(&self) -> bool {
        self.write.is_some()
    }

    /// Whether this is a read-only lane's detached worktree: no lane branch exists for it, so
    /// nothing may name one. Distinct from `start_sha().is_none()`: a writer reopened without a
    /// persisted start has none too, but its branch does exist.
    pub fn is_detached(&self) -> bool {
        self.write.as_ref().is_some_and(|write| write.detached)
    }

    pub fn worktree(&self) -> Option<PathBuf> {
        self.write.as_ref().map(|write| write.lane_dir.join("wt"))
    }

    /// The commit this lane started on, which its settle push counts its own commits from.
    /// `None` for a lane in its parent's checkout (`in_checkout`: no branch of its own to push),
    /// and for a reopened lane whose persisted row recorded no start SHA — even when the branch
    /// tip is readable, reopen assigns only `persisted_start` — so the settle push falls back to
    /// `lanes.reviewBase`.
    pub fn start_sha(&self) -> Option<&str> {
        self.write.as_ref().and_then(|write| write.start_sha.as_deref())
    }

    /// The workspace of a lane revived from `origin_id`: its settled worktree reopened in place when
    /// it is still there, else rebuilt on the origin's branch and reopened.
    pub fn for_revive(
        root: &Path,
        origin_id: &str,
        source: &Path,
        settle: &Settle,
        persisted_start: Option<String>,
    ) -> Result<Self, AllocError> {
        if let Some(workspace) = Self::reopen(
            root,
            origin_id,
            source.to_path_buf(),
            settle,
            persisted_start.clone(),
        ) {
            return Ok(workspace);
        }
        Self::rebuild(root, origin_id, source)?;
        Self::reopen(
            root,
            origin_id,
            source.to_path_buf(),
            settle,
            persisted_start,
        )
        .ok_or_else(|| {
            AllocError::Git(format!(
                "lane {origin_id} worktree did not reopen after its rebuild"
            ))
        })
    }

    /// `for_revive` for a request: the source is canonicalized as `allocate_request` does, and the
    /// origin's worktree is reopened from the request's root.
    pub fn allocate_revive(
        request: LaneWorkspaceRequest,
        origin_id: &str,
        persisted_start: Option<String>,
    ) -> Result<Self, AllocError> {
        let source = request
            .source
            .canonicalize()
            .unwrap_or_else(|_| request.source.clone());
        Self::for_revive(
            &request.root,
            origin_id,
            &source,
            &request.settle,
            persisted_start,
        )
    }

    pub fn allocate_request(req: LaneWorkspaceRequest) -> Result<Self, AllocError> {
        let source = req
            .source
            .canonicalize()
            .unwrap_or_else(|_| req.source.clone());
        let Some((repo, sub)) = repo_place(&source) else {
            if req.base.is_none() {
                if !is_valid_lane_id(&req.lane_id) {
                    return Err(AllocError::InvalidLaneId(req.lane_id));
                }
                // A reader outside a repository runs at the path its row names; a writer's path
                // was resolved at allocation.
                let cwd = if req.capability == LaneCapability::Write {
                    source
                } else {
                    req.source.clone()
                };
                let mut workspace = Self::in_checkout(req.capability, cwd, PathBuf::new());
                workspace.scratch_dir = Some(req.root.join(&req.lane_id));
                return Ok(workspace);
            }
            return Err(AllocError::ParentNotRepo(source));
        };
        let mut workspace = match (req.capability, req.base.as_deref()) {
            // A reader writes nothing, so it needs no tree of its own. A checkout behind its remote
            // must not be read silently, so the lane is told how far behind it is; a lane's
            // own worktree is meant to differ from the trunk, so it gets no such note.
            (LaneCapability::ReadOnly, None) if !req.isolated => {
                if !is_valid_lane_id(&req.lane_id) {
                    return Err(AllocError::InvalidLaneId(req.lane_id));
                }
                let behind_note = (!is_lane_worktree(&repo, &req.source_root))
                    .then(|| commits_behind(&repo))
                    .flatten()
                    .map(|(remote, count)| behind_note_text(&repo, &remote, count));
                let mut workspace = Self::in_checkout(LaneCapability::ReadOnly, source, repo);
                workspace.scratch_dir = Some(req.root.join(&req.lane_id));
                workspace.behind_note = behind_note;
                return Ok(workspace);
            }
            (LaneCapability::Write, None) if !req.isolated => {
                if !is_valid_lane_id(&req.lane_id) {
                    return Err(AllocError::InvalidLaneId(req.lane_id));
                }
                let mut workspace = Self::in_checkout(LaneCapability::Write, source, repo);
                workspace.scratch_dir = Some(req.root.join(&req.lane_id));
                return Ok(workspace);
            }
            (LaneCapability::ReadOnly, base) => {
                // A read-only lane with a base gets a detached worktree at that commit: no lane
                // branch is created, so nothing of its is ever pushed. It passes no revived-from
                // lane, so it also replays no saved work onto the detached HEAD.
                let mut workspace = allocate_write(
                    repo,
                    &req.root,
                    &req.source_root,
                    &req.lane_id,
                    None,
                    base,
                    req.settle.clone(),
                    true,
                    req.fetch_timeout,
                    req.checkout_workers,
                )?;
                workspace.capability = LaneCapability::ReadOnly;
                workspace
            }
            (LaneCapability::Write, base) => allocate_write(
                repo,
                &req.root,
                &req.source_root,
                &req.lane_id,
                req.revived_from.as_deref(),
                base,
                req.settle.clone(),
                false,
                req.fetch_timeout,
                req.checkout_workers,
            )?,
        };
        workspace.cwd = in_worktree(&workspace.cwd, &sub);
        Ok(workspace)
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn git_index_file(&self) -> Option<&Path> {
        self.git_index_file.as_deref()
    }

    /// The lane's own directory `<root>/<lane id>`: a worktree lane's lane dir, or the lane's
    /// scratch dir for a lane without a worktree of its own.
    pub fn lane_dir(&self) -> Option<&Path> {
        self.write
            .as_ref()
            .map(|write| write.lane_dir.as_path())
            .or(self.scratch_dir.as_deref())
    }

    pub fn env(&self) -> Vec<(String, String)> {
        let mut env = Vec::with_capacity(4);
        if let Some(index) = &self.git_index_file {
            env.push((
                "GIT_INDEX_FILE".to_owned(),
                index.to_string_lossy().into_owned(),
            ));
        }
        // A lane's scratch (TMPDIR, and FRANK_SCRATCH, which tools/move-module.py, build-slot.sh
        // and scratch.sh read) lives in its lane dir and goes when the lane does. Every lane has
        // a lane dir (worktree or scratch).
        if let Some(lane_dir) = self.lane_dir() {
            let tmp = lane_dir.join("tmp");
            let _ = std::fs::create_dir_all(&tmp);
            // A reader's build stays out of the checkout it reads and goes with its scratch. A write
            // lane names no target, so cargo builds in the `target` of the tree the lane edits. A
            // detached worktree is a reader's, and `reopen` gives it the write capability.
            if self.capability == LaneCapability::ReadOnly || self.is_detached() {
                env.push((
                    "CARGO_TARGET_DIR".to_owned(),
                    tmp.join("target").to_string_lossy().into_owned(),
                ));
            }
            let tmp = tmp.to_string_lossy().into_owned();
            env.push(("TMPDIR".to_owned(), tmp.clone()));
            env.push(("FRANK_SCRATCH".to_owned(), tmp));
        }
        env
    }

    pub fn git(&self, args: &[&str]) -> Result<Output, GitError> {
        if self.capability == LaneCapability::ReadOnly
            && let Some(end) = first_operand_at(args)
            && !reads_only(
                args[end].trim_matches(['"', '\'']),
                &args[end + 1..],
            )
        {
            return Err(GitError::MutatingRefused(
                args[end].trim_matches(['"', '\'']).to_owned(),
            ));
        }
        stash::refuse_if_stash(args)?;
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&self.cwd).args(args);
        if let Some(index) = &self.git_index_file {
            cmd.env("GIT_INDEX_FILE", index);
        }
        let out = cmd.output().map_err(GitError::Io)?;
        if !out.status.success() {
            return Err(GitError::Failed {
                status: out.status.code().unwrap_or(-1),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            });
        }
        Ok(out)
    }
}

impl LaneWorkspace {
    /// Save whatever a write lane left uncommitted in its worktree as a commit on `frank/wip/<id>`,
    /// so removing the worktree never deletes work and the lane branch never moves at a settle.
    /// Returns the commit this save wrote and whether the wip ref holds a saved commit afterwards:
    /// `Ok((None, true))` is nothing new to save over an earlier save, `Ok((None, false))` a ref no
    /// save ever wrote. Safe to run again: a second run finds the tree already saved. Call it once the lane's work has ended: a workspace
    /// it succeeded on is dropped without committing again.
    pub fn commit_leftovers(&mut self, settle: &Settle) -> Result<(Option<String>, bool), String> {
        let Some(write) = &mut self.write else {
            return Ok((None, false));
        };
        // A detached read-only lane has no lane branch, and `save_dirt` (settle.rs) hard-fails
        // reading that ref, so its tree is never saved: the lane was read-only, so there is
        // nothing to hand over. `committed` is set so the drop renames the dir aside at once
        // instead of re-running the save on the retire thread.
        if write.detached {
            write.committed = true;
            return Ok((None, false));
        }
        // Not committed until the save lands: a failed save leaves the retire path to save again,
        // so the flag is cleared before it runs.
        write.committed = false;
        // No row reaches this workspace, so the lane's own default branch is used, as before.
        let saved = commit_lane_leftovers(&write.lane_dir, None, settle)?;
        write.committed = true;
        Ok(saved)
    }
}

/// Whether `ancestor` is an ancestor of `commit` in `dir`'s repository. `git merge-base --is-ancestor`
/// exits 0 for yes and 1 for no; any other exit is an error, so a broken repository never reads as "no".
fn is_ancestor(dir: &Path, ancestor: &str, commit: &str) -> Result<bool, String> {
    git_answer(dir, &["merge-base", "--is-ancestor", ancestor, commit]).map(|yes| yes.is_some())
}

/// The commit `rev` names in `dir`, or `None` when it names nothing: `rev-parse --verify --quiet` exits 1
/// for a missing ref and for an unborn HEAD. Any other failure is an error.
fn named_commit(dir: &Path, rev: &str) -> Result<Option<String>, String> {
    git_answer(dir, &["rev-parse", "--verify", "--quiet", rev])
}

/// How long one git command of [`git_end`] may run. A quiet `git add` of a large worktree is healthy for
/// minutes, so the limit only ends a git that is stuck.
const GIT_DEADLINE_SECS: u64 = 300;
/// How often a running git command of [`git_end`] is checked for its exit.
const GIT_POLL_MS: u64 = 10;

/// One git command in `dir`, hooks off, the caller's index unused and no credential prompt, in a
/// process group that is ended after [`GIT_DEADLINE_SECS`]. A timeout is an error, and so is an exit 0
/// whose output or input did not reach its end, so neither reads as an empty answer. Any other exit
/// status is the caller's to judge.
fn git_end(dir: &Path, args: &[&str], input: &[u8]) -> Result<GitEnd, String> {
    let mut command = parent_git(dir);
    command
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .stdin(Stdio::null());
    let name = git_name(dir, args);
    let end = run_git(
        &mut command,
        &name,
        input,
        std::time::Duration::from_secs(GIT_DEADLINE_SECS),
        std::time::Duration::from_millis(GIT_POLL_MS),
    )?;
    if end.status.success() && !end.whole {
        return Err(format!("{name} exited 0 before its output or input reached the end"));
    }
    Ok(end)
}

/// What errors call the git command `args` in `dir`: its verb and the folder.
fn git_name(dir: &Path, args: &[&str]) -> String {
    format!("git {} in {}", first_operand(args).unwrap_or_default(), dir.display())
}

/// The error for a git command that ended with a status its caller does not take: the verb, the folder,
/// and git's stderr, or the status when git wrote none.
fn git_failed(dir: &Path, args: &[&str], end: &GitEnd) -> String {
    let name = git_name(dir, args);
    let stderr = String::from_utf8_lossy(&end.stderr);
    match stderr.trim() {
        "" => format!("{name}: {}", end.status),
        stderr => format!("{name}: {stderr}"),
    }
}

/// [`git_end`] for a command whose exit 1 is an answer: its trimmed stdout at exit 0, `None` at exit 1,
/// and an error at any other end.
fn git_answer(dir: &Path, args: &[&str]) -> Result<Option<String>, String> {
    let end = git_end(dir, args, &[])?;
    match end.status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&end.stdout).trim().to_owned())),
        Some(1) => Ok(None),
        _ => Err(git_failed(dir, args, &end)),
    }
}

/// The stdout of one [`git_end`] command, or an error when git did not exit 0.
fn git_out(dir: &Path, args: &[&str]) -> Result<String, String> {
    git_bytes(dir, args, &[]).map(|out| String::from_utf8_lossy(&out).into_owned())
}

/// [`git_out`] with `input` on the command's stdin, returning stdout as raw bytes: a path git
/// prints is not UTF-8 in general.
fn git_bytes(dir: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
    let end = git_end(dir, args, input)?;
    if end.status.success() {
        Ok(end.stdout)
    } else {
        Err(git_failed(dir, args, &end))
    }
}

/// How a claim repo's settle commit and push behave (`task.claim*`).
#[derive(Debug, Clone)]
pub struct VaultPolicy {
    /// Whether an ahead repo is pushed to origin (`task.claimPush`).
    pub push: bool,
    /// How long one `git push` may run before it is killed (`task.claimPushTimeoutSecs`).
    pub push_timeout: std::time::Duration,
    /// How often a running push is checked for exit (`task.claimPushPollMs`).
    pub push_poll: std::time::Duration,
    /// Files larger than this many mebibytes (1024 * 1024 bytes) stay out of the commit (`task.claimMaxFileMb`).
    pub max_file_mb: u64,
    /// Directory names left out of the commit wherever they appear (`task.claimSkipDirs`).
    pub skip_dirs: Vec<String>,
}

impl VaultPolicy {
    /// [`VaultPolicy::max_file_mb`] in bytes.
    fn max_file_bytes(&self) -> u64 {
        self.max_file_mb * 1024 * 1024
    }
}

/// Print `line` to stderr the first time this exact text is seen in the daemon's life.
pub(crate) fn eprintln_once(line: &str) {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let mut seen = SEEN.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(line) {
        eprintln!("{line}");
        seen.insert(line.to_owned());
    }
}

/// [`commit_vault_dirt`] for a claim repo (`task.claimRepos`) at the settle of lane `lane`: the changes
/// the lane left uncommitted in `repo` become one commit on its checked-out branch, minus the
/// paths `policy` skips. A repo that is ahead of its upstream, or has no upstream, is pushed to
/// `origin` only when `policy.push` is on, through [`request_push`], so the settle never waits on
/// the network. A path that is not a work tree is skipped.
pub fn commit_vault_leftovers(
    repo: &Path,
    lane: &str,
    policy: &VaultPolicy,
    trailer: &str,
) -> Result<(), String> {
    // Two lanes settling into one repository at once would collide on its `.git/index.lock`.
    static SETTLE_COMMITS: RepoLocks = RepoLocks::new(BTreeMap::new());
    let lock = repo_lock(&SETTLE_COMMITS, repo);
    let _guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
    if git_out(repo, &["rev-parse", "--is-inside-work-tree"]).is_err() {
        return Ok(());
    }
    commit_vault_dirt(
        repo,
        &format!("vault: uncommitted changes at lane {lane} settle"),
        policy,
        trailer,
    )?;
    if git_out(repo, &["remote", "get-url", "origin"]).is_err() {
        return Ok(());
    }
    let ahead = git_out(repo, &["rev-list", "--count", "@{upstream}..HEAD"]);
    if matches!(ahead.as_deref().map(str::trim), Ok("0")) {
        return Ok(());
    }
    if !policy.push {
        eprintln!(
            "frank-daemon: vault push off, {} committed locally",
            repo.display()
        );
        return Ok(());
    }
    request_push(repo, policy.push_timeout, policy.push_poll);
    Ok(())
}

/// Stages the untracked and modified files of `repo` that `policy` keeps, and commits them with
/// `subject`. Skipped paths are summarized on stderr, never logged one by one: one line per
/// affected skipped dir, and one aggregate line each for symlink and size-cap skips. A repo with
/// nothing staged gets no commit.
fn commit_vault_dirt(
    repo: &Path,
    subject: &str,
    policy: &VaultPolicy,
    trailer: &str,
) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    // Paths are raw bytes: git prints a non-UTF-8 name as is, and only a log line is lossy.
    let staged = git_bytes(repo, &["diff", "--cached", "--name-only", "-z"], &[])?;
    let listed = git_bytes(
        repo,
        &[
            "ls-files",
            "-z",
            "--others",
            "--modified",
            "--exclude-standard",
        ],
        &[],
    )?;
    let staged_set: BTreeSet<&[u8]> = staged.split(|byte| *byte == 0).collect();
    let listed_set: BTreeSet<&[u8]> = listed.split(|byte| *byte == 0).collect();
    // A path staged with `add -f` can be ignored, so it is only listed through the index.
    let mut candidates: Vec<&[u8]> = staged_set
        .iter()
        .copied()
        .chain(listed.split(|byte| *byte == 0))
        .filter(|path| !path.is_empty())
        .collect();
    candidates.sort();
    candidates.dedup();
    let mut unstage: Vec<&[u8]> = Vec::new();
    // Classify skip-dir paths before any filesystem metadata, keyed by the full repo-relative
    // skipped dir (the prefix through the first matching parent component). Only paths that
    // survive this pass reach the symlink and size checks below, so a skipped tree costs no
    // per-file stat calls and no per-file log lines.
    let mut skipped_dirs: BTreeMap<PathBuf, usize> = BTreeMap::new();
    let mut remaining: Vec<&[u8]> = Vec::new();
    for raw in candidates {
        let path = Path::new(std::ffi::OsStr::from_bytes(raw));
        let mut prefix = PathBuf::new();
        let mut skipped_dir: Option<PathBuf> = None;
        if let Some(parent) = path.parent() {
            for component in parent.components() {
                let name = component.as_os_str();
                prefix.push(name);
                if policy
                    .skip_dirs
                    .iter()
                    .any(|dir| std::ffi::OsStr::new(dir) == name)
                {
                    skipped_dir = Some(prefix.clone());
                    break;
                }
            }
        }
        match skipped_dir {
            Some(dir) => {
                *skipped_dirs.entry(dir).or_insert(0) += 1;
                if staged_set.contains(raw) {
                    unstage.push(raw);
                }
            }
            None => remaining.push(raw),
        }
    }
    let mut keep: Vec<&[u8]> = Vec::new();
    let mut symlink_skips: usize = 0;
    let mut oversize_skips: usize = 0;
    for raw in remaining {
        let path = Path::new(std::ffi::OsStr::from_bytes(raw));
        // git refuses any pathspec that reaches through a symlink, and staging a symlink over
        // tracked files deletes them, so a symlink or a path beneath one is skipped.
        let linked = path
            .ancestors()
            .take_while(|dir| !dir.as_os_str().is_empty())
            .any(|dir| {
                std::fs::symlink_metadata(repo.join(dir))
                    .is_ok_and(|meta| meta.file_type().is_symlink())
            });
        let oversize = !linked
            && std::fs::symlink_metadata(repo.join(path))
                .is_ok_and(|meta| meta.len() > policy.max_file_bytes());
        if linked {
            symlink_skips += 1;
            if staged_set.contains(raw) {
                unstage.push(raw);
            }
        } else if oversize {
            oversize_skips += 1;
            if staged_set.contains(raw) {
                unstage.push(raw);
            }
        // A staged-only path is already in the index, so it needs no add. Adding a staged
        // removal would fail: the path is in neither the index nor the work tree.
        } else if listed_set.contains(raw) {
            keep.push(raw);
        }
    }
    for (dir, count) in &skipped_dirs {
        eprintln!(
            "frank-daemon: vault skip in {}: {count} path(s) in skipped dir {}",
            repo.display(),
            dir.display()
        );
    }
    if symlink_skips > 0 {
        eprintln!(
            "frank-daemon: vault skip in {}: {symlink_skips} path(s) through a symlink",
            repo.display()
        );
    }
    if oversize_skips > 0 {
        eprintln!(
            "frank-daemon: vault skip in {}: {oversize_skips} path(s) over {} MiB",
            repo.display(),
            policy.max_file_mb
        );
    }
    if !unstage.is_empty() {
        git_bytes(
            repo,
            &[
                "--literal-pathspecs",
                "reset",
                "-q",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            &unstage.join(&0u8),
        )?;
    }
    if !keep.is_empty() {
        git_bytes(
            repo,
            &[
                "--literal-pathspecs",
                "add",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            &keep.join(&0u8),
        )?;
    }
    if git_out(repo, &["diff", "--cached", "--name-only"])?
        .trim()
        .is_empty()
    {
        return Ok(());
    }
    let mut args = vec!["commit", "-q", "--no-verify", "-m", subject];
    if !trailer.is_empty() {
        args.extend(["-m", trailer]);
    }
    git_out(repo, &args).map(|_| ())
}

/// Repos with a push in flight, and whether one more push was asked for while it ran.
#[derive(Default)]
struct PushState {
    in_flight: bool,
    pending: bool,
}

static PUSHES: std::sync::Mutex<BTreeMap<PathBuf, PushState>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Pushes `repo` to origin on a detached thread, at most one push in flight per repo. A push asked
/// for while one runs marks the repo pending, and the running thread pushes once more when its push
/// ends, so any number of asks during one push cost one more push.
fn request_push(repo: &Path, timeout: std::time::Duration, poll: std::time::Duration) {
    let start = {
        let mut pushes = PUSHES.lock().unwrap_or_else(|poison| poison.into_inner());
        let state = pushes.entry(repo.to_path_buf()).or_default();
        if state.in_flight {
            state.pending = true;
            false
        } else {
            state.in_flight = true;
            true
        }
    };
    if !start {
        return;
    }
    let repo = repo.to_path_buf();
    std::thread::spawn(move || {
        loop {
            push_once(&repo, timeout, poll);
            let mut pushes = PUSHES.lock().unwrap_or_else(|poison| poison.into_inner());
            let state = pushes.entry(repo.clone()).or_default();
            if !std::mem::take(&mut state.pending) {
                state.in_flight = false;
                return;
            }
        }
    });
}

/// One `git push -q origin HEAD` of `repo`, killed when `timeout` passes.
fn push_once(repo: &Path, timeout: std::time::Duration, poll: std::time::Duration) {
    let mut cmd = parent_git(repo);
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "push",
            "-q",
            "origin",
            "HEAD",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // Its own group, so the timeout kill reaches the ssh or remote helper git spawns.
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let child = cmd.spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            eprintln!(
                "frank-daemon: vault push from {}: {error:#}",
                repo.display()
            );
            return;
        }
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return,
            Ok(Some(_)) => {
                if let Some(group) = frank_proc::process_groups::Pgid::new(child.id()) {
                    frank_proc::process_groups::kill_group(group);
                }
                // A descendant that calls setsid keeps the stderr pipe open past the group kill, so
                // the drain to EOF runs on its own thread and never holds the push worker.
                if let Some(mut pipe) = child.stderr.take() {
                    let repo = repo.to_path_buf();
                    std::thread::spawn(move || {
                        let mut stderr = String::new();
                        let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
                        eprintln!(
                            "frank-daemon: vault push from {}: {}",
                            repo.display(),
                            stderr.trim()
                        );
                    });
                }
                return;
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(
                    poll.min(deadline.saturating_duration_since(std::time::Instant::now())),
                );
            }
            Ok(None) => {
                if let Some(group) = frank_proc::process_groups::Pgid::new(child.id()) {
                    frank_proc::process_groups::kill_group(group);
                }
                let _ = child.wait();
                eprintln!(
                    "frank-daemon: vault push from {} timed out after {}s",
                    repo.display(),
                    timeout.as_secs()
                );
                return;
            }
            Err(error) => {
                eprintln!(
                    "frank-daemon: vault push from {}: {error:#}",
                    repo.display()
                );
                return;
            }
        }
    }
}

impl Drop for LaneWorkspace {
    fn drop(&mut self) {
        // A lane without a worktree of its own has only its scratch dir, and unsaved work in any
        // repository there is saved to a bundle before the dir goes.
        if let Some(lane_dir) = self.scratch_dir.take() {
            retire::retire(PathBuf::new(), lane_dir, true, None, Settle::default());
        }
        if let Some(write) = self.write.take() {
            // No row reaches this workspace (`WriteLane` holds no branch), so the leftover save names
            // the id-derived branch.
            retire::retire(
                self.parent_repo.clone(),
                write.lane_dir,
                write.committed,
                None,
                write.settle,
            );
        }
    }
}

fn allocate_write(
    parent_repo: PathBuf,
    root: &Path,
    source_root: &Path,
    lane_id: &str,
    revived_from: Option<&str>,
    base: Option<&str>,
    settle: Settle,
    detached: bool,
    fetch_timeout: std::time::Duration,
    checkout_workers: usize,
) -> Result<LaneWorkspace, AllocError> {
    if !is_valid_lane_id(lane_id) {
        return Err(AllocError::InvalidLaneId(lane_id.to_owned()));
    }
    let (base, behind_note) = resolve_base(&parent_repo, source_root, base, fetch_timeout)?;
    let lane_dir = root.join(lane_id);
    let wt = lane_dir.join("wt");
    let made_lane_dir = !lane_dir.exists();
    std::fs::create_dir_all(&lane_dir)?;
    // A detached lane is marked, with the commit `rebuild` checks out, BEFORE `worktree add`: a
    // daemon stopped during the add must not leave a folder `retire_orphan` takes for a writer's.
    if detached
        && let Err(error) = std::fs::write(lane_dir.join(DETACHED), "")
            .and_then(|()| std::fs::write(lane_dir.join(DETACHED_HEAD), format!("{base}\n")))
    {
        let _ = made_lane_dir.then(|| std::fs::remove_dir_all(&lane_dir));
        return Err(AllocError::Io(error));
    }
    // A handover or crash during an earlier admission of this lane can leave the branch `add -b`
    // made and the checkout it registered, with no lane work in either (the lane never went
    // live). Clear that half-made checkout and reuse the branch at the same base, so the retry
    // checks the folder out again instead of failing on a branch or path it already made.
    let mut reuse_branch = false;
    if !detached {
        let branch = crate::lanes::git_peer::lane_branch(lane_id);
        if let (Ok(tip), Ok(at)) = (
            commit_of(&parent_repo, &format!("refs/heads/{branch}")),
            commit_of(&parent_repo, &base),
        ) && tip == at
        {
            reuse_branch = true;
        }
    }
    if reuse_branch || (detached && wt.exists()) {
        let _ = parent_git(&parent_repo)
            .args(["worktree", "remove", "--force"])
            .arg(&wt)
            .output();
        if wt.exists() {
            let _ = std::fs::remove_dir_all(&wt);
        }
        let _ = parent_git(&parent_repo).args(["worktree", "prune"]).output();
    }
    // A detached worktree creates no branch: `--detach` names the base commit itself, so no
    // `frank/lane/<lane>` ref exists to push. The `reset --hard` below materialises it.
    let mut worktree_add = parent_git(&parent_repo);
    worktree_add.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "worktree",
        "add",
        "--no-checkout",
    ]);
    if detached {
        worktree_add.arg("--detach").arg(&wt).arg(&base);
    } else if reuse_branch {
        // An existing branch is its own commit: `worktree add <path> <branch>` takes no base.
        worktree_add
            .arg(&wt)
            .arg(crate::lanes::git_peer::lane_branch(lane_id));
    } else {
        worktree_add
            .arg("-b")
            .arg(crate::lanes::git_peer::lane_branch(lane_id))
            .arg(&wt)
            .arg(&base);
    }
    let out = run_worktree_add(&parent_repo, &mut worktree_add)?;
    if !out.status.success() {
        let _ = made_lane_dir.then(|| std::fs::remove_dir_all(&lane_dir));
        return Err(AllocError::Git(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    let mut ws = LaneWorkspace {
        capability: LaneCapability::Write,
        cwd: wt.clone(),
        git_index_file: None,
        parent_repo,
        wip_note: None,
        scratch_dir: None,
        behind_note,
        applied_wip: None,
        write: Some(WriteLane {
            lane_dir,
            committed: false,
            // No branch to count commits on for a detached lane, and no push reads it: the
            // settle push is gated on the row's write grant and the read-only seats, so a
            // detached lane's start stays `None` rather than naming its base.
            start_sha: if detached { None } else { Some(base.clone()) },
            settle,
            detached,
        }),
    };
    if let Err(error) = fill_worktree(&mut ws, &base, revived_from, lane_id, checkout_workers) {
        // No lane ran here, so there is nothing to save: the drop must not retire this as a
        // settled lane, which keeps the branch.
        if let Some(write) = ws.write.take() {
            retire::discard(&ws.parent_repo, &write.lane_dir, made_lane_dir, &base);
        }
        return Err(error);
    }
    Ok(ws)
}

/// Checks out a new worktree's files at `base` and replays `revived_from`'s saved work onto them.
/// `checkout_workers` 0 leaves git's own `checkout.workers` in effect.
fn fill_worktree(
    ws: &mut LaneWorkspace,
    base: &str,
    revived_from: Option<&str>,
    lane_id: &str,
    checkout_workers: usize,
) -> Result<(), AllocError> {
    let wt = ws.cwd.clone();
    let configured = parent_git(&wt)
        .args([
            "config",
            "--null",
            "--name-only",
            "--get-regexp",
            "^filter\\.",
        ])
        .output()?;
    if !configured.status.success() && configured.status.code() != Some(1) {
        return Err(AllocError::Git(
            String::from_utf8_lossy(&configured.stderr).into_owned(),
        ));
    }
    let keys = String::from_utf8_lossy(&configured.stdout);
    let mut drivers = std::collections::BTreeSet::new();
    for key in keys.split('\0') {
        if let Some((driver, attribute)) =
            key.strip_prefix("filter.").and_then(|s| s.rsplit_once('.'))
            && !driver.is_empty()
            && matches!(attribute, "clean" | "smudge" | "process" | "required")
        {
            drivers.insert(driver);
        }
    }
    let mut checkout = parent_git(&wt);
    checkout.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
    ]);
    if checkout_workers > 0 {
        checkout
            .arg("-c")
            .arg(format!("checkout.workers={checkout_workers}"));
    }
    for driver in drivers {
        for attribute in ["clean", "smudge", "process", "required"] {
            let value = if attribute == "required" { "false" } else { "" };
            checkout
                .arg("-c")
                .arg(format!("filter.{driver}.{attribute}={value}"));
        }
    }
    let out = checkout
        .args(["reset", "--hard", "--no-recurse-submodules", base])
        .output()?;
    if !out.status.success() {
        return Err(AllocError::Git(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    // A revive: leftovers the revived lane's settle saved to frank/wip/<revived_from> come back
    // as uncommitted changes via cherry-pick. A conflict keeps the ref and rides in the lane's
    // first message (wip_note); any other failure aborts the allocation with the ref intact, so
    // the successor never starts without the saved work and a retry still finds it. A detached
    // read-only lane replays nothing: its caller passes no revived-from lane.
    if !ws.is_detached()
        && let Some(from) = revived_from
    {
        match reapply_wip(&wt, from) {
            Ok(WipApply::Clean(from, wip)) => {
                if let Some(write_lane) = ws.write.as_ref() {
                    record_applied_wip(&write_lane.lane_dir, &from, &wip);
                }
                ws.applied_wip = Some((from, wip));
            }
            Ok(WipApply::Conflicted(from, wip)) => {
                ws.wip_note = Some(wip_note_text(&from, &wip));
            }
            Err(error) => {
                return Err(AllocError::Git(format!(
                    "lane {lane_id} saved work not restored into its new worktree: {error}; frank/wip/{from} still holds it"
                )));
            }
        }
    }
    ws.git_index_file = Some(resolve_worktree_index(&wt)?);
    Ok(())
}

/// Lane-dir file holding `(lane, exact wip sha)` of a cleanly applied saved change whose source
/// ref is consumed only once the successor is admitted. Written at allocation/rebuild, read by
/// `reopen`, removed by `consume_applied_wip`.
const WIP_APPLIED: &str = ".wip-applied";
/// Lane-dir file holding a conflicted replay's recovery note, delivered to the resumed lane's
/// first message and removed once delivered.
const WIP_NOTE: &str = ".wip-note";
/// Lane-dir marker of a detached read-only lane: its worktree holds a detached HEAD and no
/// lane branch exists. Written at allocation, read by `reopen` and `retire_orphan`; its
/// presence, never a missing branch, is what makes a lane's settle save nothing.
pub(crate) const DETACHED: &str = ".detached";
/// Lane-dir file holding the commit a detached worktree was allocated at, written beside
/// `DETACHED` at allocation. `rebuild` checks a gone detached worktree out at this commit;
/// a lane allocated before the file existed falls back to the source repo's HEAD there.
pub(crate) const DETACHED_HEAD: &str = ".detached-head";

pub fn lane_is_detached(lane_dir: &Path) -> bool {
    lane_dir.join(DETACHED).exists()
}

/// The allocation commit recorded in `lane_dir`, when the file is present and holds a full
/// commit sha. A missing or malformed record is `None` and the caller falls back; it never
/// fails a rebuild.
fn detached_head(lane_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(lane_dir.join(DETACHED_HEAD)).ok()?;
    let sha = text.trim();
    is_commit_sha(sha).then(|| sha.to_owned())
}

/// The sentence a lane whose saved work conflicted reads first: where the saved commit lives and
/// the exact-sha compare-and-delete that drops its ref without touching a newer save.
fn wip_note_text(from: &str, wip: &str) -> String {
    format!(
        "Lane {from}'s settle left uncommitted work saved on frank/wip/{from}; applying it to this worktree conflicted, so the files hold conflict markers and frank/wip/{from} still holds the saved commit. Resolve the markers (the commit is the source of truth) and the ref can be dropped with `git update-ref -d refs/heads/frank/wip/{from} {wip}` (compare-and-delete on that exact sha, so a newer save made since keeps its ref)."
    )
}

/// Records a cleanly applied saved change in `lane_dir` so a later admission (this spawn's, or a
/// restart resume's `reopen`) consumes exactly the sha that was applied. A failed write is logged:
/// the in-memory record still covers the ordinary spawn path.
fn record_applied_wip(lane_dir: &Path, from: &str, wip: &str) {
    if wip.is_empty() {
        return;
    }
    if let Err(error) = std::fs::write(lane_dir.join(WIP_APPLIED), format!("{from} {wip}\n")) {
        eprintln!(
            "frank-daemon: lane {from} applied-wip record not written for its successor: {error}"
        );
    }
}

/// Outcome of applying a lane's saved work in its successor's worktree.
pub enum WipApply {
    /// The apply was clean and the source ref is ready to consume; the caller records it and
    /// drops it only once the successor is admitted, so a refused spawn leaves the ref for a retry.
    Clean(String, String),
    /// The apply conflicted: the worktree holds conflict markers, the wip ref still names the
    /// saved commit (its exact sha rides along, so the lane's recovery note compare-and-deletes
    /// that version only), and this note goes in the lane's first message.
    Conflicted(String, String),
}

/// Applies `frank/wip/<lane>` in the fresh worktree `wt` as uncommitted changes. The saved commit
/// carries the old lane's whole leftover on several parents' trees, so the pick is made of a
/// synthetic commit-tree whose tree is the wip tip's and whose parent is the wip commit's first
/// parent (the HEAD it was saved on): cherry-picking it with `--no-commit` three-way merges the whole saved change
/// (tracked deletions and renames included) against the successor's base, a base that moved past
/// the saved tip keeps its later commits, and a detached-HEAD commit past the branch (the wip
/// commit's first parent) lands too. The ref is deleted only after a clean apply,
/// compare-and-delete on the exact sha read; a newer save that won the race keeps its ref and
/// nothing is lost, so the revive reports clean either way. A conflict leaves the unmerged index
/// and markers in place with the ref kept (git writes no `CHERRY_PICK_HEAD` for `--no-commit`, so
/// `git ls-files -u` is the detection); the caller names it in the lane's first message. No wip
/// ref means a lane that left nothing behind. Any other failure leaves the ref.
pub fn reapply_wip(wt: &Path, lane: &str) -> Result<WipApply, String> {
    let reference = crate::lanes::git_peer::wip_branch(lane);
    let full = format!("refs/heads/{reference}");
    let Some(wip) = named_commit(wt, &full)? else {
        return Ok(WipApply::Clean(lane.to_owned(), String::new()));
    };
    // The first parent is HEAD when the snapshot was saved, or an earlier wip for a chain saved before the
    // first-parent rule. A chain's first parent holds only the changes since its own save, so it is never
    // taken as the HEAD for the anchor shortcut below, and the merge-base is kept for it.
    let first = git_answer(wt, &["rev-parse", "--verify", "-q", &format!("{wip}^1")])?
        .ok_or_else(|| format!("{reference} has no parent to replay against"))?;
    let legacy_chain = git_out(wt, &["log", "-1", "--format=%s", &first])?.starts_with("WIP: uncommitted work");
    // A snapshot whose tree equals its HEAD parent's tree holds no uncommitted work, so there is nothing to
    // replay: replaying it against the parent would stage that parent's files in their older versions. The
    // parent is anchored, so the commit it names stays reachable.
    let wip_tree = git_out(wt, &["rev-parse", &format!("{wip}^{{tree}}")])?.trim().to_owned();
    if !legacy_chain && git_out(wt, &["rev-parse", &format!("{first}^{{tree}}")])?.trim() == wip_tree {
        git_out(wt, &["update-ref", &format!("refs/frank/detached/{lane}"), &first])?;
        release_anchor(wt, lane)?;
        return Ok(WipApply::Clean(lane.to_owned(), wip));
    }
    // The pick's parent is the snapshot's first parent, so the pick holds only the uncommitted work, merged
    // against the successor's HEAD. A legacy chain replays against the merge-base instead, as before.
    let base = if legacy_chain {
        let head = named_commit(wt, "HEAD")?
            .ok_or_else(|| "successor worktree has no HEAD".to_owned())?;
        git_answer(wt, &["merge-base", &head, &wip])?
            .ok_or_else(|| format!("no common ancestor between the successor base and {reference}"))?
    } else {
        first
    };
    let tree = git_out(wt, &["rev-parse", &format!("{wip}^{{tree}}")])?.trim().to_owned();
    let pick = git_out(wt, &["commit-tree", &tree, "-p", &base])?.trim().to_owned();
    let cherry_pick = ["cherry-pick", "--no-commit", pick.as_str()];
    let end = git_end(wt, &cherry_pick, &[])?;
    if !end.status.success() {
        // Exit 1 with a non-empty `git ls-files -u` is a conflict (unmerged entries); anything else is
        // a hard failure. Both leave the ref, so the saved work stays reachable for a retry.
        if end.status.code() == Some(1) && !git_out(wt, &["ls-files", "-u"])?.trim().is_empty() {
            return Ok(WipApply::Conflicted(lane.to_owned(), wip));
        }
        return Err(git_failed(wt, &cherry_pick, &end));
    }
    release_anchor(wt, lane)?;
    // Clean apply. The ref is NOT dropped here: allocation runs before admission, and a spawn
    // refused after allocation (shutdown, settle-while-admitted) would leave a ref-less lane
    // whose retry starts without the saved work. The caller records the exact sha and
    // `consume_applied_wip` compare-and-deletes it once the successor is admitted; if a newer
    // save advanced the ref meanwhile, the CAS fails and the newer save keeps its ref.
    Ok(WipApply::Clean(lane.to_owned(), wip))
}

/// Deletes the detached anchor of `lane` once the lane's branch holds its commit: the branch then keeps
/// that commit reachable, so the anchor has done its job. A folder's own HEAD does not count, since the
/// folder is retired and takes that HEAD with it.
fn release_anchor(wt: &Path, lane: &str) -> Result<(), String> {
    let reference = format!("refs/frank/detached/{lane}");
    let branch = crate::lanes::git_peer::lane_branch(lane);
    let (Some(anchor), Some(tip)) = (
        named_commit(wt, &reference)?,
        named_commit(wt, &format!("refs/heads/{branch}"))?,
    ) else {
        return Ok(());
    };
    if is_ancestor(wt, &anchor, &tip)? {
        git_out(wt, &["update-ref", "-d", &reference])?;
    }
    Ok(())
}

/// Compare-and-deletes the source lane's wip ref at the exact sha a clean apply read. A newer
/// save that advanced the ref keeps it (the CAS names the old sha), and a failure is logged, not
/// surfaced: the successor already has the saved work either way.
fn drop_applied_wip(repo: &Path, lane: &str, wip: &str) {
    if wip.is_empty() {
        return;
    }
    let reference = crate::lanes::git_peer::wip_branch(lane);
    let full = format!("refs/heads/{reference}");
    if let Err(error) = git_out(repo, &["update-ref", "-d", &full, wip]) {
        eprintln!(
            "frank-daemon: lane {lane} wip ref not dropped after its saved work applied (a newer save may hold it): {error}"
        );
    }
}

/// The commit at the tip of lane `lane_id`'s branch in the repository `source` is in. `branch` is the
/// lane row's branch, or `None` for the id-derived `frank/lane/<id>`. A revive of a settled worktree
/// lane starts its new worktree there: the settled lane's directory is gone, so its branch is the
/// only copy of the commits it made.
pub fn lane_tip(source: &Path, lane_id: &str, branch: Option<&str>) -> Result<String, AllocError> {
    let Some((repo, _)) = repo_place(source) else {
        return Err(AllocError::ParentNotRepo(source.to_path_buf()));
    };
    let branch = crate::lanes::git_peer::workspace_branch(branch, lane_id);
    commit_of(&repo, &branch).map_err(|detail| AllocError::BaseMissing {
        base: branch,
        detail,
    })
}

/// The commit a placed lane starts from: the `HEAD` of a lane's own worktree, else the tip of the
/// checkout's default branch on its remote. Unlike [`resolve_base`], a non-lane-worktree checkout
/// with no fetched default branch is refused, never silently started from its `HEAD`: a placed
/// lane starting from a stale controller `HEAD` would build on code that has not landed.
pub(crate) fn resolve_placed_base(
    repo: &Path,
    source_root: &Path,
    fetch_timeout: std::time::Duration,
) -> Result<String, AllocError> {
    if is_lane_worktree(repo, source_root) {
        return commit_of(repo, "HEAD").map_err(AllocError::Git);
    }
    if let LandedBase::Fetched(landed) = landed_base(repo, fetch_timeout) {
        return Ok(landed);
    }
    let head = commit_of(repo, "HEAD")
        .ok()
        .unwrap_or_else(|| "HEAD".to_owned());
    Err(AllocError::BaseMissing {
        detail: format!(
            "a placed lane must start from the fetched default branch on its remote, not from this checkout's HEAD ({head}); the spawn is refused instead of starting from this checkout's HEAD ({head}) -- fetch the remote / update the checkout and retry"
        ),
        base: head,
    })
}

/// Whether `repo` is a lane's own worktree, `<root>/<lane-id>/wt`, with `root` the lanes root the
/// source sits under: the daemon's current `workspace_root`, or the older root its row's worktree
/// still sits under. The Frank unit that spawned such a lane committed the work the lane must build on, and
/// the remote's default branch does not have that work yet. `repo` comes canonical from `repo_place`,
/// so `root` is canonicalized to match.
fn is_lane_worktree(repo: &Path, root: &Path) -> bool {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let Ok(rest) = repo.strip_prefix(&root) else {
        return false;
    };
    let mut parts = rest.components();
    let (Some(id), Some(wt), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    wt.as_os_str() == "wt" && id.as_os_str().to_str().is_some_and(is_valid_lane_id)
}

fn is_commit_sha(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Where `dir` sits in its git repository: the repository's root and `dir` relative to that root.
/// `None` when `dir` is in no repository. A lane spawned in a subdirectory gets its worktree from
/// the root and runs in the same subdirectory of it, never in the checkout it was spawned in.
///
/// Reads the `.git` entry on disk and never runs git. `reopen` calls this on the daemon loop when
/// a lane is woken or revived; a forked `git rev-parse` there would stall every session, the same
/// reason [`lane_ids_with_branch`] reads the ref store itself.
pub fn repo_place(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    if !dir.is_dir() {
        return None;
    }
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    for ancestor in dir.ancestors() {
        let dot = dot_git(ancestor);
        if dot.is_dir() {
            // An incomplete `.git` directory is not a repository, so git walks past it: skip it and
            // keep walking. git 2.55.0 exits 128 on a directory without `objects` or `refs`, so both
            // are required next to `HEAD`. `git rev-parse --show-toplevel` fails inside the git dir
            // itself, so that case returns None.
            if !dot.join("HEAD").is_file()
                || !dot.join("objects").is_dir()
                || !dot.join("refs").is_dir()
            {
                continue;
            }
            if dir.starts_with(&dot) {
                return None;
            }
            let sub = dir.strip_prefix(ancestor).ok()?.to_path_buf();
            return Some((ancestor.to_path_buf(), sub));
        }
        if dot.is_file() {
            let text = std::fs::read_to_string(&dot).ok()?;
            let rel = text.trim().strip_prefix("gitdir:")?.trim();
            let gitdir = ancestor.join(rel);
            if rel.is_empty() || !gitdir.join("HEAD").is_file() {
                return None;
            }
            let sub = dir.strip_prefix(ancestor).ok()?.to_path_buf();
            return Some((ancestor.to_path_buf(), sub));
        }
    }
    None
}

pub(super) use frank_fs::git_worktree::dot_git;

/// The common git dir of the repository whose `.git` sits in `dir`: a `.git` directory is the git
/// dir, a `.git` file holds `gitdir: <path>` (relative to `dir`), and a linked worktree's git dir
/// names its common dir in a `commondir` file, relative to the git dir. `None` when `dir` has no
/// `.git` entry.
fn common_git_dir(dir: &Path) -> Option<PathBuf> {
    let dot = dot_git(dir);
    let gitdir = if dot.is_dir() {
        dot
    } else {
        let text = std::fs::read_to_string(&dot).ok()?;
        dir.join(text.trim().strip_prefix("gitdir:")?.trim())
    };
    match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(common) => Some(gitdir.join(common.trim())),
        Err(_) => Some(gitdir),
    }
}

/// The directory `sub` names inside worktree `wt`, or `wt` itself when the base commit does not
/// track that directory.
fn in_worktree(wt: &Path, sub: &Path) -> PathBuf {
    let inner = wt.join(sub);
    if sub.as_os_str().is_empty() || !inner.is_dir() {
        wt.to_path_buf()
    } else {
        inner
    }
}

fn parent_git(repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo);
    cmd
}

type RepoLocks = std::sync::Mutex<BTreeMap<PathBuf, std::sync::Arc<std::sync::Mutex<()>>>>;

/// The lock in `locks` for the repository `dir` is in, or for `dir` itself outside one. It is keyed
/// by common git dir: a checkout, its subdirectories, symlinks and worktrees share one.
fn repo_lock(locks: &RepoLocks, dir: &Path) -> std::sync::Arc<std::sync::Mutex<()>> {
    let root = repo_place(dir).map_or_else(|| dir.to_path_buf(), |(root, _)| root);
    let common = common_git_dir(&root).unwrap_or(root);
    let key = std::fs::canonicalize(&common).unwrap_or(common);
    // The map guard drops on return, so another repository never waits here.
    let mut map = locks.lock().unwrap_or_else(|poison| poison.into_inner());
    std::sync::Arc::clone(map.entry(key).or_default())
}

/// Runs one `git worktree add` at a time per repository: `add` reads every other worktree's
/// `commondir` and dies on one that another `add` has only half written.
fn run_worktree_add(repo: &Path, add: &mut Command) -> std::io::Result<Output> {
    static WORKTREE_ADDS: RepoLocks = RepoLocks::new(BTreeMap::new());
    let lock = repo_lock(&WORKTREE_ADDS, repo);
    let _guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
    add.output()
}

/// Retire the whole `lane-<n>` dir under `root` of an ended lane that is due. A dir with a worktree
/// commits what the worktree left uncommitted first, as a settled lane's drop does, and stays when
/// that fails; unsaved work anywhere in the dir is saved to a verified bundle before it goes. Every
/// delete runs on the retire thread, never on the caller's. A `wt` with no `.git` is not a worktree,
/// so its work cannot be committed: the whole dir goes after its other repositories are saved.
pub(crate) fn retire_orphan(
    root: &Path,
    lane_id: &str,
    branch: Option<&str>,
    settle: &Settle,
    snapshot: Option<Arc<retire::InUseSnapshot>>,
) {
    if !is_valid_lane_id(lane_id) {
        return;
    }
    let lane_dir = root.join(lane_id);
    let wt = lane_dir.join("wt");
    let parent_repo = common_git_dir(&wt).unwrap_or_default();
    // A detached lane's tree is never saved (no branch for `save_dirt` to resolve), and a dir with
    // no git worktree has no tree to commit; either goes straight to the bundle save and delete.
    let committed = !dot_git(&wt).exists() || lane_is_detached(&lane_dir);
    match snapshot {
        Some(snapshot) => retire::retire_with_snapshot(
            parent_repo,
            lane_dir,
            committed,
            branch.map(str::to_owned),
            settle.clone(),
            snapshot,
        ),
        None => retire::retire(
            parent_repo,
            lane_dir,
            committed,
            branch.map(str::to_owned),
            settle.clone(),
        ),
    }
}

fn resolve_worktree_index(wt: &Path) -> Result<PathBuf, AllocError> {
    let git_file = dot_git(wt);
    if git_file.is_dir() {
        return Ok(git_file.join("index"));
    }
    let text = std::fs::read_to_string(&git_file)?;
    let gitdir = text
        .lines()
        .find_map(|l| l.strip_prefix("gitdir:").map(|s| s.trim().to_string()))
        .ok_or_else(|| AllocError::Git("worktree .git missing gitdir".into()))?;
    Ok(PathBuf::from(gitdir).join("index"))
}

fn is_valid_lane_id(lane_id: &str) -> bool {
    !lane_id.is_empty()
        && !lane_id.starts_with(['.', '-'])
        && lane_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}
