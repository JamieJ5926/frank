//! The seed staleness check: a seed text that differs from its copy at the build's commit prints one
//! warning on stderr before the seed copy is used.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock, PoisonError};

use crate::seed::TEXTS_DIR;

/// The seed texts this run has already compared, so each prints its warning once.
static SEED_CHECKED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

/// Each seed directory's snapshot of its texts, asked of git once per seed path per process. Its own lock, because
/// `SEED_CHECKED` is held while a text is compared, and that comparison reads the snapshot.
static SEED_TEXTS: OnceLock<Mutex<HashMap<PathBuf, SeedSnapshot>>> = OnceLock::new();

/// What git says about one seed's texts: `Ok(None)` outside every git worktree, `Ok(Some)` with the snapshot,
/// or `Err` with git's failure.
type SeedSnapshot = Result<Option<SeedTexts>, String>;

/// One seed's `TEXTS_DIR`, as git reports it against the build commit. Paths are relative to the seed.
struct SeedTexts {
    /// The paths present at the build commit.
    shipped: HashSet<String>,
    /// The paths whose working-tree content differs from the build commit.
    changed: HashSet<String>,
    /// The seed's short HEAD commit, asked of git the first time a changed text needs it.
    head: Option<String>,
}

/// Print one stderr line when the seed text `path` differs from its copy at the build's commit, or when
/// that comparison cannot be made. A seed outside every git worktree prints nothing. The seed text is still used either way.
/// Before a binary installs its build identity, the check is skipped and `path` stays unchecked.
pub(crate) fn warn_if_seed_stale(seed: &Path, name: &str, path: &Path) {
    let sha = frank_types::build_id().sha;
    if sha == frank_types::UNINSTALLED_SHA {
        return;
    }
    let sha = sha.strip_suffix("-dirty").unwrap_or(sha);
    let checked = SEED_CHECKED.get_or_init(Default::default);
    let mut checked = checked.lock().unwrap_or_else(PoisonError::into_inner);
    if !checked.insert(path.to_owned()) {
        return;
    }
    match seed_staleness(seed, name, sha) {
        Ok(None) => {}
        Ok(Some(seed_sha)) => eprintln!(
            "frank: warning: seed text {} differs from build {sha}; seed commit {seed_sha}. Using the seed copy.",
            path.display()
        ),
        Err(why) => eprintln!(
            "frank: warning: cannot compare seed text {} with build {sha} ({why}). Using the seed copy.",
            path.display()
        ),
    }
}

/// `Ok(None)` when the seed is outside every git worktree or its text equals the build commit's copy,
/// `Ok(Some(seed_sha))` when it differs and `seed_sha` is the seed's commit, `Err` when git cannot read either side.
fn seed_staleness(seed: &Path, name: &str, sha: &str) -> Result<Option<String>, String> {
    let texts = SEED_TEXTS.get_or_init(Default::default);
    let mut texts = texts.lock().unwrap_or_else(PoisonError::into_inner);
    let snapshot = texts
        .entry(seed.to_owned())
        .or_insert_with(|| snapshot_texts(seed, sha))
        .as_mut()
        .map_err(|why| why.clone())?;
    let Some(snapshot) = snapshot.as_mut() else {
        return Ok(None);
    };
    let rel = format!("{TEXTS_DIR}/{name}");
    if !snapshot.shipped.contains(&rel) {
        return Err(format!("{rel} is not in build {sha}"));
    }
    if !snapshot.changed.contains(&rel) {
        return Ok(None);
    }
    if snapshot.head.is_none() {
        snapshot.head = Some(
            String::from_utf8_lossy(&git(seed, &["rev-parse", "--short", "HEAD"])?)
                .trim()
                .to_owned(),
        );
    }
    Ok(snapshot.head.clone())
}

/// The snapshot of `seed`'s texts against the build commit `sha`: nothing outside every git worktree, else two
/// git commands, `ls-tree` for the paths at `sha` and `diff` for the paths whose content differs from it.
fn snapshot_texts(seed: &Path, sha: &str) -> SeedSnapshot {
    if !in_worktree(seed) {
        return Ok(None);
    }
    let shipped = git_paths(
        seed,
        &["ls-tree", "-r", "-z", "--name-only", sha, "--", TEXTS_DIR],
    )?;
    let changed = git_paths(
        seed,
        &[
            "diff",
            "-z",
            "--name-only",
            "--relative",
            "--no-renames",
            sha,
            "--",
            TEXTS_DIR,
        ],
    )?;
    Ok(Some(SeedTexts {
        shipped,
        changed,
        head: None,
    }))
}

/// Whether `seed` has a `.git` entry (file or directory) in itself or in a parent directory. A seed whose
/// path cannot be resolved counts as inside, so git is asked and reports the failure.
fn in_worktree(seed: &Path) -> bool {
    match fs::canonicalize(seed) {
        Ok(absolute) => absolute.ancestors().any(|dir| dir.join(".git").exists()),
        Err(_) => true,
    }
}

/// The stdout of `git -C seed <args>`, or git's stderr when it fails.
fn git(seed: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(seed)
        .args(args)
        .output()
        .map_err(|err| format!("git: {err}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

/// The NUL-separated paths `git -C seed <args>` prints, as a set.
fn git_paths(seed: &Path, args: &[&str]) -> Result<HashSet<String>, String> {
    Ok(git(seed, args)?
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
}
