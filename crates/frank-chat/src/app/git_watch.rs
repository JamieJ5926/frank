use super::clock;
use anyhow::Result;
use frank_tui_chat::chat::GitStatus;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};
use tokio::task::{JoinError, JoinHandle};

/// Resolves when the git read ends, with its result. With no read running it resolves to `None`,
/// which disables its select branch.
pub(in crate::app) async fn git_done(
    git: &mut Option<GitWatch>,
) -> Option<Result<Option<GitStatus>, JoinError>> {
    let task = git.as_mut()?.task.as_mut()?;
    Some(task.await)
}
/// Reads the repo status at `cwd` with `git status --porcelain`. `None` outside a repo.
pub(in crate::app) fn read_status(cwd: &Path) -> Option<GitStatus> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--branch",
            "--untracked-files=normal",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_status(&String::from_utf8_lossy(&output.stdout))
}
/// Counts what `git status --porcelain=v1 --branch` prints: X marks a staged change, Y an unstaged
/// one, and `??` an untracked file.
pub(in crate::app) fn parse_status(text: &str) -> Option<GitStatus> {
    let mut branch = None;
    let (mut unstaged, mut staged, mut untracked) = (0, 0, 0);
    for line in text.lines() {
        if let Some(header) = line.strip_prefix("## ") {
            branch = Some(branch_name(header));
            continue;
        }
        let bytes = line.as_bytes();
        if bytes.len() < 3 {
            continue;
        }
        let (x, y) = (bytes[0], bytes[1]);
        if x == b'?' && y == b'?' {
            untracked += 1;
            continue;
        }
        if x != b' ' && x != b'?' {
            staged += 1;
        }
        if y != b' ' && x != b'?' {
            unstaged += 1;
        }
    }
    Some(GitStatus {
        branch: branch?,
        staged,
        unstaged,
        untracked,
    })
}
/// The branch name from git's `## ` header, without the upstream, the no-commit prefix or the
/// detached marker.
pub(in crate::app) fn branch_name(header: &str) -> String {
    let header = header
        .strip_prefix("No commits yet on ")
        .or_else(|| header.strip_prefix("Initial commit on "))
        .unwrap_or(header);
    let end = header
        .find("...")
        .or_else(|| header.find(" ["))
        .unwrap_or(header.len());
    header[..end].trim_end_matches(" (no branch)").to_string()
}

/// The index and HEAD files of the repo at `cwd`, as git names them. A linked worktree keeps both
/// under its gitdir, not under `<cwd>/.git`, so the paths come from `git rev-parse --git-path`.
/// `None` outside a repo.
fn git_files(cwd: &Path) -> Option<[PathBuf; 2]> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--git-path", "index", "--git-path", "HEAD"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    let index = cwd.join(lines.next()?);
    let head = cwd.join(lines.next()?);
    Some([index, head])
}

/// The mtimes of the index and HEAD; `None` for a file that cannot be stat'ed.
fn stamp(files: &[PathBuf; 2]) -> [Option<SystemTime>; 2] {
    files
        .each_ref()
        .map(|file| std::fs::metadata(file).and_then(|meta| meta.modified()).ok())
}

/// The footer's git segment: the repo status, read on a blocking thread. A read runs when the
/// index or HEAD mtime moved since the last read began (the fast path, checked every second), and
/// at least every `every` (the slow path, which catches working-tree edits).
/// One read is in flight at a time, and `next` is when the next check runs.
pub(in crate::app) struct GitWatch {
    pub(in crate::app) cwd: PathBuf,
    pub(in crate::app) every: Duration,
    pub(in crate::app) next: Instant,
    pub(in crate::app) status: Option<GitStatus>,
    pub(in crate::app) task: Option<JoinHandle<Option<GitStatus>>>,
    files: Option<[PathBuf; 2]>,
    /// The mtimes the last read began with.
    stamp: Option<[Option<SystemTime>; 2]>,
    /// When the last read began.
    read_at: Option<Instant>,
}
impl GitWatch {
    /// Resolves the repo's index and HEAD once, here, so each later check is only a stat.
    pub(in crate::app) fn new(cwd: PathBuf, every: Duration) -> Self {
        let files = git_files(&cwd);
        Self {
            cwd,
            every,
            next: Instant::now(),
            status: None,
            task: None,
            files,
            stamp: None,
            read_at: None,
        }
    }

    /// When the next check runs: none while one is in flight.
    pub(in crate::app) fn deadline(&self) -> Option<Instant> {
        self.task.is_none().then_some(self.next)
    }

    /// Whether a read should start at `now`: the index or HEAD moved, or `every` has passed since
    /// the last read began.
    fn due(&self, now: Instant) -> bool {
        let moved = match &self.files {
            Some(files) => self.stamp != Some(stamp(files)),
            None => false,
        };
        moved
            || match self.read_at {
                None => true,
                Some(at) => now.duration_since(at) >= self.every,
            }
    }

    /// Returns true when a read starts at `now`, and records the mtimes it answers to. Otherwise
    /// it schedules the next check one `ONE_SECOND` on and returns false.
    pub(in crate::app) fn check(&mut self, now: Instant) -> bool {
        if self.due(now) {
            self.stamp = self.files.as_ref().map(stamp);
            self.read_at = Some(now);
            true
        } else {
            self.next = now + clock::ONE_SECOND;
            false
        }
    }
}
