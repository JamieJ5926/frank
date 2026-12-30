//! Child session navigation: the list of children the chat can open read-only, and the moves over
//! it (`/child`, `app.chat.childList`, `app.chat.childNext`, `app.chat.childPrev`,
//! `app.chat.childBack`). The list is rebuilt from the live roster on every move, so nothing on
//! `ChatState` holds a stale copy; the view itself stays the `ReadOnly` poll in `state.rs`. The
//! session files' headers come from a process-wide cache filled off the UI thread, so a move does
//! not read every file's header.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use frank_session::session::store::{read_header, transcript_paths};
use frank_session::session::SessionHeader;
use frank_panel_wire::{AgentInfo, LaneInfo};

/// One child the chat can open: its roster id, the name a list shows, the parent it hangs under,
/// the lane and seat it runs as, and the session file `open_read_only` draws.
pub struct ChildRef {
    pub id: String,
    pub label: String,
    pub parent: Option<String>,
    pub lane: Option<String>,
    pub seat: Option<String>,
    pub path: PathBuf,
}

/// One `/child` request or one key press over the child list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildOp {
    List,
    Next,
    Prev,
    Back,
    Open(String),
}

/// A transcript's length and modification time: the header is reread when either changes. A header
/// can be rewritten in place by a pi migration (`store/parse.rs`) or a truncate that adjusts
/// `inheritedEventCount` (`store.rs`), and both replace the file by rename, which also moves the
/// directory's modification time. That directory stamp keeps the steady-state read from statting
/// every file while still noticing a rewritten header.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
}

struct Cached {
    stamp: Stamp,
    header: Arc<SessionHeader>,
}

struct HeaderCache {
    dir: Option<PathBuf>,
    generation: u64,
    dir_modified: Option<SystemTime>,
    entries: HashMap<PathBuf, Cached>,
    filled: bool,
    in_flight: Option<u64>,
}

static HEADERS: LazyLock<Mutex<HeaderCache>> = LazyLock::new(|| {
    Mutex::new(HeaderCache {
        dir: None,
        generation: 0,
        dir_modified: None,
        entries: HashMap::new(),
        filled: false,
        in_flight: None,
    })
});

fn cache() -> std::sync::MutexGuard<'static, HeaderCache> {
    HEADERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn dir_modified(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).ok()?.modified().ok()
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(Stamp {
        len: meta.len(),
        modified: meta.modified().ok()?,
    })
}

fn read_cached(path: &Path) -> Option<(Stamp, Arc<SessionHeader>)> {
    let stamp = stamp(path)?;
    let header = read_header(path)?;
    Some((stamp, Arc::new(header)))
}

/// Fills the process-wide header cache for `dir` on a named std thread when that directory is not
/// already cached or being filled. A different directory replaces the cache.
pub(crate) fn warm(dir: &Path) {
    let token = {
        let mut guard = cache();
        if guard.dir.as_deref() == Some(dir)
            && (guard.filled || guard.in_flight == Some(guard.generation))
        {
            return;
        }
        if guard.dir.as_deref() != Some(dir) {
            guard.generation = guard.generation.wrapping_add(1);
            guard.dir = Some(dir.to_path_buf());
            guard.dir_modified = None;
            guard.entries.clear();
            guard.filled = false;
            guard.in_flight = None;
        }
        let token = guard.generation;
        guard.in_flight = Some(token);
        token
    };
    spawn_fill(dir.to_path_buf(), token);
}

fn spawn_fill(dir: PathBuf, token: u64) {
    let job = move || fill_headers(&dir, token);
    if std::thread::Builder::new()
        .name("child-nav-headers".to_owned())
        .spawn(job)
        .is_err()
    {
        let mut guard = cache();
        if guard.in_flight == Some(token) {
            guard.in_flight = None;
        }
    }
}

struct ClearInFlight {
    token: u64,
}

impl Drop for ClearInFlight {
    fn drop(&mut self) {
        let mut guard = cache();
        if guard.in_flight == Some(self.token) {
            guard.in_flight = None;
        }
    }
}

fn fill_headers(dir: &Path, token: u64) {
    let _clear = ClearInFlight { token };
    let modified = dir_modified(dir);
    let mut entries = HashMap::new();
    for path in transcript_paths(dir) {
        if let Some((stamp, header)) = read_cached(&path) {
            entries.insert(path, Cached { stamp, header });
        }
    }
    let mut guard = cache();
    if guard.generation == token && guard.dir.as_deref() == Some(dir) {
        guard.entries = entries;
        guard.dir_modified = modified;
        guard.filled = true;
    }
}

