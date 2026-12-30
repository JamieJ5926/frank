use super::{GateLedger, GateMode, RefuseReason, git_at, git_common_dir, is_abbrev_hex_sha};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone)]
pub struct ProcessGitView {
    pub cwd: PathBuf,
    /// The repo's git common dir, absolute: the one the run-start record saved while `cwd` still
    /// existed, else resolved from `cwd` now. `resolve_commit` reads objects there, so a sha still
    /// resolves after the worktree at `cwd` is removed (`git -C cwd` fails rc128 then). `None` when
    /// no common dir resolved: `resolve_commit` runs in `cwd`.
    pub common_dir: Option<PathBuf>,
    /// The full ref (`refs/heads/...`) `cwd` had checked out at the run's start, from the run-start
    /// record. It stands in for `HEAD` once `cwd` is no working checkout of `common_dir`, whose own
    /// `HEAD` is the main checkout's. `None` for a detached `HEAD` or a record without the line.
    pub branch: Option<String>,
    /// The land line's (`trunk`) tip when the run's tools mounted, resolved once by `landed_base`
    /// and persisted beside the session, so a rebuild or resume reads the run's start back. Only a
    /// sha it held then is a fake landing claim: a sha the land line gained since can be the run's
    /// own work (#420's review). `None` when it did not resolve: there is no record of what it held.
    pub landed_base: Option<String>,
    /// The trunk ref the land line is read from (`land::trunk_ref`).
    pub trunk: String,
    /// Repos a sha the run's repo does not know is resolved against, in order: an
    /// investigation lane commits its report to the vault repo and yields that sha. The whole
    /// landing check runs in the repo that resolves the sha. Empty on the donor path.
    pub claim_repos: Vec<PathBuf>,
    /// The gate ledger the sha is checked against in the repo that resolves it; None skips it.
    pub gate_steps: Option<GateLedger>,
    /// The folder the run's own worktrees sit in: the parent of the worktree `cwd` is in, so a run
    /// started in a subdirectory still resolves it. Set on the run's own view only; an alternate-repo
    /// view leaves it None, so another checkout's siblings never count as this lane's. None when
    /// `cwd` is no live worktree.
    pub lane_dir: Option<PathBuf>,
}

/// The parent of the worktree `cwd` is in (its top-level, not `cwd` itself), `None` when `cwd` is no
/// live worktree.
fn lane_folder(cwd: &Path) -> Option<PathBuf> {
    let out = git_at(cwd, &["rev-parse", "--show-toplevel"]).ok()?;
    if !out.status.success() {
        return None;
    }
    let top = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    Path::new(&top).parent().map(Path::to_path_buf)
}

impl ProcessGitView {
    /// Whether this view checks a READY claim against no landing script, so the claim passes unchecked.
    pub fn gate_unset(&self) -> bool {
        matches!(&self.gate_steps, Some(gate) if gate.mode == GateMode::Final && gate.lander.is_empty())
    }
}

/// The line a READY claim's result carries when no `task.landScript` is set: no gate row can check the
/// sha, so the claim passes without one, and the result says so.
pub const UNGATED_NOTE: &str =
    "landing gate not checked: task.landScript is not set, so no gate row checked this READY sha";

impl ProcessGitView {
    /// A view of `cwd` from `run_start`, the record [`Self::run_start`] built: the trunk sha, then
    /// optional lines with the git common dir and the checked-out branch ref, so a view built after
    /// the worktree is gone still reads the repo and the lane's branch. A bare sha is a record with
    /// neither.
    pub fn new(
        cwd: PathBuf,
        run_start: Option<String>,
        trunk: String,
        claim_repos: Vec<PathBuf>,
        gate_steps: Option<GateLedger>,
    ) -> Self {
        let record = run_start.as_deref().unwrap_or_default();
        let mut lines = record.split('\n');
        let base = lines.next().unwrap_or_default();
        let saved = lines.next().unwrap_or_default();
        let branch = lines.next().filter(|name| !name.is_empty()).map(str::to_owned);
        // The sidecar is machine-local and a lane move copies only the transcript (AGENTS.md rule
        // 12), so a saved dir that does not exist here is resolved again from `cwd`.
        let saved = Some(PathBuf::from(saved)).filter(|dir| dir.is_dir());
        let lane_dir = lane_folder(&cwd);
        Self {
            common_dir: saved.or_else(|| git_common_dir(&cwd)),
            cwd,
            branch,
            landed_base: (!base.is_empty()).then(|| base.to_owned()),
            trunk,
            claim_repos,
            gate_steps,
            lane_dir,
        }
    }

