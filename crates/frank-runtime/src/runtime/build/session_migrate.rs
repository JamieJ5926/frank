//! The one-time legacy session-file sweep `build` runs before it opens a session.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use super::super::*;

/// Session dirs this process already considered for the legacy sweep (at most once per dir).
static MIGRATED_DIRS: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// Whether `flags` discovers an existing session (fresh/in-memory opens name none).
fn needs_discovery(flags: &SessionFlags<'_>) -> bool {
    !flags.no_session
        && (flags.session.is_some()
            || flags.fork.is_some()
            || flags.session_id.is_some()
            || flags.continue_session
            || flags.claimed.is_some())
}

/// Whether `dir` holds a plain `.jsonl` not shaped like [`frank_session::session::is_session_file_name`]: the
/// filename-only signal the legacy sweep has anything to rename (discovery is header-driven, so skipping is safe).
fn has_legacy_named_session(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        if !name.to_string_lossy().ends_with(".jsonl") {
            return false;
        }
        if !entry
            .file_type()
            .is_ok_and(|kind| kind.is_file() || kind.is_symlink())
        {
            return false;
        }
        !name
            .to_str()
            .is_some_and(frank_session::session::is_session_file_name)
    })
}

fn migrated(dir: &Path) -> (Option<String>, Vec<PathBuf>) {
    let first = MIGRATED_DIRS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(dir.to_path_buf());
    if !first {
        return (None, Vec::new());
    }
    if !has_legacy_named_session(dir) {
        return (None, Vec::new());
    }
    match migrate_legacy_sessions(dir) {
        Ok(report) => (
            (!report.migrated.is_empty()).then(|| {
                format!(
                    "frank: renamed {} legacy session file(s) in {}",
                    report.migrated.len(),
                    dir.display()
                )
            }),
            report.migrated,
        ),
        Err(error) => (Some(format!("frank: warning: {error:#}")), Vec::new()),
    }
}

pub(super) fn maybe_migrate_legacy(
    dir: &Path,
    flags: &SessionFlags<'_>,
) -> (Option<String>, Vec<PathBuf>) {
    if needs_discovery(flags) {
        migrated(dir)
    } else {
        (None, Vec::new())
    }
}

pub(super) fn migration_pending(dir: &Path, flags: &SessionFlags<'_>) -> bool {
    needs_discovery(flags)
        && !MIGRATED_DIRS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(dir)
}

/// The source path `target` names, its canonical destination, and its header id (path + dest, never id alone).
pub(super) fn named_rename(
    target: &str,
    cwd: &Path,
    dir: &Path,
    named: bool,
) -> Option<(PathBuf, PathBuf, String)> {
    use frank_session::session::store::read_header;
    let path = (named || super::super::setup::names_session_file(target))
        .then(|| resolve_to_cwd(target, cwd).ok())
        .flatten()?;
    // Before any open: `read_header` on a FIFO would block, and the old sweep excluded non-regular files.
    if !std::fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let parent = path.parent()?;
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if canon(parent) != canon(dir) {
        return None;
    }
    let header = read_header(&path)?;
    let dest = dir.join(format!(
        "{}_{}.jsonl",
        header.timestamp.replace([':', '.'], "-"),
        header.id
    ));
    Some((path, dest, header.id))
}
