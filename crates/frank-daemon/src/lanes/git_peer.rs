//! The git half of a remote lane, run by the daemon that owns the lane: what the checkout here is
//! (origin, `HEAD`, dirty paths), the base commit pushed into the peer's checkout, and the lane's
//! branch fetched back. Both transfers go over the peer's ssh destination, so the peer needs no
//! git remote configured for this machine and no path of this machine ever reaches it.
//!
//! The calls block, so an async caller runs them on `spawn_blocking`. Each command that talks to the
//! peer is killed once it prints nothing for the `stall` its caller passes (`bounded_output`).
//!
//! Source: RemoteLanes-2026-10-29 report ("Git branch exchange"); herdr's rule that a failed
//! mutation proves nothing, so the transfers here are idempotent refs and are simply repeated.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use frank_proc::silence_limit::{Caller, bounded_output};

/// The bases sent to peers, one lock per peer url and commit, true once the peer took the push.
/// Spawns that push the same base to the same peer take turns: the first sends it, and each later one
/// asks the peer whether its ref still names the commit and sends nothing when it does.
static PUSHES: Mutex<BTreeMap<String, Arc<Mutex<bool>>>> = Mutex::new(BTreeMap::new());

/// Why a base did not reach its peer. Both carry git's one-line message.
#[derive(Debug)]
pub enum PushError {
    /// The connection failed or went silent, so the same push may work later.
    Transport(String),
    /// Anything else: a rejected ref, authentication, the host key, a missing repository.
    Refused(String),
}

/// How long ssh waits to connect to a peer before the git call fails.
const SSH_CONNECT_TIMEOUT_SECS: u64 = 10;

/// What ssh and git print on stderr when the connection, not the peer's answer, failed.
const TRANSPORT_FAILURES: &[&str] = &[
    "Connection closed",
    "Connection reset",
    "Connection refused",
    "Connection timed out",
    "Operation timed out",
    "closed by remote host",
    "Broken pipe",
    "kex_exchange_identification",
    "banner exchange",
    "No route to host",
    "Host is down",
    "Network is unreachable",
    "Could not resolve hostname",
    "hung up unexpectedly",
    "unexpected disconnect",
];

/// The ref namespace a pushed base lives under on the peer. It keeps the commit reachable for the
/// peer's gc without touching a branch the peer's checkout has checked out.
pub fn base_ref(sha: &str) -> String {
    format!("refs/frank/base/{sha}")
}

/// The ref a lane's branch is fetched to here.
pub fn lane_ref(machine: &str, lane: &str) -> String {
    format!("refs/remotes/{machine}/lane/{lane}")
}

/// The branch a write lane commits to on its machine.
pub fn lane_branch(lane: &str) -> String {
    format!("frank/lane/{lane}")
}

/// The branch a lane's workspace commits to. A revived lane keeps the branch its origin lane wrote,
/// so the row's branch wins over the branch its new id would name.
pub fn workspace_branch(branch: Option<&str>, lane: &str) -> String {
    branch.map(str::to_owned).unwrap_or_else(|| lane_branch(lane))
}

/// The branch a settle saves a lane's uncommitted leftovers to.
pub fn wip_branch(lane: &str) -> String {
    format!("frank/wip/{lane}")
}

/// The git url of `path` on the ssh destination `ssh`.
pub fn url(ssh: &str, path: &Path) -> String {
    format!("ssh://{ssh}{}", path.display())
}

fn git(cwd: &Path, args: &[&str], stall: Option<Duration>) -> Result<String, String> {
    git_stderr(cwd, args, stall).map_err(|(message, _)| message)
}

/// [`git`], with the whole stderr beside the one-line message of a failure, or `None` when the
/// `stall` deadline ended the command. A command that talks to a peer over ssh has a `stall`; a
/// local one has none.
fn git_stderr(
    cwd: &Path,
    args: &[&str],
    stall: Option<Duration>,
) -> Result<String, (String, Option<String>)> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(std::process::Stdio::null());
    let name = args.first().copied().unwrap_or("");
    let ran = match stall {
        None => command.output().map(Some),
        Some(stall) => {
            command.env(
                "GIT_SSH_COMMAND",
                format!(
                    "ssh -o BatchMode=yes -o ControlPath=none -o ConnectTimeout={SSH_CONNECT_TIMEOUT_SECS} -o StrictHostKeyChecking=yes"
                ),
            );
            bounded_output(&mut command, stall, Caller::Daemon)
        }
    };
    let output = ran
        .map_err(|error| (format!("git {name}: {error}"), Some(String::new())))?
        .ok_or_else(|| {
            // Only a command with a stall can come back with no output.
            let secs = stall.unwrap_or_default().as_secs();
            let message = format!(
                "git {name} printed nothing for {secs}s (task.claimPushTimeoutSecs), so it was killed"
            );
            (message, None)
        })?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Progress lines end in `\r`, so the last line starts after either break.
    let detail = stderr
        .split(['\n', '\r'])
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("");
    let message = format!("git {name} failed ({}): {detail}", output.status);
    Err((message, Some(stderr.into_owned())))
}

