use super::*;

use super::resume::workspace_owner;
use crate::lanes::settle;

impl LaneRuntime {
    /// Spawn a lane, after saying what a revive of a worktree lane whose worktree is gone says first:
    /// the warning lines, or, under `--require-worktree`, a refusal that starts nothing.
    pub(crate) async fn spawn_with_warnings(
        self: &Rc<Self>,
        request: SpawnLaneRequest,
    ) -> Result<(LaneRow, Vec<String>), SpawnFailure> {
        let warnings = match request.revive.as_ref() {
            Some(revive) => self.revive_worktree_warnings(revive).await?,
            None => Vec::new(),
        };
        let lane = self.spawn_request(request, false).await?;
        Ok((lane, warnings))
    }

    /// The failure a refused reservation returns. A child whose parent settled, and was continued by
    /// a revive, is told which lane to spawn under.
    pub(crate) fn reserve_failure(&self, error: crate::orch::registry::SpawnError) -> SpawnFailure {
        if let crate::orch::registry::SpawnError::ParentGone(parent) = &error
            && let Some(successor) = self.orch.borrow().successor_of(parent)
        {
            return SpawnFailure {
                code: None,
                message: format!(
                    "parent lane is unavailable: {parent}; {successor} continues it, and a child can spawn under {successor} only while {successor} runs"
                ),
                refused: false,
            };
        }
        SpawnFailure::reserved(error)
    }

