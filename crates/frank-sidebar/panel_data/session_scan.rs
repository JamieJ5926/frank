use std::collections::HashMap;
use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use super::session_bridge::{RowSource, SessionActivity, SessionRow};
use serde_json::Value;

/// Every disk session store directory that exists. `$FRANK_SESSIONS_DIR`
/// defaults do not run alongside it.
pub fn disk_roots() -> Vec<PathBuf> {
    // Same override semantics as session_paths::sessions_dir: set and
    // non-empty after trimming wins and supports `~` expansion; unset or
    // blank falls through to the default stores.
    if let Ok(raw) = std::env::var("FRANK_SESSIONS_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let dir = expand_tilde(trimmed);
            return if dir.is_dir() { vec![dir] } else { Vec::new() };
        }
    }
    let mut roots = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        // Real per-project stores: ~/.frank/projects/<key>/sessions.
        let projects = home.join(".frank/projects");
        if let Ok(entries) = fs::read_dir(&projects) {
            for project in entries.flatten() {
                let store = project.path().join("sessions");
                if store.is_dir() {
                    roots.push(store);
                }
            }
        }
        // Legacy flat store, kept as a compatibility source.
        let flat = home.join(".frank/sessions");
        if flat.is_dir() {
            roots.push(flat);
        }
        // Daemon journals live under $FRANK_DAEMON_DIR/daemon-<key>/sessions,
        // or ~/.frank/daemon/daemon-<key>/sessions when unset.
        let daemon = match std::env::var_os("FRANK_DAEMON_DIR") {
            Some(value) if !value.is_empty() => PathBuf::from(value),
            _ => home.join(".frank/daemon"),
        };
        if let Ok(entries) = fs::read_dir(daemon) {
            for namespace in entries.flatten() {
                if !namespace
                    .file_name()
                    .to_string_lossy()
                    .starts_with("daemon-")
                {
                    continue;
                }
                let store = namespace.path().join("sessions");
                if store.is_dir() {
                    roots.push(store);
                }
            }
        }
    }
    roots
}

/// `~` expansion mirroring `session_paths`'s `expand_tilde`: only a leading
/// `~/` or a bare `~` expands against `$HOME`.
fn expand_tilde(value: &str) -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| !home.as_os_str().is_empty());
    if let Some(rest) = value.strip_prefix("~/") {
        if let Some(home) = home {
            return home.join(rest);
        }
    } else if value == "~" && let Some(home) = home {
        return home;
    }
    PathBuf::from(value)
}

/// Journal rows cached by (path, mtime): a refresh re-reads only journals
/// whose mtime moved, the same mtime-keyed pattern as the shared
/// `RefreshCache` convention. Entries for vanished journals are evicted each
/// pass so the cache never grows with deleted sessions.
static JOURNAL_CACHE: OnceLock<Mutex<HashMap<PathBuf, (SystemTime, SessionRow)>>> = OnceLock::new();
type DirectoryListing = (SystemTime, Vec<(PathBuf, SystemTime)>);
static DIRECTORY_CACHE: OnceLock<Mutex<HashMap<PathBuf, DirectoryListing>>> = OnceLock::new();

/// Scan the newest 200 disk sessions; unchanged store directories are reused.
pub fn disk_rows(roots: &[PathBuf]) -> Vec<SessionRow> {
    const LIMIT: usize = 200;
    let mut files = Vec::new();
    for root in roots {
        let Ok(dir_mtime) = fs::metadata(root).and_then(|metadata| metadata.modified()) else {
            continue;
        };
        let cached_entries = DIRECTORY_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .ok()
            .and_then(|cache| {
                cache
                    .get(root)
                    .filter(|(cached_mtime, _)| *cached_mtime == dir_mtime)
                    .map(|(_, entries)| entries.clone())
            });
        let entries = match cached_entries {
            Some(entries) => entries,
            None => {
                let Ok(entries) = fs::read_dir(root) else {
                    continue;
                };
                let entries: Vec<_> = entries
                    .flatten()
                    .filter_map(|entry| {
                        let path = entry.path();
                        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                            return None;
                        }
                        let metadata = entry.metadata().ok()?;
                        Some((path, metadata.modified().ok()?))
                    })
                    .collect();
                if let Ok(mut cache) = DIRECTORY_CACHE
                    .get_or_init(|| Mutex::new(HashMap::new()))
                    .lock()
                {
                    cache.insert(root.clone(), (dir_mtime, entries.clone()));
                }
                entries
            }
        };
        let label = root
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .unwrap_or("disk")
            .to_owned();
        files.extend(
            entries
                .into_iter()
                .map(|(path, mtime)| (path, label.clone(), mtime)),
        );
    }
    // The directory cache lists journals; each journal's mtime is re-statted
    // before choosing the newest LIMIT, because an append changes the file's
    // mtime and not the directory's.
    for (path, _, mtime) in files.iter_mut() {
        if let Ok(fresh) = fs::metadata(&*path).and_then(|metadata| metadata.modified()) {
            *mtime = fresh;
        }
    }
    files.sort_by_key(|a| std::cmp::Reverse(a.2));
    files.truncate(LIMIT);
    files
        .into_iter()
        .map(|(path, label, mtime)| cached_disk_row(&path, &label, mtime))
        .collect()
}