/// A failed push or `ls-remote` as a [`PushError`]. One the deadline ended is a transport failure:
/// the connection stopped moving and nothing was answered. Otherwise it is read from all of stderr: an
/// ssh failure's last line does not say what failed, so a transport error also carries the line that does.
fn push_error((mut message, stderr): (String, Option<String>)) -> PushError {
    let Some(stderr) = stderr else {
        return PushError::Transport(message);
    };
    let rejected = stderr.contains("[rejected]") || stderr.contains("[remote rejected]");
    let said = stderr
        .lines()
        .find(|line| TRANSPORT_FAILURES.iter().any(|said| line.contains(said)));
    match said.map(str::trim) {
        Some(line) if !rejected => {
            if !message.contains(line) {
                message.push_str(": ");
                message.push_str(line);
            }
            PushError::Transport(message)
        }
        _ => PushError::Refused(message),
    }
}

/// The checkout's `origin` url: the repository identity a remote lane names.
pub fn origin(cwd: &Path) -> Result<String, String> {
    git(cwd, &["remote", "get-url", "origin"], None)
        .map_err(|error| format!("cannot name the repository of {}: {error}", cwd.display()))
}

/// The full commit `HEAD` names.
pub fn head(cwd: &Path) -> Result<String, String> {
    git(cwd, &["rev-parse", "--verify", "HEAD^{commit}"], None)
}

/// The tip of the lane's branch (`branch`, else `frank/lane/<id>`) in the repository `dir` is a worktree of,
/// read from git's files with no process: `settle` runs on the event loop, where a spawned git
/// blocks every session. Unlike [`read_head`], this names the branch itself, so a detached HEAD
/// past the gated sha does not label the branch with the detached commit.
pub fn branch_tip(dir: &Path, lane: &str, branch: Option<&str>) -> io::Result<String> {
    let dot_git = worktree_metadata(dir)?;
    let gitdir = if dot_git.is_file() {
        let text = fs::read_to_string(&dot_git)?;
        let target = text
            .lines()
            .find_map(|line| line.strip_prefix("gitdir:"))
            .ok_or_else(|| invalid(&dot_git, "no gitdir line"))?;
        let parent = dot_git.parent().unwrap_or(dir);
        parent.join(target.trim())
    } else {
        dot_git.clone()
    };
    let common = match fs::read_to_string(gitdir.join("commondir")) {
        Ok(text) => gitdir.join(text.trim()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => gitdir.clone(),
        Err(error) => return Err(error),
    };
    let name = format!("refs/heads/{}", workspace_branch(branch, lane));
    match fs::read_to_string(common.join(&name)) {
        Ok(text) => {
            return commit(text.trim())
                .map(str::to_owned)
                .ok_or_else(|| invalid(&common.join(&name), "ref is not a commit"));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::read_to_string(common.join("packed-refs"))?
        .lines()
        .find_map(|line| {
            let (sha, reference) = line.split_once(' ')?;
            (reference.trim() == name)
                .then(|| commit(sha.trim()))
                .flatten()
                .map(str::to_owned)
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no commit for {name}"),
            )
        })
}

/// The `.git` entry of the worktree that holds `dir`: a file in a linked worktree, the directory
/// in the main checkout. One place names it, so the two no-process tip reads cannot drift apart.
fn worktree_metadata(dir: &Path) -> io::Result<PathBuf> {
    dir.ancestors()
        .map(|ancestor| ancestor.join(".git"))
        .find(|candidate| candidate.exists())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} is in no git worktree", dir.display()),
            )
        })
}

