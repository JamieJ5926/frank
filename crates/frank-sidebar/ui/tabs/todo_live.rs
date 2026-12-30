use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

use crate::session_paths::session_key;

const FS_SESSION: &str = "fs";

#[derive(Clone, Debug)]
pub struct Item {
    pub text: String,
    pub status: String,
    pub reason: Option<String>,
    pub started_at: Option<String>,
    pub blocked_since: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Phase {
    pub name: String,
    pub items: Vec<Item>,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub source: Option<PathBuf>,
    pub phases: Vec<Phase>,
    pub reason: String,
}

static CACHE: OnceLock<RwLock<TodoCache>> = OnceLock::new();
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Cache keyed by session id. `publish` replaces the single `FS_SESSION` entry
/// the chat hands over.
#[derive(Clone, Debug, Default)]
struct TodoCache {
    sessions: Vec<(String, Vec<Phase>)>,
    reason: String,
}

pub fn warm() {
    CACHE.get_or_init(|| RwLock::new(TodoCache { reason: "Loading todos...".to_owned(), ..TodoCache::default() }));
}

/// Replaces the cache with the phases the host built for this paint. A host whose daemon serves
/// no `todo_snapshots` op hands its own list over here instead of the removed poll reading it.
pub fn publish(phases: Vec<Phase>, reason: String) {
    warm();
    let Some(cache) = CACHE.get() else { return };
    if let Ok(mut guard) = cache.write() {
        let next_sessions = if phases.is_empty() { Vec::new() } else { vec![(FS_SESSION.to_owned(), phases)] };
        if same_sessions(&guard.sessions, &next_sessions) && reason == guard.reason {
            return;
        }
        guard.sessions = next_sessions;
        guard.reason = reason;
        GENERATION.fetch_add(1, Ordering::Release);
    }
}

fn same_items(left: &[Item], right: &[Item]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(a, b)| {
            a.text == b.text && a.status == b.status && a.reason == b.reason && a.started_at == b.started_at && a.blocked_since == b.blocked_since
        })
}

fn same_sessions(left: &[(String, Vec<Phase>)], right: &[(String, Vec<Phase>)]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|((left_id, left_phases), (right_id, right_phases))| {
            left_id == right_id
                && left_phases.len() == right_phases.len()
                && left_phases.iter().zip(right_phases).all(|(a, b)| a.name == b.name && same_items(&a.items, &b.items))
        })
}

/// Count of publishes that changed the todo snapshot. The tick compares this to repaint only on change.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

pub fn snapshot() -> Snapshot {
    warm();
    let cache = CACHE.get().expect("todo cache warmed").read()
        .map(|value| value.clone())
        .unwrap_or_else(|_| TodoCache { reason: "todo data unavailable: cache lock is poisoned".to_owned(), ..TodoCache::default() });
    let active_sessions = active_sessions(cache.sessions, active_root_id().as_deref());
    Snapshot { source: None, phases: fold_sessions(&active_sessions), reason: cache.reason }
}

/// Keep the filesystem override's `fs` entry, plus each daemon session whose
/// journal key is the active root's journal stem.
fn active_sessions(sessions: Vec<(String, Vec<Phase>)>, active: Option<&str>) -> Vec<(String, Vec<Phase>)> {
    sessions.into_iter()
        .filter(|(session_id, _)| {
            session_id == FS_SESSION
                || active.is_some_and(|stem| session_key(session_id).is_ok_and(|key| key == stem))
        })
        .collect()
}

/// The active root's session id: the stem of its shown journal.
fn active_root_id() -> Option<String> {
    crate::ui::tabs::session_source::shown_journal()
        .and_then(|path| path.file_stem().map(|stem| stem.to_string_lossy().into_owned()))
}

/// Fold cached per-session phases into one render model. Every phase label
/// carries its session id so two sessions that both carry a "Build" phase (or
/// the same task text) each keep visible, distinct rows.
pub(crate) fn fold_sessions(sessions: &[(String, Vec<Phase>)]) -> Vec<Phase> {
    let mut merged: Vec<Phase> = Vec::new();
    for (session_id, phases) in sessions {
        for phase in phases {
            let name = if sessions.len() > 1 { format!("{} · {session_id}", phase.name) } else { phase.name.clone() };
            let target = phase_mut(&mut merged, name);
            for item in &phase.items {
                if !target.items.iter().any(|existing| existing.text == item.text) {
                    target.items.push(item.clone());
                }
            }
        }
    }
    merged
}

fn phase_mut(phases: &mut Vec<Phase>, name: String) -> &mut Phase {
    if let Some(index) = phases.iter().position(|phase| phase.name == name) { return &mut phases[index]; }
    phases.push(Phase { name, items: Vec::new() });
    phases.last_mut().expect("phase was just inserted")
}