    /// What a revive of a worktree lane whose worktree is gone says before it starts: one warning line
    /// naming the commit the new worktree starts from and what each lane branch did: pushed to origin,
    /// already on it, or failed to push. Empty when the
    /// source worktree still exists or the revive is not of a worktree lane. Under `require_worktree`
    /// the revive is refused instead, so nothing starts.
    pub(crate) async fn revive_worktree_warnings(
        &self,
        revive: &frank_lanes::children::Revive,
    ) -> Result<Vec<String>, SpawnFailure> {
        let from = revive.from.clone();
        let (repo, origin_branch, children) = {
            let orch = self.orch.borrow();
            let Some(row) = orch.lane_or_archived(&from) else {
                return Ok(Vec::new());
            };
            let owner = workspace_owner(&orch, &row);
            let root = self.lane_root(&owner, &row);
            // The owner's worktree is `<root>/<owner>/wt`; its recorded cwd can be the
            // repository, since a revive whose worktree was gone runs there.
            if row.branch.is_none()
                || crate::orch::registry::worktree_kept(&root.join(&owner), true)
            {
                return Ok(Vec::new());
            }
            let Some(repo) = row
                .project
                .clone()
                .or_else(|| row.cwd.as_deref().map(frank_rpc::project::project_root))
            else {
                return Ok(Vec::new());
            };
            let children: Vec<(String, Option<String>)> = orch
                .known_rows()
                .filter(|lane| lane.parent.as_deref() == Some(from.as_str()))
                .map(|lane| (lane.id.clone(), lane.branch.clone()))
                .collect();
            (repo, row.branch.clone(), children)
        };
        let (tip_repo, tip_from) = (repo.clone(), from.clone());
        let (timeout, poll) = {
            let task = self.settings.get::<TaskSettings>();
            (
                Duration::from_secs(u64::from(task.claim_push_timeout_secs)),
                Duration::from_millis(u64::from(task.claim_push_poll_ms.max(1))),
            )
        };
        let (sha, pushes) = tokio::task::spawn_blocking(move || {
            let sha = crate::lane_workspace::lane_tip(&tip_repo, &tip_from, origin_branch.as_deref())?;
            let have = crate::lane_workspace::lane_ids_with_branch(&tip_repo);
            let mut lanes = vec![(tip_from, origin_branch)];
            lanes.extend(children.into_iter().filter(|(child, _)| have.contains(child)));
            let mut pushes = Vec::new();
            for (lane, branch) in lanes {
                let tip = crate::lane_workspace::lane_tip(&tip_repo, &lane, branch.as_deref())?;
                let branch = crate::lanes::git_peer::workspace_branch(branch.as_deref(), &lane);
                let outcome = match settle::push_branch_to_origin(&tip_repo, &branch, timeout, poll) {
                    Ok(true) => "pushed to origin".to_owned(),
                    Ok(false) => "already on origin".to_owned(),
                    Err(error) => format!("push failed: {error}"),
                };
                pushes.push(format!("{branch} at {tip}: {outcome}"));
            }
            Ok::<_, crate::lane_workspace::AllocError>((sha, pushes))
        })
        .await
        .map_err(|error| SpawnFailure {
            code: None,
            message: error.to_string(),
            refused: false,
        })?
        .map_err(|error| SpawnFailure::allocation(&error))?;
        let pushes = pushes.join(", ");
        if revive.require_worktree {
            return Err(SpawnFailure {
                code: None,
                message: format!(
                    "refused: lane {from} worktree is gone, so no lane started; a plain revive would start from {sha}; branches: {pushes}"
                ),
                refused: true,
            });
        }
        Ok(vec![format!(
            "warning: lane {from} worktree was gone; started from {sha}; branches: {pushes}"
        )])
    }

/// The deadline of one remote git command of a lane's allocation (`task.claimPushTimeoutSecs`).
pub(super) fn fetch_timeout(&self) -> Duration {
    Duration::from_secs(u64::from(self.settings.get::<TaskSettings>().claim_push_timeout_secs))
}

/// [`settle::has_origin`] on the blocking pool, bounded as the settle's other git calls are. Without
/// an `origin` remote no push was asked for.
pub(super) async fn has_origin(&self, cwd: PathBuf) -> bool {
    let task = self.settings.get::<TaskSettings>();
    let (timeout, poll) = (
        Duration::from_secs(u64::from(task.claim_push_timeout_secs)),
        Duration::from_millis(u64::from(task.claim_push_poll_ms.max(1))),
    );
    tokio::task::spawn_blocking(move || settle::has_origin(&cwd, timeout, poll))
        .await
        .unwrap_or(true)
}

/// Pushes a write lane's branch `frank/lane/<id>` to `origin` at its settle. A waited push gets its
/// failure back, so the result can say it: a lane a cap ended, and a completed lane whose repository
/// has an `origin` remote. Every other push runs on its own thread and this returns `None`.
pub(super) async fn push_lane_branch(
    &self,
    lane: &str,
    cwd: PathBuf,
    start: Option<String>,
    waited: bool,
    on_wip: bool,
) -> Option<String> {
    // The commit the lane started on: a lane that added no commits past it pushes nothing. A lane
    // with no recorded start falls back to `lanes.reviewBase` as its start, but only when that ref
    // resolves under `refs/remotes/origin/` in this repo; a local trunk taken as start would sit at
    // or near the lane tip and suppress the push. The fallback start is decided below, once the
    // git dir the resolve runs in is known. `lanes.reviewBase` is a daemon-global setting
    // (`self.settings`, no per-repo layer), so it names the same ref in every repo by design.
    // `trunk` stays the ref the push excludes (only when it resolves under `origin/`) alongside the
    // lane's own `origin` ref, and a start the settle predicate cannot verify is there excluded by
    // the predicate itself, never an error there.
    let trunk = self.settings.get::<LanesSettings>().review_base.clone();
    let task = self.settings.get::<TaskSettings>();
    let (timeout, poll) = (
        Duration::from_secs(u64::from(task.claim_push_timeout_secs)),
        Duration::from_millis(u64::from(task.claim_push_poll_ms.max(1))),
    );
    // Read before the settle drops the worktree below, so the push outlives the worktree.
    let worktree = cwd;
    let review_base = trunk.clone();
    let resolved = tokio::task::spawn_blocking(move || {
        let git_dir = settle::lane_git_dir(&worktree, timeout, poll)?;
        // A recorded start stands as-is. With none recorded, `trunk` is the start only when it
        // resolves under `refs/remotes/origin/` here; otherwise the empty sentinel passes, which
        // verifies as no ref and no commit, so the settle predicate excludes it and the lane's own
        // commits still push.
        let start = start.unwrap_or_else(|| {
            let full_name = std::process::Command::new("git")
                .arg("-C")
                .arg(&git_dir)
                .args(["rev-parse", "--verify", "--quiet", "--symbolic-full-name", &review_base])
                .output();
            match full_name {
                Ok(out)
                    if out.status.success()
                        && String::from_utf8_lossy(&out.stdout)
                            .trim()
                            .starts_with("refs/remotes/origin/") =>
                {
                    review_base
                }
                _ => String::new(),
            }
        });
        Ok::<_, String>((git_dir, start))
    })
    .await
    .map_err(|error| error.to_string())
    .and_then(|resolved| resolved);
    let (git_dir, start) = match resolved {
        Ok(resolved) => resolved,
        Err(error) => {
            eprintln!("frank-daemon: lane {lane} branch push: {error}");
            return waited.then_some(error);
        }
    };
    // The wip ref is named by the workspace owner, not the row id, because a revived lane's leftover
    // save writes `frank/wip/<owner>`.
    let owner = {
        let orch = self.orch.borrow();
        orch.lane(lane).map_or_else(|| lane.to_owned(), |row| workspace_owner(&orch, row))
    };
    if !waited {
        settle::push_lane_branch(
            git_dir,
            lane.to_owned(),
            self.orch.borrow().lane(lane).and_then(|row| row.branch.as_deref()),
            start,
            trunk,
            timeout,
            poll,
            on_wip,
            owner,
        );
        return None;
    }
    let branch = git_peer::workspace_branch(self.orch.borrow().lane(lane).and_then(|row| row.branch.as_deref()), lane);
    let wip = git_peer::wip_branch(&owner);
    let pushed = tokio::task::spawn_blocking(move || {
        // Each ref is attempted on its own: a lane-branch rejection must not stop the wip push,
        // whose commit the handover names independently. The reported error is the one for the
        // ref the handover names -- the wip when a save happened, else the lane branch -- so a
        // branch-only failure cannot make a successful wip push read as failed (or the reverse).
        let branch_error = settle::push_lane_branch_now(&git_dir, &branch, &start, &trunk, timeout, poll).err();
        let wip_error = if on_wip {
            settle::push_lane_branch_now(&git_dir, &wip, &start, &trunk, timeout, poll).err()
        } else {
            None
        };
        if on_wip {
            wip_error.or(branch_error)
        } else {
            branch_error
        }
    })
    .await;
    match pushed {
        Ok(error) => error,
        Err(join_error) => Some(join_error.to_string()),
    }
}

/// The line a lane cut at its wall cap ends with: the cap it ran out of, the ref its work is on
/// and the commit that holds it, so the next lane or a revive continues from that head. Leftovers
/// always sit on `frank/wip/<id>`, so the handover names that ref when a save landed (its commit)
/// or when one was attempted and failed (the caller passes `unsaved`: no commit landed, and the
/// row carries the failure), and the lane branch and the row head otherwise.
pub(super) fn wall_handover(
    &self,
    lane: &str,
    cap: u64,
    push_error: Option<&str>,
    on_wip: Option<&str>,
) -> String {
    let head = self.orch.borrow().lane(lane).and_then(|row| row.head.clone());
    match on_wip {
        Some(commit) => {
            let owner = {
                let orch = self.orch.borrow();
                orch.lane(lane).map_or_else(|| lane.to_owned(), |row| workspace_owner(&orch, row))
            };
            budget::wall_handover(cap, &git_peer::wip_branch(&owner), commit, push_error)
        }
        None => budget::wall_handover(
            cap,
            &git_peer::workspace_branch(self.orch.borrow().lane(lane).and_then(|row| row.branch.as_deref()), lane),
            head.as_deref().unwrap_or("-"),
            push_error,
        ),
    }
}

/// The handover line of a lane a cap ended, read from its row and its settle's save. The lane
/// branch and its head are named, and a wip commit separately, since it holds only leftovers.
#[allow(clippy::too_many_arguments)]
pub(super) fn budget_handover(
    &self,
    lane: &str,
    own_worktree: bool,
    push_error: Option<&str>,
    saved: Option<&str>,
    saved_on_wip: bool,
    save_failed: Option<&str>,
    worktree_dirty: Option<bool>,
    open_steps: &[String],
) -> String {
    if !own_worktree {
        let place = budget::Place::NoBranch("the lane had no worktree of its own");
        return budget::Handover { place, leftovers: None, open_steps }.line();
    }
    let (write, detached, branch, head, owner) = {
        let orch = self.orch.borrow();
        let row = orch.lane(lane);
        (
            row.is_some_and(|row| row.write),
            row.is_none_or(|row| row.branch.is_none()),
            git_peer::workspace_branch(row.and_then(|row| row.branch.as_deref()), lane),
            row.and_then(|row| row.head.clone()),
            row.map_or_else(|| lane.to_owned(), |row| workspace_owner(&orch, row)),
        )
    };
    let wip = git_peer::wip_branch(&owner);
    let leftovers = match (save_failed, saved, worktree_dirty) {
        (Some(error), _, _) => budget::Leftovers::NotSaved(error),
        (None, Some(commit), _) => budget::Leftovers::SavedAs { wip: &wip, commit },
        (None, None, Some(true)) if saved_on_wip => budget::Leftovers::SavedOn { wip: &wip },
        // A write lane's save found nothing: the dirt is Frank's own `.frank/` or excluded files.
        (None, None, Some(true)) if write => budget::Leftovers::Skipped,
        (None, None, Some(true)) => budget::Leftovers::NotSaved("read-only lane"),
        (None, None, Some(false)) => budget::Leftovers::Clean,
        (None, None, None) => budget::Leftovers::Unknown,
    };
    // A read-only lane's detached worktree has no branch to name.
    let place = if !write && detached {
        budget::Place::NoBranch("the lane's worktree was read-only")
    } else {
        budget::Place::Branch {
            branch: &branch,
            head: head.as_deref().unwrap_or("-"),
            push_error,
        }
    };
    budget::Handover { place, leftovers: Some(leftovers), open_steps }.line()
}
}

