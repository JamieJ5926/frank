use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, SystemTime};

use serde_json::Value;

pub use super::session_usage::{UsageDump, UsageRow, UsageSource, UsageSnapshot};

const REFRESH_INTERVAL: Duration = Duration::from_secs(5);

pub type UsageStore = Arc<RwLock<Arc<UsageSnapshot>>>;

/// The usage of the whole agent dir, as the metrics index records it. `seats` and `models` cover
/// the last 24 hours, and `failed` is the failed calls of those 24 hours. `failures` is the newest
/// failed calls of the last 7 days, newest first; readers filter it by `at_ms`. `trends` holds one
/// entry per range read so far, the last hour first; each entry's buckets are oldest first.
/// `recent` is the newest requests with no time bound, newest first. Cost is in nano-dollars.
///
/// `seats` is `None` when it has not been read yet. It may be up to five minutes older than the rest,
/// and older than that only until the reread that follows publishes the day again. The trends of the
/// longer ranges are read with the seats, so `trends` holds only the last hour until that read lands.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DayUsage {
    pub models: Vec<ModelSpend>,
    pub failed: u64,
    pub failures: Vec<FailedCall>,
    pub seats: Option<Vec<SeatSpend>>,
    pub trends: Vec<UsageTrends>,
    pub recent: Vec<RecentRequest>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelSpend {
    pub model: String,
    pub calls: u64,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub failed: u64,
    /// Paid-kind cost in dollars: money the user pays per use.
    pub paid_cost_nano_usd: f64,
    /// Account-kind calls priced at list price, in dollars. It is what those calls would cost, never added to `paid_cost_nano_usd`.
    pub list_cost_nano_usd: f64,
    /// Input + output + cache tokens of the account-kind calls.
    pub account_tokens: u64,
    /// The account use text (`cost_split::account_use_summary`); empty when no account-kind call.
    pub account_use: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FailedCall {
    pub at_ms: i64,
    pub model: String,
    pub account: Option<String>,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SeatSpend {
    pub seat: String,
    pub calls: u64,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cost_nano_usd: Option<i64>,
    pub failed: u64,
    /// Paid-kind cost in dollars: money the user pays per use.
    pub paid_cost_nano_usd: f64,
    /// Account-kind calls priced at list price, in dollars. It is never added to `paid_cost_nano_usd`.
    pub list_cost_nano_usd: f64,
    /// Input + output + cache tokens of the account-kind calls.
    pub account_tokens: u64,
    /// The account use text (`cost_split::account_use_summary`); empty when no account-kind call.
    pub account_use: String,
}

/// One range's trend. `span_ms` is the range it covers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageTrends {
    pub span_ms: i64,
    pub start_ms: i64,
    pub bucket_ms: i64,
    pub buckets: Vec<TrendBucket>,
}

/// `tokens` is input plus output of the calls that ended ok and `latency_ms` their mean latency,
/// `None` when no call ended ok in the bucket.
#[derive(Clone, Debug, PartialEq)]
pub struct TrendBucket {
    pub tokens: u64,
    pub latency_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecentRequest {
    pub at_ms: i64,
    pub model: String,
    pub account: Option<String>,
    pub seat: String,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub ttft_ms: Option<u64>,
    pub latency_ms: Option<u64>,
    pub tok_per_sec: Option<f64>,
    pub cost_nano_usd: Option<i64>,
    pub outcome: String,
    pub http_status: Option<i64>,
    /// The reason text of a call that did not end ok, `None` when it did.
    pub failure: Option<String>,
}

static DAY: RwLock<Option<Arc<DayUsage>>> = RwLock::new(None);

/// Replace the published day; `None` when it has not been read or there is no index.
pub fn publish_day(day: Option<DayUsage>) {
    if let Ok(mut current) = DAY.write() {
        *current = day.map(Arc::new);
    }
}

/// The last published day.
pub fn day() -> Option<Arc<DayUsage>> {
    DAY.read().ok().and_then(|day| day.clone())
}

struct Visibility {
    visible: bool,
    generation: u64,
}

struct VisibilityGate {
    state: Mutex<Visibility>,
    changed: Condvar,
}

impl VisibilityGate {
    const fn new(visible: bool) -> Self {
        Self {
            state: Mutex::new(Visibility { visible, generation: 0 }),
            changed: Condvar::new(),
        }
    }

    fn set_visible(&self, visible: bool) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.visible != visible {
            state.visible = visible;
            state.generation = state.generation.wrapping_add(1);
            self.changed.notify_all();
        }
    }

    fn wait_until_visible(&self) -> u64 {
        let Ok(mut state) = self.state.lock() else {
            return 0;
        };
        while !state.visible {
            let Ok(next) = self.changed.wait(state) else {
                return 0;
            };
            state = next;
        }
        state.generation
    }

    fn wait_for_refresh(&self, generation: u64) {
        if let Ok(state) = self.state.lock() {
            let _ = self.changed.wait_timeout_while(
                state,
                REFRESH_INTERVAL,
                |state| state.visible && state.generation == generation,
            );
        }
    }
}

static VISIBILITY: VisibilityGate = VisibilityGate::new(true);

/// Set whether the shared usage loader should fetch data.
///
/// The default is visible so standalone pane processes retain their prior behavior.
pub fn set_visible(visible: bool) {
    VISIBILITY.set_visible(visible);
}

/// Start the process-wide usage loader and its five-second refresh loop.
pub fn start(db_override: Option<PathBuf>) -> UsageStore {
    static STORE: OnceLock<UsageStore> = OnceLock::new();
    STORE
        .get_or_init(|| {
            let store = Arc::new(RwLock::new(Arc::new(UsageSnapshot::default())));
            let background = Arc::clone(&store);
            thread::spawn(move || {
                let mut staged_mtime: Option<SystemTime> = None;
                let mut staged_bytes: Option<Vec<u8>> = None;
                loop {
                    let generation = VISIBILITY.wait_until_visible();
                    refresh(&background, db_override.as_deref(), &mut staged_mtime, &mut staged_bytes);
                    VISIBILITY.wait_for_refresh(generation);
                }
            });
            store
        })
        .clone()
}

/// Read the current last-good snapshot without invoking the utility.
pub fn snapshot(store: &UsageStore) -> Arc<UsageSnapshot> {
    store
        .read()
        .map(|value| Arc::clone(&value))
        .unwrap_or_else(|_| Arc::new(UsageSnapshot::default()))
}

fn refresh(
    store: &UsageStore,
    db_override: Option<&std::path::Path>,
    staged_mtime: &mut Option<SystemTime>,
    staged_bytes: &mut Option<Vec<u8>>,
){
    if let Some(mut fresh) = fetch(db_override, staged_mtime, staged_bytes) {
        fresh.loaded = true;
        if let Ok(mut current) = store.write() {
            if fresh.error.is_none() {
                *current = Arc::new(fresh);
            } else {
                let mut last_good = (**current).clone();
                last_good.error = fresh.error;
                // Fetch completed: show the error, not the loading line; last-good data is kept.
                last_good.loaded = true;
                *current = Arc::new(last_good);
            }
        }
    } else if let Ok(mut current) = store.write()
        && current.source == UsageSource::StagedFile
        && current.error.is_some()
    {
        let mut recovered = (**current).clone();
        recovered.error = None;
        *current = Arc::new(recovered);
    }
}

fn fetch(
    db_override: Option<&std::path::Path>,
    staged_mtime: &mut Option<SystemTime>,
    staged_bytes: &mut Option<Vec<u8>>,
) -> Option<UsageSnapshot> {
    let binary = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".local")
        .join("bin")
        .join("frank-usage-dump");
    if let Some(path) = std::env::var_os("FRANK_USAGE_JSON").map(PathBuf::from) {
        let modified = match std::fs::metadata(&path).and_then(|metadata| metadata.modified()) {
            Ok(modified) => modified,
            Err(error) => {
                return Some(UsageSnapshot {
                    source: UsageSource::StagedFile,
                    loaded: true,
                    ..failed(binary, format!("could not inspect staged usage JSON {}: {error}", path.display()))
                });
            }
        };
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Some(UsageSnapshot {
                    source: UsageSource::StagedFile,
                    loaded: true,
                    ..failed(binary, format!("could not read staged usage JSON {}: {error}", path.display()))
                });
            }
        };
        if staged_mtime.as_ref() == Some(&modified) && staged_bytes.as_ref() == Some(&bytes) {
            return None;
        }
        let mut dump = match serde_json::from_slice::<UsageDump>(&bytes) {
            Ok(dump) => dump,
            Err(error) => {
                return Some(UsageSnapshot {
                    source: UsageSource::StagedFile,
                    loaded: true,
                    ..failed(binary, format!("invalid staged usage JSON: {error}"))
                });
            }
        };
        mark_missing_usage_values(&mut dump);
        if dump.requests.is_empty() {
            return Some(UsageSnapshot {
                source: UsageSource::StagedFile,
                loaded: true,
                ..failed(binary, format!("staged usage JSON {} contains no usage rows", path.display()))
            });
        }
        let request_count = dump.requests.len();
        let snapshot = UsageSnapshot {
            dump,
            source: UsageSource::StagedFile,
            source_mtime: Some(format_date(modified)),
            request_count,
            binary_path: binary,
            error: None,
            loaded: true,
        };
        *staged_mtime = Some(modified);
        *staged_bytes = Some(bytes);
        return Some(snapshot);
    }
    *staged_mtime = None;
    *staged_bytes = None;
    if let Some(path) = db_override {
        return fetch_dump(binary, path);
    }
    Some(failed(binary, "no usage records: no chat has published this panel's request rows".to_owned()))
}