/// The headers of the transcripts in `dir`, most recently modified first. While the first fill
/// still runs, returns no file rows rather than block. Once warm it lists the directory's
/// transcript names, reads headers only for paths missing from the cache or whose length or
/// modification time changed, and drops paths that are gone. A file with no valid header yet is
/// not cached, so a later call sees it.
pub(crate) fn headers(dir: &Path) -> Vec<(PathBuf, Arc<SessionHeader>)> {
    let (token, cached_modified) = {
        let guard = cache();
        if guard.dir.as_deref() != Some(dir) || !guard.filled {
            drop(guard);
            warm(dir);
            return Vec::new();
        }
        (guard.generation, guard.dir_modified)
    };
    // Read the directory stamp before the names so a rewrite during this call is seen next time.
    let modified = dir_modified(dir);
    let paths = transcript_paths(dir);
    let present: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let check_all = modified.is_none() || cached_modified != modified;

    let stale: Vec<(PathBuf, Option<Stamp>)> = if check_all {
        let stamped: Vec<(PathBuf, Option<Stamp>)> = paths
            .iter()
            .map(|path| (path.clone(), stamp(path)))
            .collect();
        let guard = cache();
        if guard.generation != token || guard.dir.as_deref() != Some(dir) || !guard.filled {
            return Vec::new();
        }
        stamped
            .into_iter()
            .filter(|(path, stamp)| match stamp {
                Some(stamp) => guard
                    .entries
                    .get(path)
                    .is_none_or(|cached| cached.stamp != *stamp),
                None => guard.entries.contains_key(path),
            })
            .collect()
    } else {
        let missing: Vec<PathBuf> = {
            let guard = cache();
            if guard.generation != token || guard.dir.as_deref() != Some(dir) || !guard.filled {
                return Vec::new();
            }
            paths
                .iter()
                .filter(|path| !guard.entries.contains_key(*path))
                .cloned()
                .collect()
        };
        missing
            .into_iter()
            .map(|path| {
                let file_stamp = stamp(&path);
                (path, file_stamp)
            })
            .collect()
    };
    let gone: Vec<PathBuf> = {
        let guard = cache();
        if guard.generation != token || guard.dir.as_deref() != Some(dir) || !guard.filled {
            return Vec::new();
        }
        guard
            .entries
            .keys()
            .filter(|path| !present.contains(path.as_path()))
            .cloned()
            .collect()
    };
    let updates: Vec<(PathBuf, Option<(Stamp, Arc<SessionHeader>)>)> = stale
        .into_iter()
        .map(|(path, stamp)| {
            let update = stamp.and_then(|stamp| {
                read_header(&path).map(|header| (stamp, Arc::new(header)))
            });
            (path, update)
        })
        .collect();

    let mut guard = cache();
    if guard.generation == token && guard.dir.as_deref() == Some(dir) && guard.filled {
        for path in gone {
            guard.entries.remove(&path);
        }
        for (path, update) in updates {
            match update {
                Some((stamp, header)) => {
                    guard.entries.insert(path, Cached { stamp, header });
                }
                None => {
                    guard.entries.remove(&path);
                }
            }
        }
        guard.dir_modified = modified;
    }
    let mut rows: Vec<(PathBuf, SystemTime, Arc<SessionHeader>)> = guard
        .entries
        .iter()
        .map(|(path, cached)| {
            (
                path.clone(),
                cached.stamp.modified,
                Arc::clone(&cached.header),
            )
        })
        .collect();
    rows.sort_by(|(_, a, _), (_, b, _)| b.cmp(a));
    rows.into_iter()
        .map(|(path, _, header)| (path, header))
        .collect()
}

/// The child row a daemon lane is, or none while the lane has no transcript.
pub fn lane_row(lane: &LaneInfo) -> Option<ChildRef> {
    Some(ChildRef {
        id: lane.id.clone(),
        label: lane.label.clone().unwrap_or_else(|| lane.id.clone()),
        parent: lane.parent.clone(),
        lane: Some(lane.id.clone()),
        seat: (!lane.seat.is_empty()).then(|| lane.seat.clone()),
        path: lane.transcript.clone()?,
    })
}

/// The lane a task child's row opens. A `task` child's own id is its label, so the lane it runs on is `lane`.
pub fn agent_lane(agent: &AgentInfo) -> &str {
    agent.lane.as_deref().unwrap_or(&agent.id)
}