/// The commit the `HEAD` of the worktree that holds `dir` names, read from git's files with no
/// process: `record_head` runs on the event loop, where a spawned git blocks every session.
/// `dir` may be a subdirectory of the worktree.
pub fn read_head(dir: &Path) -> io::Result<String> {
    let dot_git = worktree_metadata(dir)?;
    let gitdir = if dot_git.is_file() {
        let text = fs::read_to_string(&dot_git)?;
        let target = text
            .lines()
            .find_map(|line| line.strip_prefix("gitdir:"))
            .ok_or_else(|| invalid(&dot_git, "no gitdir line"))?;
        let parent = dot_git.parent().unwrap_or(dir);
        parent.join(target.trim())
    } else {
        dot_git
    };
    let head = fs::read_to_string(gitdir.join("HEAD"))?;
    let head = head.trim();
    if let Some(sha) = commit(head) {
        return Ok(sha.to_owned());
    }
    let name = head
        .strip_prefix("ref: ")
        .ok_or_else(|| invalid(&gitdir, "HEAD is neither a commit nor a ref"))?;
    let common = match fs::read_to_string(gitdir.join("commondir")) {
        Ok(text) => gitdir.join(text.trim()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => gitdir.clone(),
        Err(error) => return Err(error),
    };
    match fs::read_to_string(common.join(name)) {
        Ok(text) => {
            return commit(text.trim())
                .map(str::to_owned)
                .ok_or_else(|| invalid(&common.join(name), "ref is not a commit"));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::read_to_string(common.join("packed-refs"))?
        .lines()
        .filter(|line| !line.starts_with('#') && !line.starts_with('^'))
        .find_map(|line| {
            let (sha, refname) = line.split_once(' ')?;
            (refname == name).then(|| sha.to_owned())
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{name} is not in {}", common.display()),
            )
        })
}

/// A full object name, SHA-1 or SHA-256: 40 or 64 hex digits.
fn commit(text: &str) -> Option<&str> {
    let hex = text.len() == 40 || text.len() == 64;
    (hex && text.bytes().all(|b| b.is_ascii_hexdigit())).then_some(text)
}

fn invalid(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {why}", path.display()),
    )
}

/// Most words a path name may span in a brief: `notes/05 Features/Future.md` is three.
const PATH_NAME_WORDS: usize = 8;

/// Wrappers a brief puts around a path name, trimmed from the start of the name.
pub(super) const PATH_LEAD: &[char] = &['`', '\'', '"', '(', '[', '{', '<', '*'];

/// Wrappers and sentence punctuation trimmed from the end of a path name.
const PATH_TAIL: &[char] = &[
    '`', '\'', '"', ')', ']', '}', '>', ',', ';', ':', '.', '?', '!', '*',
];

/// A quoted name is one whole-span candidate (`whole = true`) before its first word (`whole = false`),
/// so a quoted filename with spaces still matches whole while a backticked command exposes its
/// executable. For unquoted prose prefer the longest match on this line (`whole = true`). Slice the
/// brief so even repeated spaces survive.
pub(super) fn path_runs<T>(
    text: &str,
    mut visit: impl FnMut(&str, bool) -> ControlFlow<T>,
) -> Option<T> {
    let line = text.lines().next()?;
    let name = line.trim_start_matches(PATH_LEAD);
    if let Some(quote) = line[..line.len() - name.len()].chars().next_back()
        && matches!(quote, '`' | '\'' | '"')
        && let Some((quoted, _)) = name.split_once(quote)
    {
        if let Some(found) = visit(quoted, true).break_value() {
            return Some(found);
        }
        if let Some(word) = quoted.split_whitespace().next()
            && let ControlFlow::Break(found) = visit(word, false)
        {
            return Some(found);
        }
        return None;
    }
    let mut ends = [0; PATH_NAME_WORDS];
    let mut count = 0;
    for word in name.split_whitespace().take(PATH_NAME_WORDS) {
        ends[count] = word.as_ptr() as usize - name.as_ptr() as usize + word.len();
        count += 1;
    }
    for &end in ends[..count].iter().rev() {
        if let ControlFlow::Break(found) = visit(name[..end].trim_end_matches(PATH_TAIL), true) {
            return Some(found);
        }
    }
    None
}

/// The path name a trimmed run spells: each `:<line>` or `:<line>-<line>` suffix dropped
/// (`notes/x.md:42:7`, `notes/x.md:42-50`).
pub(super) fn path_name(mut name: &str) -> &str {
    while let Some((head, line)) = name.rsplit_once(':') {
        if !is_line_span(line) {
            break;
        }
        name = head.trim_end_matches(PATH_TAIL);
    }
    name
}

/// A line number or a span of them: `42` or `42-50`.
fn is_line_span(text: &str) -> bool {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    match text.split_once('-') {
        Some((first, last)) => digits(first) && digits(last),
        None => digits(text),
    }
}

/// A root names the repository, not every file in it. An absent path may be an output the lane
/// will create. For an existing path require presence in the selected base and a tracked working
/// copy clean against source `HEAD` (which may sit at another commit than the base); when `selected`
/// is false the base is the fetched default-branch tip, so the working copy must also match `base`.
/// An ignored or untracked file is just as local as a dirty one. Never match neighbouring names.
pub fn path_not_committed(root: &Path, relative: &Path, base: &str, selected: bool) -> bool {
    let path = root.join(relative);
    if relative.as_os_str().is_empty() || !path.exists() {
        return false;
    }
    let name = format!("./{}", relative.display());
    let literal = |args: &[&str]| {
        let mut command = vec!["--literal-pathspecs"];
        command.extend_from_slice(args);
        git(root, &command, None)
    };
    git(root, &["cat-file", "-e", &format!("{base}:{name}")], None).is_err()
        || literal(&["ls-files", "--error-unmatch", "--", &name]).is_err()
        || literal(&["diff", "--quiet", "HEAD", "--", &name]).is_err()
        || (!selected && literal(&["diff", "--quiet", base, "--", &name]).is_err())
        || (path.is_dir()
            && literal(&["ls-files", "--others", "--", &name])
                .map_or(true, |others| !others.is_empty()))
}

/// Whether git reports uncommitted work at or under `relative` in the repository `root`: a tracked
/// change, a staged change, or an untracked file git does not ignore. An ignored file is not reported.
/// A failed status counts as uncommitted, as a failed check does in [`path_not_committed`].
pub fn uncommitted(root: &Path, relative: &Path) -> bool {
    let name = relative.display().to_string();
    git(
        root,
        &["--literal-pathspecs", "status", "--porcelain", "--untracked-files=all", "--", &name],
        None,
    )
    .map_or(true, |lines| !lines.is_empty())
}

/// Whether git ignores `relative` in the repository `root`. A tracked path is never ignored.
pub fn ignored(root: &Path, relative: &Path) -> bool {
    let name = relative.display().to_string();
    git(root, &["check-ignore", "--quiet", "--", &name], None).is_ok()
}

/// Pushes commit `sha` of the checkout at `cwd` to `refs/frank/base/<sha>` in the peer's checkout.
/// Repeating it changes nothing, and pushes of one base to one peer take turns (`PUSHES`). A base the
/// peer already took is not pushed again while the peer's ref still names it. A peer that stops
/// answering for `stall` is [`PushError::Transport`], like a connection that broke.
pub fn push_base(cwd: &Path, ssh: &str, remote: &Path, sha: &str, stall: Duration) -> Result<(), PushError> {
    let peer = url(ssh, remote);
    let turn = PUSHES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(format!("{peer} {sha}"))
        .or_default()
        .clone();
    let mut pushed = turn.lock().unwrap_or_else(PoisonError::into_inner);
    let reference = base_ref(sha);
    if *pushed {
        let listed = git_stderr(cwd, &["ls-remote", &peer, &reference], Some(stall)).map_err(push_error)?;
        if listed.split_whitespace().next() == Some(sha) {
            return Ok(());
        }
        *pushed = false;
    }
    push_ref(cwd, &peer, sha, &reference, stall)?;
    *pushed = true;
    Ok(())
}

/// Pushes commit `sha` to `reference` in the repository at `url`. A push that loses a race to another
/// push of the same commit fails with the ref already created at `sha`; the ref the peer lists is then
/// the one this push wanted, so it succeeds.
fn push_ref(cwd: &Path, url: &str, sha: &str, reference: &str, stall: Duration) -> Result<(), PushError> {
    let refspec = format!("{sha}:{reference}");
    let failure = match git_stderr(cwd, &["push", "--progress", url, &refspec], Some(stall)) {
        Ok(_) => return Ok(()),
        Err(failure) => failure,
    };
    match git(cwd, &["ls-remote", url, reference], Some(stall)) {
        Ok(listed) if listed.split_whitespace().next() == Some(sha) => Ok(()),
        _ => Err(push_error(failure)),
    }
}

/// Pushes `sha`, a head a peer's lane reported and this machine fetched, to `origin` as `branch`. The
/// push never forces: a branch that already names another commit is refused and the error says so.
pub fn push_fetched_head(cwd: &Path, sha: &str, branch: &str, stall: Duration) -> Result<(), String> {
    let refspec = format!("{sha}:refs/heads/{branch}");
    git_stderr(cwd, &["push", "--quiet", "origin", &refspec], Some(stall))
        .map(|_| ())
        .map_err(|(error, _)| error)
}

/// Fetches commit `commit` from the peer's checkout into `reference` here, returning the commit it
/// now names. The commit is named by sha, because a Frank unit's worktree is on its unit branch, not on the
/// lane's `frank/lane/<id>`: the sha is the head the machine reported. The leading `+` lets a repeat
/// move `reference` onto the same commit again.
pub fn fetch_commit(
    cwd: &Path,
    ssh: &str,
    remote: &Path,
    commit: &str,
    reference: &str,
    stall: Duration,
) -> Result<String, String> {
    let refspec = format!("+{commit}:{reference}");
    // `--keep` takes the pack through index-pack, which reports progress while an object arrives.
    // git's default for a small pack, unpack-objects, prints nothing until a whole object is in.
    git(
        cwd,
        &["fetch", "--progress", "--keep", &url(ssh, remote), &refspec],
        Some(stall),
    )?;
    git(
        cwd,
        &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
        None,
    )
}

