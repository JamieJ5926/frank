//! Read-only access to the orchestration store used by the UI.

use std::env;
use std::fs;

use crate::ui::config;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

pub const DEFAULT_STORE: &str = ".omp/reviews/orchestrate/example-store";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unit {
    pub id: String,
    pub track: String,
    pub state: String,
    pub branch: String,
    pub pr: String,
    pub head_sha: String,
    pub brief_path: String,
    pub playbook: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InboxItem {
    pub ts: String,
    pub agent: String,
    pub unit: String,
    pub status: String,
    pub report_path: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Decision {
    pub ts: String,
    pub phase: String,
    pub decision: String,
    pub why: String,
    pub evidence: String,
    pub result: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutoLand {
    pub ts: String,
    pub unit: String,
    pub worktree: String,
    pub result: String,
    pub sha: String,
    pub log: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GateResult {
    pub ts: String,
    pub worktree: String,
    pub head: String,
    pub merged: String,
    pub host: String,
    pub exit: String,
    pub summary: String,
    pub log: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LandRequest {
    pub unit: String,
    pub worktree: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OrchStore {
    pub units: Vec<Unit>,
    pub inbox: Vec<InboxItem>,
    pub decisions: Vec<Decision>,
    pub land_requests: Vec<LandRequest>,
    pub auto_lands: Vec<AutoLand>,
    pub gate_results: Vec<GateResult>,
    pub errors: Vec<String>,
    pub board: crate::ui::tabs::units_sections::Board,
}

impl OrchStore {
    /// Return the latest orchestration snapshot without doing filesystem work on the caller.
    /// A background worker loads immediately and refreshes the snapshot every three seconds.
    pub fn cached() -> Self {
        Self::cached_snapshot().unwrap_or_default()
    }

    /// Return the latest snapshot, or `None` while the first background read is in progress.
    pub fn cached_snapshot() -> Option<Self> {
        start_refresher();
        CACHE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Load all orchestration data from an explicit store directory.
    pub fn read_from(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        let mut store = Self::default();
        store.units = read_tsv(
            root,
            "units.tsv",
            &[
                "id",
                "track",
                "state",
                "branch",
                "pr",
                "head_sha",
                "brief_path",
                "playbook",
            ],
            |v| Unit {
                id: v[0].to_owned(),
                track: v[1].to_owned(),
                state: v[2].to_owned(),
                branch: v[3].to_owned(),
                pr: v[4].to_owned(),
                head_sha: v[5].to_owned(),
                brief_path: v[6].to_owned(),
                playbook: v[7].to_owned(),
            },
            &mut store.errors,
        );
        store.inbox = read_tsv(
            root,
            "inbox.tsv",
            &["ts", "agent", "unit", "status", "report_path"],
            |v| InboxItem {
                ts: v[0].to_owned(),
                agent: v[1].to_owned(),
                unit: v[2].to_owned(),
                status: v[3].to_owned(),
                report_path: v[4].to_owned(),
            },
            &mut store.errors,
        );
        store.decisions = read_tsv(
            root,
            "decisions.tsv",
            &["ts", "phase", "decision", "why", "evidence", "result"],
            |v| Decision {
                ts: v[0].to_owned(),
                phase: v[1].to_owned(),
                decision: v[2].to_owned(),
                why: v[3].to_owned(),
                evidence: v[4].to_owned(),
                result: v[5].to_owned(),
            },
            &mut store.errors,
        );
        store.auto_lands = read_tsv(
            root,
            "auto-lands.tsv",
            &["ts", "unit", "worktree", "result", "sha", "log"],
            |v| AutoLand {
                ts: v[0].to_owned(),
                unit: v[1].to_owned(),
                worktree: v[2].to_owned(),
                result: v[3].to_owned(),
                sha: v[4].to_owned(),
                log: v[5].to_owned(),
            },
            &mut store.errors,
        );
        store.gate_results = read_tsv(
            root,
            "gate-results.tsv",
            &[
                "ts", "worktree", "head", "merged", "host", "exit", "summary", "log",
            ],
            |v| GateResult {
                ts: v[0].to_owned(),
                worktree: v[1].to_owned(),
                head: v[2].to_owned(),
                merged: v[3].to_owned(),
                host: v[4].to_owned(),
                exit: v[5].to_owned(),
                summary: v[6].to_owned(),
                log: v[7].to_owned(),
            },
            &mut store.errors,
        );
        store.land_requests = read_land_requests(root, &mut store.errors);
        store
    }
}

static CACHE: OnceLock<Mutex<Option<OrchStore>>> = OnceLock::new();
static REFRESHER: OnceLock<()> = OnceLock::new();

/// The tab labels the store refresher serves: the classic Agents, Units and Todos tabs and the
/// redesign's Agents and Work tabs.
const STORE_TABS: [&str; 4] = ["Agents", "Units", "Todos", "Work"];

/// Starts the background worker once. While a `STORE_TABS` tab is shown it re-reads the store
/// and takes the `ps` snapshot the Agents waits read (`units_source::refresh_snapshots`), so the UI
/// thread only reads what this left.
pub fn start_refresher() {
    REFRESHER.get_or_init(|| {
        std::thread::spawn(|| {
            loop {
                crate::ui::tab_gate::wait_any_visible(&STORE_TABS);
                let visible = STORE_TABS.iter().any(|tab| crate::ui::tab_gate::is_visible(tab));
                if visible {
                    crate::ui::tabs::units_source::refresh_snapshots();
                }
                if let Some(snapshot) = refresh_if_visible(visible, || {
                    let path = store_path();
                    let mut store = OrchStore::read_from(&path);
                    store.board =
                        crate::ui::tabs::units_sections::build_board(&path, SystemTime::now());
                    store
                }) {
                    if let Some(cache) = CACHE.get() {
                        *cache
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(snapshot);
                    }
                    std::thread::sleep(Duration::from_secs(3));
                }
            }
        });
    });
}

fn store_path() -> PathBuf {
    config::orch_store()
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = env::var_os("HOME").unwrap_or_else(|| ".".into());
            PathBuf::from(home).join(DEFAULT_STORE)
        })
}

fn read_tsv<T, F>(
    root: &Path,
    name: &str,
    required: &[&str],
    make: F,
    errors: &mut Vec<String>,
) -> Vec<T>
where
    F: Fn(&[&str]) -> T,
{
    let path = root.join(name);
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) => {
            errors.push(format!("{}: {error}", path.display()));
            return Vec::new();
        }
    };
    let mut lines = contents.lines();
    let Some(header_line) = lines.next() else {
        errors.push(format!("{}: missing header", path.display()));
        return Vec::new();
    };
    let headers: Vec<&str> = header_line.trim_end_matches('\r').split('\t').collect();
    let Some(columns) = required
        .iter()
        .map(|name| headers.iter().position(|h| h == name))
        .collect::<Option<Vec<_>>>()
    else {
        errors.push(format!(
            "{}: header missing one or more required columns ({})",
            path.display(),
            required.join(", ")
        ));
        return Vec::new();
    };
    let mut rows = Vec::new();
    for (offset, line) in lines.enumerate() {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.trim_end_matches('\r').split('\t').collect();
        if columns.iter().any(|&column| column >= fields.len()) {
            errors.push(format!(
                "{}:{}: row has fewer fields than its header",
                path.display(),
                offset + 2
            ));
            continue;
        }
        let values: Vec<&str> = columns.iter().map(|&column| fields[column]).collect();
        rows.push(make(&values));
    }
    rows
}

fn read_land_requests(root: &Path, errors: &mut Vec<String>) -> Vec<LandRequest> {
    let dir = root.join("land-requests");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) => {
            errors.push(format!("{}: {error}", dir.display()));
            return Vec::new();
        }
    };
    let mut requests = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                errors.push(format!("{}: {error}", dir.display()));
                continue;
            }
        };
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let worktree = match fs::read_to_string(&path) {
            Ok(contents) => contents.lines().next().unwrap_or_default().to_owned(),
            Err(error) => {
                errors.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        let Some(unit) = path.file_name().and_then(|name| name.to_str()) else {
            errors.push(format!("{}: non-UTF-8 request filename", path.display()));
            continue;
        };
        requests.push(LandRequest {
            unit: unit.to_owned(),
            worktree,
        });
    }
    requests.sort_by(|a, b| a.unit.cmp(&b.unit));
    requests
}
fn refresh_if_visible<T>(visible: bool, load: impl FnOnce() -> T) -> Option<T> {
    visible.then(load)
}

