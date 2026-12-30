//! Finding and fetching the tip of a repo's default branch.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use frank_proc::silence_limit::{Caller, bounded_output};

/// Fetch the tip of the checkout's default branch on its remote. A landing pushes a branch to the
/// remote and never moves a local branch, so the remote tip is the code that has landed while the
/// checkout's `HEAD` is whatever branch the developer left it on, often behind. A checkout with no
/// remote, or a fetch that fails, keeps the last fetched tip. A remote command that has printed
/// nothing for `timeout` is killed; when that is the fetch, the answer says so.
pub fn fetch_default_branch(repo: &Path, timeout: Duration) -> Option<String> {
    let remote = remote_of(repo)?;
    let branch = default_branch(repo, &remote, timeout)?;
    // `--progress` prints while objects arrive, so a transfer that moves is not cut, and `--keep`
    // never leaves a commit without its files when a fetch is cut.
    let mut fetch = parent_git(repo);
    fetch
        .args(["fetch", "--no-tags", "--progress", "--keep"])
        .arg(&remote)
        .arg(format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}"))
        .env("GIT_TERMINAL_PROMPT", "0");
    if bounded_output(&mut fetch, timeout, Caller::Cli).ok()?.is_some() {
        return None;
    }
    Some(format!(
        "`git fetch {remote} {branch}` printed nothing for {}s (task.claimPushTimeoutSecs), so it was killed; going on from the last fetched {remote}/{branch}",
        timeout.as_secs()
    ))
}

/// The remote a lane's base comes from: `origin`, else the checkout's only remote.
fn remote_of(repo: &Path) -> Option<String> {
    let out = parent_git(repo).arg("remote").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let names: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if names.iter().any(|name| name == "origin") {
        return Some("origin".to_owned());
    }
    match names.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    }
}

/// The default branch of `remote`, as `<remote>/HEAD` named it at clone time, else as the remote
/// reports it now, else as the checkout's own branch tracks it.
fn default_branch(repo: &Path, remote: &str, timeout: Duration) -> Option<String> {
    let head_ref = format!("refs/remotes/{remote}/HEAD");
    if let Ok(out) = parent_git(repo)
        .args(["symbolic-ref", "--quiet", "--short"])
        .arg(&head_ref)
        .output()
        && out.status.success()
    {
        let name = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if let Some(branch) = name.strip_prefix(&format!("{remote}/")) {
            return Some(branch.to_owned());
        }
    }
    let mut list = parent_git(repo);
    list.args(["ls-remote", "--symref"])
        .arg(remote)
        .arg("HEAD")
        .env("GIT_TERMINAL_PROMPT", "0");
    // A remote that does not answer in time is one that cannot name its branch.
    if let Some(listed) = bounded_output(&mut list, timeout, Caller::Cli).ok()?
        && listed.status.success()
    {
        for line in String::from_utf8_lossy(&listed.stdout).lines() {
            if let Some(branch) = line
                .strip_prefix("ref: refs/heads/")
                .and_then(|rest| rest.split_whitespace().next())
            {
                return Some(branch.to_owned());
            }
        }
    }
    let upstream = parent_git(repo)
        .args([
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ])
        .output()
        .ok()?;
    if !upstream.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&upstream.stdout).trim().to_owned();
    let branch = name.strip_prefix(&format!("{remote}/"))?;
    Some(branch.to_owned())
}

fn parent_git(repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo);
    cmd
}

// Source: crates/frank-daemon/src/lane_workspace/mod.rs (cd5a1377ec8)