/// One cached disk row: reuse the parse from the journal's last mtime.
fn cached_disk_row(path: &Path, label: &str, mtime: SystemTime) -> SessionRow {
    let cache = JOURNAL_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(cached) = cache.lock()
        && let Some((cached_mtime, row)) = cached.get(path)
        && *cached_mtime == mtime
    {
        return row.clone();
    }
    let row = disk_row(path, label, mtime);
    if let Ok(mut cached) = cache.lock() {
        cached.insert(path.to_path_buf(), (mtime, row.clone()));
    }
    row
}

/// Parse one Frank flat JSONL session file into a row. A file that fails to
/// open still yields a row: a session on disk must show up, with the fields
/// its readable records support. Unparseable lines are skipped, never fatal.
pub fn disk_row(path: &Path, project_dir: &str, mtime: SystemTime) -> SessionRow {
    let mut row = SessionRow {
        id: path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("unknown")
            .to_owned(),
        path: Some(path.to_path_buf()),
        project_dir: project_dir.to_owned(),
        repo_dir: String::new(),
        title: String::new(),
        model: String::new(),
        started: String::new(),
        mtime: Some(mtime),
        msg_count: 0,
        turn_count: 0,
        first_preview: String::new(),
        cost: None,
        tokens: None,
        outcome: None,
        duration: None,
        activity: SessionActivity::Quiet,
        source: RowSource::Disk,
    };
    let Ok(file) = fs::File::open(path) else {
        return row;
    };
    let reader = std::io::BufReader::new(file);
    let mut first_ts_ms: Option<u64> = None;
    let mut last_ts_ms: Option<u64> = None;
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let Ok(record) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let ts_ms = record.get("ts_ms").and_then(Value::as_u64);
        if first_ts_ms.is_none() {
            first_ts_ms = ts_ms;
        }
        if let Some(ts_ms) = ts_ms {
            last_ts_ms = Some(ts_ms);
        }
        let Some(kind) = record.get("kind") else {
            continue;
        };
        if let Some(text) = kind.get("User").and_then(Value::as_str) {
            if row.title.is_empty() {
                row.title = first_line(text);
                row.first_preview = row.title.clone();
            }
            row.msg_count += 1;
        } else if kind.as_str() == Some("AssistantDone") || kind.get("AssistantDone").is_some() {
            row.msg_count += 1;
        } else if let Some(done) = kind.get("TerminalDone") {
            row.turn_count += 1;
            if let Some(outcome) = done.get("outcome").and_then(Value::as_str) {
                row.outcome = Some(outcome.to_owned());
            }
        }
    }
    if let Some(first) = first_ts_ms {
        row.started = chrono::DateTime::<chrono::Local>::from(
            std::time::UNIX_EPOCH + Duration::from_millis(first),
        )
        .format("%Y-%m-%d %H:%M")
        .to_string();
    }
    if let (Some(first), Some(last)) = (first_ts_ms, last_ts_ms)
        && last > first
    {
        row.duration = Some(Duration::from_millis(last - first));
    }
    row
}

fn first_line(text: &str) -> String {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .chars()
        .take(120)
        .collect()
}
/// Merge disk and daemon rows into one newest-first listing.
///
/// Identity is the session id: a daemon row replaces the disk row with the
/// same id (the daemon is the live truth for sessions it owns), but fields
/// only the disk journal knows (its path, started stamp, duration, first
/// preview, recorded cost) carry over so Detail never loses the journal.
/// Zero-message sessions are kept. `mtime`-less rows sort last, newest first
/// otherwise.
pub fn merge_rows(mut disk: Vec<SessionRow>, mut daemon: Vec<SessionRow>) -> Vec<SessionRow> {
    for daemon_row in daemon.iter_mut() {
        let Some(position) = disk.iter().position(|row| row.id == daemon_row.id) else {
            continue;
        };
        let disk_row = disk.remove(position);
        if daemon_row.path.is_none() {
            daemon_row.path = disk_row.path;
        }
        if daemon_row.title.is_empty() {
            daemon_row.title = disk_row.title;
        }
        if daemon_row.first_preview.is_empty() {
            daemon_row.first_preview = disk_row.first_preview;
        }
        if daemon_row.started.is_empty() {
            daemon_row.started = disk_row.started;
        }
        if daemon_row.duration.is_none() {
            daemon_row.duration = disk_row.duration;
        }
        if daemon_row.cost.is_none() {
            daemon_row.cost = disk_row.cost;
        }
    }
    let mut rows = daemon;
    // Disk stores can carry the same session id twice (legacy flat store and
    // a project store both holding one journal). Keep the first occurrence:
    // one row per id, disk-vs-disk as well as disk-vs-daemon.
    let mut seen: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
    disk.retain(|row| {
        if seen.contains(&row.id) {
            return false;
        }
        seen.push(row.id.clone());
        true
    });
    rows.extend(disk);
    rows.sort_by(|a, b| match (a.mtime, b.mtime) {
        (Some(a_time), Some(b_time)) => b_time.cmp(&a_time),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.id.cmp(&b.id),
    });
    rows
}