/// The children the chat can open, deduped by path and ordered by label then id, so `next` and
/// `prev` visit the same rows a list shows: the daemon's lanes (the document's and the roster's),
/// the document's `task` agents, and the session files in this session's directory whose
/// `parentSession` or `lane` names this session.
pub fn roster<'a>(
    session_id: Option<&str>,
    own_path: Option<&Path>,
    lanes: impl IntoIterator<Item = &'a LaneInfo>,
    agents: &[AgentInfo],
    session_dir: Option<&Path>,
) -> Vec<ChildRef> {
    let mut rows: Vec<ChildRef> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    for lane in lanes {
        if Some(lane.id.as_str()) == session_id {
            continue;
        }
        if let Some(row) = lane_row(lane) {
            push_new(&mut rows, &mut seen, row);
        }
    }
    for agent in agents {
        if Some(agent.id.as_str()) == session_id {
            continue;
        }
        if let Some(path) = &agent.transcript {
            push_new(
                &mut rows,
                &mut seen,
                ChildRef {
                    id: agent_lane(agent).to_owned(),
                    label: agent.label.clone().unwrap_or_else(|| agent.id.clone()),
                    parent: agent.parent.clone(),
                    lane: agent.lane.clone(),
                    seat: (!agent.role.is_empty()).then(|| agent.role.clone()),
                    path: path.clone(),
                },
            );
        }
    }
    if let (Some(id), Some(dir)) = (session_id, session_dir) {
        for (path, header) in headers(dir) {
            if Some(path.as_path()) == own_path {
                continue;
            }
            let child_of = header.parent_session.as_deref() == Some(id)
                || header
                    .lane
                    .as_deref()
                    .is_some_and(|lane| lane.starts_with(&format!("{id}#")));
            if child_of {
                push_new(
                    &mut rows,
                    &mut seen,
                    ChildRef {
                        id: header.id.clone(),
                        label: header.id.clone(),
                        parent: header.parent_session.clone(),
                        lane: header.lane.clone(),
                        seat: header
                            .child_composition
                            .as_ref()
                            .and_then(|composition| composition.seat.clone()),
                        path,
                    },
                );
            }
        }
    }
    rows.sort_by(|a, b| (&a.label, &a.id).cmp(&(&b.label, &b.id)));
    rows
}

/// Appends `row` unless its path is already listed, so a lane and the agent row naming it list once.
fn push_new(rows: &mut Vec<ChildRef>, seen: &mut Vec<PathBuf>, row: ChildRef) {
    if !seen.contains(&row.path) {
        seen.push(row.path.clone());
        rows.push(row);
    }
}

/// The child one `next` or `prev` step lands on. With no child open, `next` takes the first row
/// and `prev` the last; from a row in the list they walk one row and report at the ends.
pub fn step<'a>(
    rows: &'a [ChildRef],
    current: Option<&Path>,
    next: bool,
) -> Result<&'a ChildRef, String> {
    if rows.is_empty() {
        return Err("no children".to_owned());
    }
    let at = match current.and_then(|path| rows.iter().position(|row| row.path == path)) {
        None if next => 0,
        None => rows.len() - 1,
        Some(at) if next => at + 1,
        Some(0) => return Err("no previous child".to_owned()),
        Some(at) => at - 1,
    };
    rows.get(at).ok_or_else(|| "no next child".to_owned())
}

/// The listed child `current` hangs under, when the list carries it: the row whose id is
/// `current.parent`. A child of the chat itself has no listed parent, so back closes the view.
pub fn parent_of<'a>(rows: &'a [ChildRef], current: &ChildRef) -> Option<&'a ChildRef> {
    let parent = current.parent.as_deref()?;
    rows.iter().find(|row| row.id == parent)
}

/// The child a `/child open` query names: the row whose id matches exactly, else the one row
/// whose id or label starts with the query, case insensitive.
pub fn find<'a>(rows: &'a [ChildRef], query: &str) -> Result<&'a ChildRef, String> {
    if let Some(row) = rows.iter().find(|row| row.id == query) {
        return Ok(row);
    }
    let query = query.to_ascii_lowercase();
    let matches: Vec<&ChildRef> = rows
        .iter()
        .filter(|row| {
            row.id.to_ascii_lowercase().starts_with(&query)
                || row.label.to_ascii_lowercase().starts_with(&query)
        })
        .collect();
    match matches.as_slice() {
        [] => Err(format!("no child named {query}")),
        [only] => Ok(only),
        _ => Err(format!("more than one child matches {query}")),
    }
}

