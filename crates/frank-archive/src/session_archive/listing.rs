//! The directory listings a session-archive walk reuses between passes. A listing is kept with the
//! mtime it was read at, and reused while the directory's mtime is unchanged.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use super::Report;

/// One entry of a directory listing: its path, its file type, and whether its name is a transcript
/// (`.jsonl` or `.jsonl.zst`, except the child ledger `agents.jsonl`).
pub(super) struct Listed {
    pub(super) path: PathBuf,
    pub(super) kind: fs::FileType,
    pub(super) jsonl: bool,
}

/// Each directory's listing as `listing` last read it, with the mtime it was read at. Adding, removing
/// or renaming an entry moves the directory's mtime, so an unchanged mtime means the same entries.
type Generation = HashMap<PathBuf, (SystemTime, Arc<[Listed]>)>;

/// The listings of the current pass and of the pass before it. `end_pass` drops the one before, so a
/// directory no pass has touched for two passes stops being kept.
#[derive(Default)]
struct Listings {
    current: Generation,
    previous: Generation,
}

fn listings() -> &'static Mutex<Listings> {
    static LISTINGS: OnceLock<Mutex<Listings>> = OnceLock::new();
    LISTINGS.get_or_init(|| Mutex::new(Listings::default()))
}

/// Ends a pass: the listings it kept stay for one more pass, and the ones before that are dropped.
pub(super) fn end_pass() {
    let mut cache = listings()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    cache.previous = std::mem::take(&mut cache.current);
}

/// The entries of `dir`: the kept listing while the directory's mtime is the one it was read at, else a
/// fresh read that is kept when it is settled. `None` when `dir` cannot be read; the report notes it.
pub(super) fn listing(dir: &Path, report: &mut Report) -> Option<Arc<[Listed]>> {
    let read_at = SystemTime::now();
    let mtime = fs::metadata(dir).and_then(|meta| meta.modified()).ok();
    if let Some(mtime) = mtime {
        let mut cache = listings()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !cache.current.contains_key(dir)
            && let Some(entry) = cache.previous.remove(dir)
        {
            cache.current.insert(dir.to_path_buf(), entry);
        }
        if let Some((kept, entries)) = cache.current.get(dir)
            && *kept == mtime
        {
            return Some(Arc::clone(entries));
        }
    }
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(error) => {
            report.warnings.push(format!("{}: {error}", dir.display()));
            report.skipped.unreadable_dir.note(dir);
            return None;
        }
    };
    let entries: Arc<[Listed]> = read
        .flatten()
        .filter_map(|entry| {
            let kind = entry.file_type().ok()?;
            let path = entry.path();
            let jsonl = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    frank_session::session::store_caps::is_transcript(name)
                        && name != crate::child_ledger::FILE_NAME
                });
            Some(Listed { path, kind, jsonl })
        })
        .collect();
    // A listing is kept only when the directory's mtime is strictly older than the clock read before
    // the listing: a change later in that same timestamp tick would leave the mtime unchanged.
    if let Some(mtime) = mtime
        && read_at
            .duration_since(mtime)
            .is_ok_and(|age| !age.is_zero())
    {
        listings()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .current
            .insert(dir.to_path_buf(), (mtime, Arc::clone(&entries)));
    }
    Some(entries)
}
