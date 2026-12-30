//! The landed tip of a checkout's default branch on its remote, which a lane with no base starts from.
//! Source: moved from crates/frank-daemon/src/lane_workspace/mod.rs

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use frank_proc::silence_limit::{Caller, bounded_output};

use super::{AllocError, is_commit_sha, is_lane_worktree, parent_git};

const LANDED_TIP_TTL_SECS: u64 = 10;

/// How long a fetched landed tip answers later spawns in the same checkout before the remote is
/// asked again, counted from the fetch, whichever process ran it. Each write spawn without a base
/// used to fetch the remote's ref list (about 1 s here) and then check out the tip; a spawn burst
/// paid that fetch every time for the same tip.
const LANDED_TIP_TTL: Duration = Duration::from_secs(LANDED_TIP_TTL_SECS);

/// The landed tip last seen fetched per checkout, with the instant it was fetched. Read and written
/// by [`landed_base`] only.
static LANDED_TIPS: std::sync::Mutex<BTreeMap<PathBuf, (Instant, String)>> =
    std::sync::Mutex::new(BTreeMap::new());

/// One fetch in flight: empty until it ends, then the tip it fetched with the instant it ended, or
/// `None` when it failed.
type Flight = Arc<OnceLock<Option<(Instant, String)>>>;

/// The fetch in flight per checkout and tracking ref, with the instant it began. An entry leaves when
/// its fetch ends, so a result reaches only the callers that waited for it. Read and written by
/// [`shared_fetch`] only.
static FETCHES: std::sync::Mutex<BTreeMap<(PathBuf, String), (Instant, Flight)>> =
    std::sync::Mutex::new(BTreeMap::new());

/// The full commit a short hex sha names in `repo`, when it names exactly one. `None` for anything
/// else, so the caller's full-sha check still refuses it.
fn short_commit(repo: &Path, base: &str) -> Option<String> {
    let short = (4..40).contains(&base.len()) && base.bytes().all(|byte| byte.is_ascii_hexdigit());
    short.then(|| commit_of(repo, base).ok()).flatten()
}

