//! `frank vault commit -m MSG PATH...`: commits the named paths of the vault repo and nothing else.
//! `frank vault open`: makes the agent folder an Obsidian vault and writes its index.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use frank_runtime::runtime::setup::Setup;
use frank_settings::task::TaskSettings;

/// Makes the agent folder an Obsidian vault and writes its index file, replacing any earlier one.
/// The index lists the folders and `.md` notes of the agent folder, dot names and the index itself
/// left out, as one line each. Returns the absolute index path, a newline, then the index body.
pub fn open(trust_override: Option<bool>) -> Result<String> {
    let setup = Setup::load(trust_override)?;
    let app = &setup.app;
    let agent_dir = &setup.agent_dir;

    let obsidian_dir = agent_dir.join(&app.obsidian_dir_name);
    fs::create_dir_all(&obsidian_dir)?;
    let app_file = obsidian_dir.join(&app.obsidian_app_file);
    if !app_file.exists() {
        frank_fs::durable_write::durable_write(&app_file, app.obsidian_app_body.as_bytes())?;
    }

    let mut lines = Vec::new();
    for entry in fs::read_dir(agent_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == app.agent_vault_index {
            continue;
        }
        if entry.file_type()?.is_dir() {
            lines.push(format!("- {name}/"));
        } else if let Some(stem) = name.strip_suffix(".md") {
            lines.push(format!("- [[{stem}]]"));
        }
    }
    lines.sort();
    let listing = if lines.is_empty() {
        "(empty)".to_string()
    } else {
        lines.join("\n")
    };

    let index_path = agent_dir.join(&app.agent_vault_index);
    let body = format!("# Agent vault\n\n{}\n\n{listing}\n", agent_dir.display());
    frank_fs::durable_write::durable_write(&index_path, body.as_bytes())?;
    Ok(format!("{}\n{body}", index_path.display()))
}

/// Stages and commits `paths` in the first `task.claimRepos` repo, and returns the new short sha.
/// Paths are absolute before git sees them, because git resolves relative pathspecs against `-C`.
pub fn commit(message: &str, paths: &[PathBuf], trust_override: Option<bool>) -> Result<String> {
    let setup = Setup::load(trust_override)?;
    let repos = setup
        .loaded
        .settings
        .get::<TaskSettings>()
        .claim_repo_paths(&setup.agent_dir)?;
    let Some(repo) = repos.first() else {
        bail!("set task.claimRepos to the vault repo before frank vault commit");
    };
    let cwd = std::env::current_dir()?;
    let paths: Vec<PathBuf> = paths.iter().map(|path| cwd.join(path)).collect();

    let _lock = VaultLock::acquire(repo)?;
    let add = git_output(repo, &["add", "-A", "--"], &paths)?;
    if !add.status.success() {
        bail!("{}", String::from_utf8_lossy(&add.stderr).trim());
    }

    let commit = git_output(repo, &["commit", "-m", message, "--"], &paths)?;
    if !commit.status.success() {
        // git says "nothing to commit" on stdout, and its other refusals on stderr.
        let stderr = String::from_utf8_lossy(&commit.stderr);
        let stdout = String::from_utf8_lossy(&commit.stdout);
        let message = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        if message.is_empty() {
            bail!("git commit failed with no message");
        }
        bail!("{message}");
    }

    // git prints `[<branch> <sha>] <subject>` for the commit it made. Reading the sha from that line,
    // not from a second `git rev-parse`, keeps it this commit's own when another commit lands first.
    // A branch name has no space, so the header ends at the first "] ": a branch may hold a `]`.
    let stdout = String::from_utf8_lossy(&commit.stdout);
    let sha = stdout
        .lines()
        .find(|line| line.starts_with('['))
        .and_then(|line| line.split("] ").next())
        .and_then(|header| header.split_whitespace().last());
    match sha {
        Some(sha) => Ok(sha.to_string()),
        None => bail!("git commit printed no sha: {}", stdout.trim()),
    }
}

