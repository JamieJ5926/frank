//! Typed data source for the Sessions tab: a merged snapshot of Frank disk
//! session stores and the live daemon's `Sessions` report.
//! Sources (real Frank layout, `session_paths`):
//! - `$FRANK_SESSIONS_DIR` when set.
//! - `~/.frank/projects/<key>/sessions` per-project stores.
//! - The legacy flat `~/.frank/sessions`, kept as a compatibility source.
//! - The daemon's `Sessions` report over its unix socket, the same production
//!   path `frank ps` uses. Daemon rows are the live truth for sessions it owns.
//!
//! Disk session files are Frank flat JSONL records `{seq, kind, run_id}`
//! (a flat `Event` record of the old Frank session schema); OMP-format JSONLs are a different schema
//! and are not parsed here. Merging dedups by session id with daemon rows
//! winning, keeps zero-message sessions, and never invents values: absent
//! fields stay `None`/empty.

use std::collections::VecDeque;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::thread;
use std::time::Duration;

use crate::panel_data::session_bridge::{DaemonAvailability, RowSource, SessionActivity, SessionRow, SessionSnapshot};
pub use crate::panel_data::session_bridge::PanelAction;
const REFRESH_INTERVAL: Duration = Duration::from_secs(3);

static SNAPSHOT: OnceLock<RwLock<SessionSnapshot>> = OnceLock::new();
/// Set once a host claims the list: the snapshot is that host's, so the disk scan and daemon poll
/// below belong to old Frank's own stand-alone column and never run. A host claims before its first
/// paint, because the refresher never stops once started.
static HOST_FED: AtomicBool = AtomicBool::new(false);
static REFRESHER: OnceLock<()> = OnceLock::new();
static PANEL_ACTIONS: OnceLock<Mutex<VecDeque<PanelAction>>> = OnceLock::new();
static ACTIVE_ROOT_CONTEXT: OnceLock<RwLock<RootContext>> = OnceLock::new();

#[derive(Clone, Default, PartialEq, Eq)]
struct RootContext {
    journal: Option<std::path::PathBuf>,
}

fn active_root_context() -> &'static RwLock<RootContext> {
    ACTIVE_ROOT_CONTEXT.get_or_init(|| RwLock::new(RootContext::default()))
}

pub fn shown_journal() -> Option<std::path::PathBuf> {
    active_root_context().read().ok().and_then(|context| context.journal.clone())
}

/// Start the canonical cached refresher; rendering never triggers refresh work.
pub fn warm() {
    // A host that claimed the list owns the snapshot. This only stops the thread from starting, so
    // the host must claim before its first paint.
    if HOST_FED.load(Ordering::Acquire) {
        return;
    }
    REFRESHER.get_or_init(|| {
        thread::spawn(|| loop {
            crate::ui::tab_gate::wait_visible("Sessions");
            refresh();
            thread::sleep(REFRESH_INTERVAL);
        });
    });
}

/// Read the current cached snapshot without doing any I/O.
pub fn snapshot() -> SessionSnapshot {
    warm();
    SNAPSHOT
        .get_or_init(|| RwLock::new(SessionSnapshot::default()))
        .read()
        .map(|snapshot| snapshot.clone())
        .unwrap_or_default()
}

/// One refresh pass: rescan disk stores, poll the daemon, publish the merge.
fn refresh_if_visible<T>(visible: bool, load: impl FnOnce() -> T) -> Option<T> {
    visible.then(load)
}
fn refresh() {
    refresh_if_visible(crate::ui::tab_gate::is_visible("Sessions"), || {
        let disk = crate::panel_data::session_scan::disk_rows(
            &crate::panel_data::session_scan::disk_roots(),
        );
        let (daemon_rows, daemon) = match crate::panel_data::daemon_sessions::poll_sessions() {
            Ok(rows) => (rows, DaemonAvailability::Available),
            Err(_) => (Vec::new(), DaemonAvailability::Unavailable),
        };
        let mut rows = crate::panel_data::session_scan::merge_rows(disk, daemon_rows);
        if let Ok(path) = crate::root_sessions::RootRegistry::default_path()
            && let Ok(registry) = crate::root_sessions::RootRegistry::load(&path) {
                for spec in registry.specs() {
                    let Ok(journal) = crate::session_paths::session_path(
                        &crate::session_paths::sessions_dir(&spec.cwd),
                        spec.session_id.as_deref().unwrap_or(&spec.label),
                    ) else {
                        continue;
                    };
                    if rows.iter().any(|row| row.path.as_ref() == Some(&journal)) {
                        continue;
                    }
                    let mtime = fs::metadata(&journal)
                        .ok()
                        .and_then(|metadata| metadata.modified().ok());
                    rows.push(SessionRow {
                        id: spec
                            .session_id
                            .clone()
                            .unwrap_or_else(|| spec.label.clone()),
                        path: Some(journal),
                        project_dir: spec.cwd.display().to_string(),
                        repo_dir: String::new(),
                        title: spec.label.clone(),
                        model: spec.profile.clone(),
                        started: String::new(),
                        mtime,
                        msg_count: 0,
                        turn_count: 0,
                        first_preview: String::new(),
                        cost: None,
                        tokens: None,
                        outcome: None,
                        duration: None,
                        activity: SessionActivity::Quiet,
                        source: RowSource::Disk,
                    });
                }
            }
        publish(SessionSnapshot {
            rows,
            daemon,
            loaded: true,
            read_failed: false,
        });
    });
}
pub fn publish(next: SessionSnapshot) {
    if let Ok(mut cache) = SNAPSHOT
        .get_or_init(|| RwLock::new(SessionSnapshot::default()))
        .write()
    {
        *cache = next;
    }
}

/// Claim the session list for a host, so the disk scan and daemon poll never start. Call it before
/// the host's first paint: the refresher never stops once started.
pub fn claim_host() {
    HOST_FED.store(true, Ordering::Release);
}

/// Replace the cached snapshot with the rows a host published. The host owns the session list, so
/// this claims it too.
pub fn publish_host(next: SessionSnapshot) {
    claim_host();
    publish(next);
}

/// The oldest queued action; the chat drains it after each key the column takes.
pub fn take_panel_action() -> Option<PanelAction> {
    PANEL_ACTIONS.get_or_init(|| Mutex::new(VecDeque::new()))
        .lock().unwrap_or_else(|poisoned| poisoned.into_inner()).pop_front()
}
pub fn enqueue_panel_action(action: PanelAction) {
    PANEL_ACTIONS.get_or_init(|| Mutex::new(VecDeque::new()))
        .lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push_back(action);
}