fn fetch_dump(binary: PathBuf, db_override: &std::path::Path) -> Option<UsageSnapshot> {
    let mut command = std::process::Command::new(&binary);
    command.arg("--json");
    command.arg("--since").arg(since_timestamp());
    command.arg("--db").arg(db_override);
    let output = match command.output() {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Some(failed(binary.clone(), format!("usage dump binary not found: {}", binary.display())));
        }
        Err(error) => return Some(failed(binary.clone(), format!("could not run {}: {error}", binary.display()))),
    };
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let message = if detail.is_empty() {
            format!("{} exited with {}", binary.display(), output.status)
        } else {
            format!("{} exited with {}: {detail}", binary.display(), output.status)
        };
        return Some(failed(binary, message));
    }
    let mut dump = match serde_json::from_slice::<UsageDump>(&output.stdout) {
        Ok(dump) => dump,
        Err(error) => return Some(failed(binary, format!("invalid usage dump JSON: {error}"))),
    };
    if let Some(db) = dump.db.as_deref()
        && !PathBuf::from(db).exists()
    {
        return Some(failed(binary, format!("usage database does not exist: {db}")));
    }
    let source_path = dump.db.as_deref().map(PathBuf::from).unwrap_or_else(|| db_override.to_path_buf());
    let source_mtime = std::fs::metadata(source_path)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .map(format_date);
    if dump.requests.is_empty() {
        return Some(failed(binary, format!("usage dump returned no rows for {}", db_override.display())));
    }
    mark_missing_usage_values(&mut dump);
    let request_count = dump.requests.len();
    Some(UsageSnapshot {
        dump,
        source: UsageSource::Dump,
        source_mtime,
        request_count,
        binary_path: binary,
        error: None,
        loaded: true,
    })
}

fn mark_missing_usage_values(dump: &mut UsageDump) {
    for row in dump.requests.iter_mut().chain(dump.hours.iter_mut()) {
        for field in ["model", "input_tokens", "output_tokens", "cost_usd"] {
            let absent = row.fields.get(field).is_none_or(Value::is_null);
            if absent && !row.missing.iter().any(|missing| missing == field) {
                row.missing.push(field.to_owned());
            }
        }
    }
}

fn format_date(modified: SystemTime) -> String {
    let days = modified
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
        / 86_400;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

fn since_timestamp() -> String {
    if let Ok(since) = std::env::var("FRANK_USAGE_SINCE") {
        return since;
    }
    let since = SystemTime::now()
        .checked_sub(Duration::from_secs(24 * 60 * 60))
        .unwrap_or(std::time::UNIX_EPOCH)
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = since.as_secs();
    let days = (seconds / 86_400) as i64;
    let seconds_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", seconds_of_day / 3_600, (seconds_of_day % 3_600) / 60, seconds_of_day % 60)
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), month, day)
}

fn failed(binary_path: PathBuf, error: String) -> UsageSnapshot {
    UsageSnapshot { binary_path, error: Some(error), ..UsageSnapshot::default() }
}

