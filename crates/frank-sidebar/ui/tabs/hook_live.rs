//! Live Hooks tab source: the extension hook rows the chat publishes.
//!
//! The chat publishes one [`HookRow`] per extension hook it declares, through
//! [`publish`], before each paint. The tab holds no hook files, no audit log,
//! and no environment reads: a hook that never dispatched is a row with zero
//! counts, and a refusal is a row whose last run was refused.
//!
//! Rendering never reads the rows directly. [`snapshot`] serves the background
//! cache and spawns the refresher thread once.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock};
use std::thread;
use std::time::Duration;

/// One hook row as the chat publishes it: what the hook is, what it matches, how often it ran and was
/// refused, and whether its last run was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookRow {
    /// The hook's name.
    pub name: String,
    /// The event's wire name (`"PreToolUse"`), which picks the Pre/Post group and the Guards line.
    pub event: &'static str,
    /// What the hook matches, as the extension declares it.
    pub matcher: String,
    /// Matched runs that called the hook.
    pub fired: u64,
    /// Runs the hook refused.
    pub denied: u64,
    /// `Some` when the last run was refused: the refusal's reason, `Some("")` when it gave none.
    /// `None` when the last run was not refused.
    pub refusal: Option<String>,
}

#[derive(Clone, Debug)]
pub struct HookInfo {
    pub group: &'static str,
    pub name: String,
    /// The published rows carry no file path, so this stays empty.
    pub path: PathBuf,
    pub enabled: bool,
    pub description: String,
    pub fired: usize,
    pub refused: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Refusal {
    /// The tally records no wall clock; left empty until the tally seam gains
    /// timestamps.
    pub time: String,
    /// The tally aggregates across loops without agent attribution.
    pub agent: String,
    pub reason: String,
    pub hook: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct HookLive {
    pub hooks: Vec<HookInfo>,
    pub refusals: Vec<Refusal>,
    pub reason: String,
    /// True once the published rows were folded in; `build` always completes.
    pub loaded: bool,
}

static CACHE: OnceLock<RwLock<HookLive>> = OnceLock::new();
static REFRESHER: OnceLock<()> = OnceLock::new();
const REFRESH: Duration = Duration::from_secs(5);
/// The rows the chat last published, in the order it published them.
static ROWS: Mutex<Vec<HookRow>> = Mutex::new(Vec::new());

/// Replace the rows the Hooks tab and the Invocations block read.
pub fn publish(rows: Vec<HookRow>) {
    *rows_lock() = rows;
}

/// The rows last published, in publish order.
pub fn rows() -> Vec<HookRow> {
    rows_lock().clone()
}

fn rows_lock() -> MutexGuard<'static, Vec<HookRow>> {
    ROWS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Return the most recently collected view of the published rows from the background
/// cache. Rendering never reads the rows directly: the first call fills the
/// cache and spawns the refresher thread; later calls only clone.
pub fn snapshot() -> HookLive {
    REFRESHER.get_or_init(spawn_refresher);
    let cache = CACHE.get_or_init(|| RwLock::new(load()));
    cache.read().expect("hook cache lock").clone()
}

fn spawn_refresher() {
    thread::spawn(|| loop {
        if !crate::ui::tab_gate::is_visible("Hooks") {
            crate::ui::tab_gate::wait_visible("Hooks");
        }
        let live = load();
        match CACHE.get() {
            Some(cache) => *cache.write().expect("hook cache lock") = live,
            None => {
                let _ = CACHE.set(RwLock::new(live));
            }
        }
        thread::sleep(REFRESH);
    });
}

/// Fold the published rows into the tab view.
fn load() -> HookLive {
    build(rows())
}

fn build(rows: Vec<HookRow>) -> HookLive {
    let mut hooks: Vec<HookInfo> = rows
        .iter()
        .map(|row| {
            let group: &'static str = match row.event {
                "PreToolUse" => "pre",
                "PostToolUse" => "post",
                _ => "other",
            };
            HookInfo {
                group,
                name: row.name.clone(),
                path: PathBuf::new(),
                enabled: true,
                description: format!("{} · matcher {}", row.event, row.matcher),
                fired: usize::try_from(row.fired).unwrap_or(usize::MAX),
                refused: usize::try_from(row.denied).unwrap_or(usize::MAX),
            }
        })
        .collect();
    hooks.sort_by(|a, b| a.group.cmp(b.group).then(a.name.cmp(&b.name)));

    let refusals: Vec<Refusal> = rows
        .iter()
        .filter_map(|row| {
            row.refusal.as_ref().map(|reason| Refusal {
                time: String::new(),
                agent: String::new(),
                reason: reason.clone(),
                hook: Some(row.name.clone()),
            })
        })
        .collect();

    let reason = if hooks.is_empty() {
        "no hook entries registered on the Frank hook bus".into()
    } else if refusals.is_empty() {
        "no denials recorded on the bus yet".into()
    } else {
        String::new()
    };
    HookLive { hooks, refusals, reason, loaded: true }
}