/// The `frank-vault.lock` file in the git dir, held across the add and the commit, so two
/// `frank vault commit` calls on one repo take turns. The file is created with `create_new` and this
/// process holds an exclusive flock on it until drop, so a live holder is never renamed away. Drop
/// removes the file only while it still holds this call's token. A file left by a dead process, older
/// than 60 seconds and with no flock holder, is removed so the next caller can create it.
struct VaultLock {
    path: PathBuf,
    token: String,
    file: File,
}

impl VaultLock {
    fn acquire(repo: &Path) -> Result<Self> {
        const WAIT: Duration = Duration::from_secs(30);
        const STALE: Duration = Duration::from_secs(60);
        const POLL: Duration = Duration::from_millis(25);
        let path = git_dir(repo)?.join("frank-vault.lock");
        let started = Instant::now();
        loop {
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    let token = unique_token();
                    if let Err(err) = write_token(&mut file, &token) {
                        let _ = fs::remove_file(&path);
                        return Err(err.into());
                    }
                    // The new file has no other holder, so this returns at once. The flock, not the
                    // directory entry, is what a peer sees as "live".
                    if let Err(err) = file.lock() {
                        let _ = fs::remove_file(&path);
                        return Err(err.into());
                    }
                    return Ok(Self { path, token, file });
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    // A holder that died without dropping its lock leaves the file behind.
                    if break_stale(&path, STALE)? {
                        continue;
                    }
                    if started.elapsed() >= WAIT {
                        bail!("timed out after 30s waiting for {}", path.display());
                    }
                    std::thread::sleep(POLL);
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
}

impl Drop for VaultLock {
    fn drop(&mut self) {
        // `file` is the flock. It must stay alive until this drop, then close after the unlink.
        if fs::read_to_string(&self.path).is_ok_and(|held| held == self.token) {
            let _ = fs::remove_file(&self.path);
        }
        let _held = &self.file;
    }
}

/// The git dir of the repo at `repo`: `.git` itself when it is a directory, else the path after
/// `gitdir:` on the first line of the `.git` file of a linked worktree (relative to `repo` unless
/// absolute).
fn git_dir(repo: &Path) -> Result<PathBuf> {
    let dot = repo.join(".git");
    if dot.is_dir() {
        return Ok(dot);
    }
    let text = fs::read_to_string(&dot)?;
    match text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("gitdir:"))
    {
        Some(path) => Ok(repo.join(path.trim())),
        None => bail!("{} is neither a git dir nor a gitdir file", dot.display()),
    }
}

/// A token unique to this call: `{pid}-{nanos}`.
fn unique_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    format!("{}-{nanos}", std::process::id())
}

fn write_token(file: &mut File, token: &str) -> std::io::Result<()> {
    file.write_all(token.as_bytes())?;
    file.sync_all()
}

/// `true` when `path` was removed and the caller should create it again. A live flock holder is
/// left alone. A flock we can take is removed only when the file is older than `stale`, so a file a
/// peer just created is not deleted out from under it. The file is never renamed.
fn break_stale(path: &Path, stale: Duration) -> Result<bool> {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(err.into()),
    };
    match file.try_lock() {
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(err)) => Err(err.into()),
        Ok(()) => {
            let older = file
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > stale);
            if !older {
                let _ = file.unlock();
                return Ok(false);
            }
            // Unlink while this flock is held, so a peer cannot create_new until we drop `file`.
            let _ = fs::remove_file(path);
            Ok(true)
        }
    }
}

/// Runs `git -C repo --literal-pathspecs ARGS PATHS`. A peer holds `.git/index.lock` for milliseconds,
/// so that refusal is retried: the wait is the retry. The bound keeps a stale lock a failure, and the
/// last attempt's output, with git's own message, is returned.
fn git_output(
    repo: &std::path::Path,
    args: &[&str],
    paths: &[PathBuf],
) -> std::io::Result<std::process::Output> {
    const ATTEMPTS: u32 = 10;
    const RETRY_MS: u64 = 25;
    let mut attempt = 1;
    loop {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .arg("--literal-pathspecs")
            .args(args)
            .args(paths)
            .output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        let locked = stderr.contains("index.lock") && stderr.contains("File exists");
        if !locked || attempt == ATTEMPTS {
            return Ok(output);
        }
        attempt += 1;
        std::thread::sleep(std::time::Duration::from_millis(RETRY_MS));
    }
}