/// The commit `rev` names in `repo`. `--quiet` prints nothing for a name with no commit, such as
/// `HEAD` in a new repository, so the reason is said here.
pub(super) fn commit_of(repo: &Path, rev: &str) -> Result<String, String> {
    let out = parent_git(repo)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{rev}^{{commit}}"))
        .output()
        .map_err(|error| error.to_string())?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!(
                "no commit was found for `{rev}` in the repository {}",
                repo.display()
            )
        } else {
            stderr
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// What [`landed_base`] found for a checkout.
pub(super) enum LandedBase {
    /// The tip of the default branch on the remote, fetched now or less than [`LANDED_TIP_TTL`] ago.
    Fetched(String),
    /// Fetching failed: the tip the tracking ref `<remote>/<branch>` kept from an earlier fetch.
    LastFetched {
        tip: String,
        remote: String,
        branch: String,
    },
    /// The checkout has this remote, but no default branch tip could be fetched or found.
    NoTip(String),
    /// The checkout has no remote a base could come from.
    NoRemote,
}

impl LandedBase {
    /// The commit a lane starts at, and what its first message says when that commit may be behind
    /// the remote. With no tip the lane starts at the checkout's `HEAD`.
    pub(super) fn start(self, repo: &Path) -> Result<(String, Option<String>), String> {
        Ok(match self {
            Self::Fetched(tip) => (tip, None),
            Self::LastFetched { tip, remote, branch } => {
                let note = format!(
                    "This lane's worktree starts at {tip}, the last fetched {remote}/{branch}, because fetching failed, so it may be behind the remote."
                );
                (tip, Some(note))
            }
            Self::NoTip(remote) => {
                let head = commit_of(repo, "HEAD")?;
                let note = format!(
                    "This lane's worktree starts at the checkout's HEAD {head}, which may be behind {remote}, because no default branch tip could be fetched or found."
                );
                (head, Some(note))
            }
            Self::NoRemote => (commit_of(repo, "HEAD")?, None),
        })
    }
}

/// The sentence a read-only lane reads first when the checkout it reads is `count` commits behind.
pub(super) fn behind_note_text(repo: &Path, remote: &str, count: u64) -> String {
    let commits = if count == 1 { "commit" } else { "commits" };
    format!(
        "This lane reads the checkout {} as it stands: it is {count} {commits} behind {remote}/HEAD as last fetched. Read landed code with `git show {remote}/HEAD:<path>`.",
        repo.display()
    )
}

/// The tip of the checkout's default branch on its remote, fetched first unless it was fetched less
/// than [`LANDED_TIP_TTL`] ago. Blocks on git, or on the fetch another caller is running. A landing
/// pushes a branch to the remote and never moves a local branch, so the remote tip is the code that
/// has landed while the checkout's `HEAD` is whatever branch the developer left it on, often behind.
/// A failed fetch, one that outlives `timeout` included, answers with the tip fetched before, when
/// there is one; only a freshly fetched tip is cached.
pub(super) fn landed_base(repo: &Path, timeout: Duration) -> LandedBase {
    let cached = LANDED_TIPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(repo)
        .filter(|(at, _)| at.elapsed() < LANDED_TIP_TTL)
        .map(|(_, tip)| tip.clone());
    if let Some(tip) = cached {
        return LandedBase::Fetched(tip);
    }
    let Some(remote) = remote_of(repo) else {
        return LandedBase::NoRemote;
    };
    let Some(branch) = default_branch(repo, &remote, timeout) else {
        return LandedBase::NoTip(remote);
    };
    let tracking = format!("refs/remotes/{remote}/{branch}");
    let (at, tip) = match recent_fetch(repo, &remote, &branch, &tracking) {
        Some(recent) => recent,
        None => {
            let Some(recent) = shared_fetch(repo, &remote, &branch, &tracking, timeout) else {
                return match commit_of(repo, &tracking) {
                    Ok(tip) => LandedBase::LastFetched { tip, remote, branch },
                    Err(_) => LandedBase::NoTip(remote),
                };
            };
            recent
        }
    };
    LANDED_TIPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(repo.to_path_buf(), (at, tip.clone()));
    LandedBase::Fetched(tip)
}

/// [`fetch_tip`], run once for the callers that want the same ref of the same checkout while it is in
/// flight. A fetch that began [`LANDED_TIP_TTL`] or longer ago takes no new waiters. A failed fetch
/// answers only the caller that ran it: each waiter then fetches for itself. A caller that panics
/// while it fetches leaves the flight empty, and one of its waiters fetches.
fn shared_fetch(
    repo: &Path,
    remote: &str,
    branch: &str,
    tracking: &str,
    timeout: Duration,
) -> Option<(Instant, String)> {
    let key = (repo.to_path_buf(), tracking.to_owned());
    // The map guard drops with this block, so no caller holds it while git runs.
    let flight = {
        let mut fetches = FETCHES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = fetches
            .entry(key.clone())
            .or_insert_with(|| (Instant::now(), Flight::default()));
        if entry.0.elapsed() >= LANDED_TIP_TTL {
            *entry = (Instant::now(), Flight::default());
        }
        Arc::clone(&entry.1)
    };
    let mut ran = false;
    let shared = flight.get_or_init(|| {
        ran = true;
        let fetched = fetch_tip(repo, remote, branch, tracking, timeout);
        let mut fetches = FETCHES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if fetches
            .get(&key)
            .is_some_and(|(_, current)| Arc::ptr_eq(current, &flight))
        {
            fetches.remove(&key);
        }
        fetched
    });
    match shared {
        None if !ran => fetch_tip(repo, remote, branch, tracking, timeout),
        answer => answer.clone(),
    }
}

/// Fetches `branch` of `remote` into `tracking` and returns the commit it then names, with the instant
/// the fetch ended. `None` when the fetch fails or leaves no such commit.
fn fetch_tip(
    repo: &Path,
    remote: &str,
    branch: &str,
    tracking: &str,
    timeout: Duration,
) -> Option<(Instant, String)> {
    let mut fetch = allocation_fetch(repo);
    fetch
        .arg(remote)
        .arg(format!("+refs/heads/{branch}:{tracking}"));
    let fetched = bounded_output(&mut fetch, timeout, Caller::Daemon);
    if !fetched.is_ok_and(|out| out.is_some_and(|out| out.status.success())) {
        return None;
    }
    let tip = commit_of(repo, tracking).ok()?;
    Some((Instant::now(), tip))
}

/// The remote, and how many commits the checkout's `HEAD` lacks from that remote's default branch
/// as last fetched. Never fetches. `None` when it lacks none, or when anything needed to count is
/// missing.
pub(super) fn commits_behind(repo: &Path) -> Option<(String, u64)> {
    let remote = remote_of(repo)?;
    let out = parent_git(repo)
        .args(["rev-list", "--count"])
        .arg(format!("HEAD..refs/remotes/{remote}/HEAD"))
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let count: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    (count > 0).then_some((remote, count))
}

/// The tip another process, such as the spawning CLI, fetched less than [`LANDED_TIP_TTL`] ago, and
/// when. Git records each fetch in `FETCH_HEAD`; only a sole line for this branch of this remote whose
/// commit the tracking ref still names counts. A fetch that appends keeps older lines under a new file
/// time, so the file time dates a line only when it is the only one. `None` means the caller fetches.
fn recent_fetch(
    repo: &Path,
    remote: &str,
    branch: &str,
    tracking: &str,
) -> Option<(Instant, String)> {
    let out = parent_git(repo)
        .args(["rev-parse", "--git-path", "FETCH_HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path = repo.join(String::from_utf8_lossy(&out.stdout).trim());
    let age = std::fs::metadata(&path).ok()?.modified().ok()?.elapsed().ok()?;
    if age >= LANDED_TIP_TTL {
        return None;
    }
    let tip = commit_of(repo, tracking).ok()?;
    let out = parent_git(repo)
        .args(["remote", "get-url"])
        .arg(remote)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = fetch_head_url(String::from_utf8_lossy(&out.stdout).trim());
    let source = format!("branch '{branch}' of ");
    let text = std::fs::read_to_string(&path).ok()?;
    let mut lines = text.lines();
    let line = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    let mut fields = line.splitn(3, '\t');
    let recorded = fields.next() == Some(tip.as_str())
        && fields
            .nth(1)
            .and_then(|text| text.strip_prefix(&source))
            .is_some_and(|from| fetch_head_url(from) == url);
    if !recorded {
        return None;
    }
    Some((Instant::now().checked_sub(age)?, tip))
}

/// `url` as git writes it in `FETCH_HEAD`: no credentials, no trailing `/`, no `.git` suffix.
fn fetch_head_url(url: &str) -> String {
    let start = url.find("://").map_or(0, |at| at + 3);
    let host = match url[start..].find(if start > 0 { '/' } else { ':' }) {
        Some(len) => &url[start..start + len],
        None if start > 0 => &url[start..],
        None => "",
    };
    let mut bare = url.to_owned();
    // A `/` before the `:` makes it a local path, where `@` is part of a name.
    if let Some(at) = host.rfind('@')
        && !host.contains('/')
    {
        bare.replace_range(start..=start + at, "");
    }
    let bare = bare.trim_end_matches('/');
    bare.strip_suffix(".git")
        .unwrap_or(bare)
        .trim_end_matches('/')
        .to_owned()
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
    if let Some(listed) = bounded_output(&mut list, timeout, Caller::Daemon).ok()?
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

/// The commit a lane starts from: `base` when the caller named one, else the `HEAD` of a lane's own
/// worktree, else the tip of the checkout's default branch on its remote, with the note the lane
/// reads when that start may be behind the remote (see [`LandedBase::start`]). A named commit the
/// checkout lacks is fetched from `origin` first. One still absent is an error, never `HEAD`: a lane
/// that started from other code than the caller named would report on the wrong tree.
pub(super) fn resolve_base(
    repo: &Path,
    source_root: &Path,
    base: Option<&str>,
    timeout: Duration,
) -> Result<(String, Option<String>), AllocError> {
    let Some(base) = base else {
        if is_lane_worktree(repo, source_root) {
            return commit_of(repo, "HEAD").map(|head| (head, None)).map_err(AllocError::Git);
        }
        return landed_base(repo, timeout).start(repo).map_err(AllocError::Git);
    };
    if let Some(found) = short_commit(repo, base) {
        return Ok((found, None));
    }
    if !is_commit_sha(base) {
        return Err(AllocError::BaseMissing {
            base: base.to_owned(),
            detail: "a base is a full 40 or 64 digit commit SHA".to_owned(),
        });
    }
    if let Ok(found) = commit_of(repo, base) {
        return Ok((found, None));
    }
    let mut fetch = allocation_fetch(repo);
    fetch.args(["origin", base]);
    let Some(fetched) = bounded_output(&mut fetch, timeout, Caller::Daemon)? else {
        return Err(AllocError::BaseMissing {
            base: base.to_owned(),
            detail: format!(
                "not in the checkout, and `git fetch origin {base}` printed nothing for {}s (task.claimPushTimeoutSecs), so it was killed",
                timeout.as_secs()
            ),
        });
    };
    if !fetched.status.success() {
        return Err(AllocError::BaseMissing {
            base: base.to_owned(),
            detail: format!(
                "not in the checkout, and `git fetch origin {base}` failed: {}",
                without_progress(&String::from_utf8_lossy(&fetched.stderr))
            ),
        });
    }
    commit_of(repo, base).map(|found| (found, None)).map_err(|stderr| AllocError::BaseMissing {
        base: base.to_owned(),
        detail: format!("fetched, but the checkout still has no such commit: {stderr}"),
    })
}

/// `git fetch` in `repo` for an allocation, which [`bounded_output`] runs: `--progress` prints while
/// objects arrive, so a transfer that moves is not cut, and `--keep` stores them as one pack, renamed
/// into place when whole, so a cut fetch never leaves a commit without its files (git's default for a
/// small pack writes each object as it arrives).
fn allocation_fetch(repo: &Path) -> Command {
    let mut fetch = parent_git(repo);
    fetch
        .args(["fetch", "--no-tags", "--progress", "--keep"])
        .env("GIT_TERMINAL_PROMPT", "0");
    fetch
}

/// What `git fetch --progress` said besides its progress meters. A meter redraws its line with `\r`
/// and reads `title: count`, the title without a colon or digit and the count followed by `%`, `,`
/// or nothing; the peer's `Total N (delta M), ...` line closes them. ssh's own lines can hold
/// `:<digit>` too, so no looser shape is dropped.
fn without_progress(stderr: &str) -> String {
    // What follows the number `text` starts with, or `None` when it starts with no digit.
    fn after_number(text: &str) -> Option<&str> {
        let rest = text.trim_start_matches(|c: char| c.is_ascii_digit());
        (rest.len() < text.len()).then_some(rest)
    }
    let meter = |line: &str| {
        let line = line.strip_prefix("remote:").map_or(line, str::trim_start);
        line.is_empty()
            || line
                .strip_prefix("Total ")
                .and_then(after_number)
                .is_some_and(|rest| rest.starts_with(" (delta "))
            || line.split_once(": ").is_some_and(|(title, count)| {
                !matches!(title, "fatal" | "error" | "warning")
                    && !title.contains(|c: char| c == ':' || c.is_ascii_digit())
                    && after_number(count.trim_start())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['%', ',']))
            })
    };
    stderr
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !meter(line))
        .collect::<Vec<_>>()
        .join("\n")
}