/// Whether `sha` (possibly abbreviated) resolves in `repo` to the commit `full` names:
/// `rev-parse --verify <sha>^{commit}` expands an abbreviation to its full hash, exactly as the
/// normal claim check resolves it, so an abbreviated detached-HEAD claim backs exactly like a
/// resolved ref claim.
pub(super) async fn resolves_to(repo: &Path, sha: &str, full: &str) -> bool {
    // An abbreviation of another commit, or the full hash itself, is answered without git; a prefix
    // still needs it, since a second object sharing the prefix makes it name no commit.
    if !full.get(..sha.len()).is_some_and(|start| start.eq_ignore_ascii_case(sha)) {
        return false;
    }
    if sha.len() == full.len() {
        return true;
    }
    let (repo, spec, full) = (repo.to_path_buf(), format!("{sha}^{{commit}}"), full.to_owned());
    tokio::task::spawn_blocking(move || {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["rev-parse", "--verify", "--quiet"])
            .arg(spec)
            .output();
        match out {
            Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim() == full,
            _ => false,
        }
    })
    .await
    .unwrap_or(false)
}

/// [`LaneWorkspace::commit_leftovers`] on a blocking thread. Hands the workspace back for the settle
/// to drop, with the commit it saved and whether `frank/wip/<lane>` holds a saved commit; the
/// workspace is `None` when the thread panicked, which dropped it. After a failed or panicked save
/// the bool is instead whether the lane has a worktree, so the handover names the wip ref as
/// `unsaved`, and the workspace a failed save returns is still
/// handed back (its `committed` flag cleared) so the retire path retries the save. The failure is
/// returned as the fourth value for the caller to charge to the lane row: `Err` from the save
/// itself, or `Some` for a panic that dropped the workspace.
pub(super) async fn commit_leftovers_off_loop(
    _lane: &str,
    mut workspace: LaneWorkspace,
    settle: crate::lane_workspace::Settle,
) -> (Option<LaneWorkspace>, Option<String>, bool, Option<String>) {
    let on_wip = workspace.has_worktree();
    let joined = tokio::task::spawn_blocking(move || {
        let committed = workspace.commit_leftovers(&settle);
        (workspace, committed)
    })
    .await;
    match joined {
        Ok((workspace, committed)) => {
            let (saved, targeted, failure) = match committed {
                Ok((saved, targeted)) => (saved, targeted, None),
                Err(error) => (None, on_wip, Some(error)),
            };
            (Some(workspace), saved, targeted, failure)
        }
        Err(error) => {
            let failure = format!("commit of its leftovers panicked: {error}");
            (None, None, on_wip, Some(failure))
        }
    }
}