    pub fn worktree(trunk: &str) -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            landed_base: Self::landed_base(&cwd, trunk),
            common_dir: git_common_dir(&cwd),
            branch: None,
            trunk: trunk.to_owned(),
            lane_dir: lane_folder(&cwd),
            cwd,
            claim_repos: Vec::new(),
            gate_steps: None,
        }
    }

    /// The record of a run's start in `cwd`: `trunk`'s tip (empty when it did not resolve), then,
    /// when a UTF-8 git common dir resolved, a newline and that absolute dir, and then, when `HEAD`
    /// is not detached, a newline and the full ref of the branch it is on.
    pub fn run_start(cwd: &Path, trunk: &str) -> String {
        let mut record = Self::landed_base(cwd, trunk).unwrap_or_default();
        if let Some(common) = git_common_dir(cwd).as_deref().and_then(Path::to_str) {
            record.push('\n');
            record.push_str(common);
            if let Ok(out) = git_at(cwd, &["symbolic-ref", "--quiet", "HEAD"])
                && out.status.success()
                && let Ok(branch) = std::str::from_utf8(&out.stdout)
            {
                record.push('\n');
                record.push_str(branch.trim_end());
            }
        }
        record
    }

    /// `trunk`'s tip in `cwd`; `None` when git is missing, `cwd` is no repo, or it is unknown.
    pub fn landed_base(cwd: &Path, trunk: &str) -> Option<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(["rev-parse", "--verify", "--quiet", trunk])
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!id.is_empty()).then_some(id)
    }

    /// A directory to run repo-level git in: `cwd`, or the main checkout (which shares all refs)
    /// when `cwd` is no working checkout of the repo.
    pub fn repo_dir(&self) -> &Path {
        match &self.common_dir {
            Some(common) if !self.cwd_is_checkout(common) => common.parent().unwrap_or(&self.cwd),
            _ => &self.cwd,
        }
    }

    /// Runs git in the view's repo. When `cwd` is not a working checkout of that repo (its lane
    /// worktree gone, or its `.git` pointer broken), it runs through the common dir, as
    /// `resolve_commit` does, so a READY sha still resolves. A working `cwd` keeps its own HEAD,
    /// which a common-dir run would not see.
    pub(super) fn git(&self, args: &[&str]) -> Option<std::process::Output> {
        match &self.common_dir {
            Some(common) if !self.cwd_is_checkout(common) => Command::new("git")
                .arg("--git-dir")
                .arg(common)
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
                .ok(),
            _ => git_at(&self.cwd, args).ok(),
        }
    }

    /// Whether `cwd` is a working checkout of the repo whose git common dir is `common`.
    pub(super) fn cwd_is_checkout(&self, common: &Path) -> bool {
        git_common_dir(&self.cwd).as_deref() == Some(common)
    }

    pub(super) fn resolve_commit(&self, rev: &str) -> Result<String, RefuseReason> {
        if !is_abbrev_hex_sha(rev) {
            return Err(RefuseReason::InvalidSha);
        }
        let spec = format!("{rev}^{{commit}}");
        let out = match &self.common_dir {
            Some(common) => Command::new("git")
                .arg("--git-dir")
                .arg(common)
                .args(["rev-parse", "--verify", spec.as_str()])
                .stdin(std::process::Stdio::null())
                .output()
                .ok(),
            None => self.git(&["rev-parse", "--verify", spec.as_str()]),
        }
        .ok_or(RefuseReason::GitUnavailable)?;
        if !out.status.success() {
            return Err(RefuseReason::UnknownCommit);
        }
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if id.is_empty() {
            Err(RefuseReason::UnknownCommit)
        } else {
            Ok(id)
        }
    }
}