/// Whether `sha` is a commit reachable from any ref of the run's repository or of one of the
/// `claim_repos` the daemon's start loaded, or a repo the run's `written_paths` sit in (an earlier issue: a
/// child's commit can land in a second repo the run wrote to). A missing object, a repo git cannot
/// read, and a commit on no ref are all false. Runs off the daemon thread: git on that thread would
/// stop every session.
pub(super) async fn sha_on_any_ref(
    cwd: &Path,
    sha: &str,
    claim_repos: &[PathBuf],
    written_paths: &[String],
) -> bool {
    let cwd = cwd.to_path_buf();
    let sha = sha.to_owned();
    let claim_repos = claim_repos.to_vec();
    let written_paths = written_paths.to_vec();
    let joined = tokio::task::spawn_blocking(move || {
        sha_on_any_ref_blocking(&cwd, &sha, &claim_repos, &written_paths)
    })
    .await;
    matches!(joined, Ok(true))
}

fn sha_on_any_ref_blocking(
    cwd: &Path,
    sha: &str,
    claim_repos: &[PathBuf],
    written_paths: &[String],
) -> bool {
    // A sha the lane's repository does not hold may name a commit in a claim repo, such
    // as the vault repo an investigation lane committed its report to.
    let in_start_or_claim_repos = std::iter::once(cwd.to_path_buf())
        .chain(claim_repos.iter().cloned())
        .any(|repo| sha_on_ref_in(&repo, sha));
    // The written repos are looked up only when the start and claim repos do not hold the sha.
    in_start_or_claim_repos
        || frank_archive::claim_check::written_repos(written_paths, cwd)
            .iter()
            .any(|repo| sha_on_ref_in(repo, sha))
}

fn sha_on_ref_in(repo: &Path, sha: &str) -> bool {
    let verify = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{sha}^{{commit}}"))
        .output();
    let Ok(verify) = verify else {
        return false;
    };
    if !verify.status.success() {
        return false;
    }
    let full = String::from_utf8_lossy(&verify.stdout).trim().to_owned();
    if full.is_empty() {
        return false;
    }
    // Only whether any ref holds the commit is read. `for-each-ref --contains` walks every ref on
    // its own (26k refs cost 22 CPU-s in the live repo); `rev-list --not --glob=refs/*` asks the
    // same question in one walk and prints the commit only when no ref under `refs/` reaches it.
    // `--ignore-missing` skips a ref whose object is gone, so one broken ref cannot make a commit
    // on a valid ref read as on no ref, as `for-each-ref --contains` would not. HEAD is outside
    // `refs/` and is not counted, as before.
    let reachable = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "rev-list",
            "--ignore-missing",
            "--max-count=1",
            &full,
            "--not",
            "--glob=refs/*",
        ])
        .output();
    let Ok(reachable) = reachable else {
        return false;
    };
    reachable.status.success() && String::from_utf8_lossy(&reachable.stdout).trim().is_empty()
}
