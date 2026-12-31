//! v2's usage window as old Frank's Usage tab reads it. The chat already aggregates its own journal
//! into `PanelState.usage`; this writes those `Call` records into the snapshot old Frank's rows, pie
//! and legend are drawn from.
//!
//! Old Frank filled that snapshot with `usage_db`'s own loader, which scans `~/.frank/projects` and
//! can shell out to `frank-usage-dump`. v2's chat reads its journal itself, so old Frank's loader is
//! switched off through its own `set_visible` switch and the snapshot is written into the store the
//! tab reads. Plan limits come from the metrics index (`account_quota_windows` joined to the newest
//! snapshot). The painter is unchanged. The proxy request tail stays old Frank's own reader.
//!
//! The same job publishes the last day's spend per model and newest failed calls of the whole agent
//! directory, read from the metrics index as `frank usage --since 1d` reads it. It also reads the
//! day's spend per seat, the last hour's token and latency buckets and the newest requests.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Local, SecondsFormat, Utc};
use frank_archive::metrics::failures::{self, HeldAccounts};
use frank_archive::metrics::forecast::{self, Outlook, Subject};
use frank_archive::metrics::quota::BalanceReading;
use frank_archive::metrics::recent::{RecentCall, RecentFailure, recent_calls, recent_failures};
use frank_archive::metrics::trends::Trends;
use frank_archive::metrics::{self, Filter, Group, GroupBy, Totals, cost_split};
use frank_daemon_control::daemon_spawn;
use frank_panel_wire::{
    DAY_MS, HOUR_MS, PanelState, ProviderBalance, RequestFailure, TOKEN_RANGES, TokenBucket,
    TokenRange, TokenTally, TokenUsage, UsageInfo, UsageRequest, day_label, hour_label,
    minute_label,
};
use frank_rpc::protocol::ForecastRow;
use frank_sidebar::usage_db::{
    self, DayUsage, FailedCall, ModelSpend, RecentRequest, SeatSpend, TrendBucket, UsageDump,
    UsageRow, UsageSnapshot, UsageTrends,
};
use serde_json::Value;

use super::super::Ui;

thread_local! {
    /// What this adapter last put in old Frank's store: the usage section it came from and the
    /// snapshot itself. The chat replaces its panel document on a tick, so an unchanged section
    /// with its snapshot still in the store skips the conversion.
    static PUBLISHED: RefCell<Option<Published>> = const { RefCell::new(None) };
}

struct Published {
    usage: Option<UsageInfo>,
    snapshot: Arc<UsageSnapshot>,
}

/// Old Frank's usage loader scans its own journal root and can shell out to `frank-usage-dump`. v2
/// supplies the snapshot, so the loader parks on old Frank's own visibility switch before it reads.
static LOADER_PARKED: LazyLock<()> = LazyLock::new(|| usage_db::set_visible(false));

/// v2's usage window is the one writer of old Frank's store, so the Usage, Models and Proxy tabs
/// all read this chat's own rows.
pub(super) fn publish(ui: &Ui<'_>) {
    publish_plan_limits(ui.agent_dir, ui.chat.panel_settings().usage_seat_hold_secs);
    publish_forecast(ui);
    if let Some(document) = ui.document.as_ref() {
        publish_tokens(document);
    }
    let usage = ui
        .document
        .as_ref()
        .and_then(|document| document.usage.as_ref());
    LazyLock::force(&LOADER_PARKED);
    let store = usage_db::start(None);
    PUBLISHED.with_borrow_mut(|published| {
        let unchanged = published.as_ref().is_some_and(|published| {
            published.usage.as_ref() == usage
                && store
                    .read()
                    .is_ok_and(|current| Arc::ptr_eq(&published.snapshot, &current))
        });
        if unchanged {
            return;
        }
        let snapshot = Arc::new(snapshot(usage));
        if let Ok(mut current) = store.write() {
            *current = Arc::clone(&snapshot);
        }
        *published = Some(Published {
            usage: usage.cloned(),
            snapshot,
        });
    });
}

/// Hands the daemon's token section to the sidebar's Usage tab. Absent when the daemon sent no
/// tokens (`panel.usageTokens` off), which clears the tab's Tokens block.
pub fn publish_tokens(state: &PanelState) {
    frank_sidebar::set_token_usage(state.token_usage.as_ref().map(token_view));
}

struct ForecastHeld {
    at: Instant,
    socket: PathBuf,
    rows: Option<Vec<frank_sidebar::ForecastLine>>,
}

static FORECAST_HELD: Mutex<Option<ForecastHeld>> = Mutex::new(None);
static FORECAST_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// The shortest gap between off-thread probes (the forecast probe and the plan-limit read): even a
/// shorter panel sample never starts either more often than this.
const PROBE_FLOOR_MS: u64 = 15_000;

/// Publishes the daemon's lane and tree forecast rows and refreshes them off the paint path at
/// most once per panel sample.
fn publish_forecast(ui: &Ui<'_>) {
    let socket = ui.daemon.socket();
    let (rows, refresh) = {
        let slot = FORECAST_HELD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match slot.as_ref() {
            Some(held) if held.socket == socket => (
                held.rows.clone(),
                held.at.elapsed() >= ui.sample.max(Duration::from_millis(PROBE_FLOOR_MS)),
            ),
            _ => (None, true),
        }
    };
    frank_sidebar::set_forecast_rows(rows);
    if refresh
        && FORECAST_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        start_forecast_probe(socket);
    }
}

fn start_forecast_probe(socket: PathBuf) {
    let job = move || forecast_probe(socket);
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        drop(runtime.spawn_blocking(job));
        return;
    }
    if std::thread::Builder::new()
        .name("panel-forecast-probe".to_owned())
        .spawn(job)
        .is_err()
    {
        FORECAST_IN_FLIGHT.store(false, Ordering::Release);
    }
}

struct ClearForecastInFlight;
impl Drop for ClearForecastInFlight {
    fn drop(&mut self) {
        FORECAST_IN_FLIGHT.store(false, Ordering::Release);
    }
}

fn forecast_probe(socket: PathBuf) {
    let _clear = ClearForecastInFlight;
    let rows = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .and_then(|runtime| runtime.block_on(daemon_spawn::probe(&socket)))
        .map(|status| forecast_lines(&status.forecast, Utc::now().timestamp_millis()));
    frank_sidebar::set_forecast_rows(rows.clone());
    *FORECAST_HELD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(ForecastHeld {
        at: Instant::now(),
        socket,
        rows,
    });
}

fn forecast_lines(rows: &[ForecastRow], now_ms: i64) -> Vec<frank_sidebar::ForecastLine> {
    rows.iter()
        .filter_map(|row| forecast_line(row, now_ms))
        .collect()
}

fn forecast_line(row: &ForecastRow, now_ms: i64) -> Option<frank_sidebar::ForecastLine> {
    let subject = match row.kind.as_str() {
        "lane" => Subject::Lane { id: row.id.clone() },
        "tree" => Subject::Tree {
            root: row.id.clone(),
        },
        _ => return None,
    };
    let usd = |micros: u64| micros as f64 / 1_000_000.0;
    let rate = usd(row.rate_usd_micros_per_hour);
    let per_hour = (row.rate_usd_micros_per_hour > 0).then_some(rate);
    let mut estimate = forecast::cap_forecast(
        subject,
        usd(row.cap_usd_micros),
        usd(row.spent_usd_micros),
        per_hour,
        now_ms,
    );
    if let Some(secs) = row.runs_out_secs {
        estimate.runs_out_ms = Some(
            now_ms.saturating_add(i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX)),
        );
    }
    let runs_out = runs_out_text(estimate.outlook, estimate.runs_out_ms);
    Some(frank_sidebar::ForecastLine {
        kind: row.kind.clone(),
        id: row.id.clone(),
        spent_usd: usd(row.spent_usd_micros),
        cap_usd: usd(row.cap_usd_micros),
        rate_usd_per_hour: rate,
        runs_out,
    })
}

/// The daemon's token usage as the sidebar's view types: one entry per range tab.
pub fn token_view(tokens: &TokenUsage) -> frank_sidebar::TokenView {
    frank_sidebar::TokenView {
        ranges: tokens.ranges.iter().map(token_range).collect(),
    }
}

fn token_row(tally: &TokenTally) -> frank_sidebar::TokenRow {
    frank_sidebar::TokenRow {
        key: tally.key.clone(),
        calls: tally.calls,
        input: tally.input,
        output: tally.output,
        cache_read: tally.cache_read,
        cache_write: tally.cache_write,
        reasoning: tally.reasoning,
        cost_nano_usd: tally.cost_nano_usd,
        // A tally with no call carries no ok count, and nothing in it failed.
        failed: match tally.ok_calls {
            Some(ok) => Some(tally.calls.saturating_sub(ok)),
            None => (tally.calls == 0).then_some(0),
        },
        paid_cost_nano_usd: tally.paid_cost_nano_usd,
        list_cost_nano_usd: tally.list_cost_nano_usd,
        account_tokens: tally.account_tokens,
        account_use: tally.account_use.clone(),
    }
}

fn token_range(range: &TokenRange) -> frank_sidebar::TokenRangeView {
    frank_sidebar::TokenRangeView {
        label: range.range.clone(),
        span_ms: range.span_ms,
        bucket_ms: range.bucket_ms,
        totals: token_row(&range.totals),
        series: range
            .series
            .iter()
            .map(|bucket| token_bucket(bucket, range.bucket_ms))
            .collect(),
        by_model: range.by_model.iter().map(token_row).collect(),
        rest_models: range.rest_models.iter().map(token_row).collect(),
        by_seat: range.by_seat.iter().map(token_row).collect(),
        rest_seats: range.rest_seats.iter().map(token_row).collect(),
        by_lane: range.by_lane.iter().map(token_row).collect(),
    }
}

/// A bucket of a range `bucket_ms` wide, labelled by that width's UTC label.
fn token_bucket(bucket: &TokenBucket, bucket_ms: u64) -> frank_sidebar::TokenBucketView {
    let label = match bucket_ms {
        DAY_MS => day_label(bucket.at_ms),
        HOUR_MS => hour_label(bucket.at_ms),
        _ => minute_label(bucket.at_ms),
    };
    frank_sidebar::TokenBucketView {
        at_ms: bucket.at_ms,
        total: bucket.total(),
        input: bucket.input,
        output: bucket.output,
        cache_read: bucket.cache_read,
        cache_write: bucket.cache_write,
        cost_nano_usd: bucket.cost_nano_usd,
        label,
    }
}

fn snapshot(usage: Option<&UsageInfo>) -> UsageSnapshot {
    let requests: Vec<UsageRow> = usage
        .map(|usage| {
            usage
                .requests
                .iter()
                .enumerate()
                .map(|(index, request)| row(index, request))
                .collect()
        })
        .unwrap_or_default();
    UsageSnapshot {
        dump: UsageDump {
            requests,
            ..UsageDump::default()
        },
        request_count: usage.map_or(0, |usage| usage.requests.len()),
        loaded: true,
        ..UsageSnapshot::default()
    }
}

/// One v2 request as the journal-shaped row old Frank's summary, pie and account rows read. The
/// model is `provider/model`, the id old Frank's rate table and provider split key on. `sequence`
/// and `provider` are what the Proxy tab's durable rows ask for: a 1-based position in the window,
/// and the provider on its own.
fn row(index: usize, request: &UsageRequest) -> UsageRow {
    let mut fields = BTreeMap::new();
    fields.insert("sequence".to_owned(), Value::from(index + 1));
    fields.insert(
        "provider".to_owned(),
        Value::String(request.provider.clone()),
    );
    fields.insert(
        "model".to_owned(),
        Value::String(format!("{}/{}", request.provider, request.model)),
    );
    fields.insert(
        "outcome".to_owned(),
        Value::String(if request.ok { "ok" } else { "error" }.to_owned()),
    );
    if !request.ok {
        fields.insert("failed".to_owned(), Value::Bool(true));
    }
    if let Some(account) = &request.account {
        fields.insert("account".to_owned(), Value::String(account.clone()));
    }
    if let Some(input) = request.input {
        fields.insert("input_tokens".to_owned(), Value::from(input));
    }
    if let Some(output) = request.output {
        fields.insert("output_tokens".to_owned(), Value::from(output));
    }
    if let Some(cached) = cached_tokens(request) {
        fields.insert("cached_tokens".to_owned(), Value::from(cached));
    }
    if let Some(cost) = request.cost_nano_usd {
        fields.insert("cost_usd".to_owned(), Value::from(cost as f64 / 1e9));
    }
    fields.insert("time".to_owned(), Value::String(timestamp(request.at_ms)));
    UsageRow {
        fields,
        missing: Vec::new(),
    }
}

/// The prompt-side cache tokens the journal leaves implicit: v2 records the provider's own total
/// next to its uncached input and its output, and the total is the four counts together, so what is
/// left is the cache reads and writes. Absent when any of the three is.
fn cached_tokens(request: &UsageRequest) -> Option<u64> {
    let total = request.total_tokens?;
    let spent = request.input?.saturating_add(request.output?);
    Some(total.saturating_sub(spent))
}

/// A request's stamp as the journals old Frank read stamped them.
fn timestamp(at_ms: u64) -> String {
    i64::try_from(at_ms)
        .ok()
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_default()
}

/// A file's stamp: its modified time, length, inode, and status-change time in seconds and
/// nanoseconds. Any of them moving means the file may have changed.
type FileStamp = (Option<SystemTime>, u64, u64, i64, i64);

fn stamp_file(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((
        meta.modified().ok(),
        meta.len(),
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec(),
    ))
}

/// The metrics index's stamp: its database file, then its `-wal`. The index runs in WAL mode, so a
/// committed write can sit in the log while the database file keeps its stamp. The database file is
/// missing when its first stamp is `None`.
type IndexStamp = (Option<FileStamp>, Option<FileStamp>);

fn index_stamp(path: &Path) -> IndexStamp {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    (stamp_file(path), stamp_file(Path::new(&wal)))
}

struct PlanStamp {
    agent: PathBuf,
    path: PathBuf,
    stamp: IndexStamp,
    missing: bool,
}

/// Last successful plan-limit read, so an unchanged index is not opened again by the next read.
static PLAN_STAMP: Mutex<Option<PlanStamp>> = Mutex::new(None);
/// Last successful day read and the trend bucket it answers for, so an unchanged index is read again
/// only when that bucket ends.
static DAY_STAMP: Mutex<Option<DayStamp>> = Mutex::new(None);
/// Last successful request-failure read and the files it took its rows from.
static FAILURES_STAMP: Mutex<Option<FailuresStamp>> = Mutex::new(None);

struct DayStamp {
    agent: PathBuf,
    path: PathBuf,
    stamp: IndexStamp,
    missing: bool,
    valid_from_ms: i64,
    valid_until_ms: i64,
}

/// The stamps of the files a request-failure read takes its rows from: the settings layers and the
/// accounts file (the first four), then every login file under the `authDir` the settings name. The
/// first part is stamped before the settings are read, the `authDir` after.
type FailureFiles = (Vec<Option<FileStamp>>, Option<Vec<(PathBuf, FileStamp)>>);

fn failure_layers(agent_dir: &Path) -> Vec<Option<FileStamp>> {
    let file = agent_dir.join(frank_settings::FILE);
    vec![
        stamp_file(&file),
        stamp_file(&file.with_extension("yaml")),
        stamp_file(&file.with_extension("yml")),
        frank_archive::accounts::file_path(agent_dir)
            .ok()
            .and_then(|path| stamp_file(&path)),
    ]
}

/// Every `*.json` file under `dir` at any depth, stamped and sorted by path: the files
/// `auth_dir::load` reads. A missing directory is empty; a directory or entry that cannot be read is
/// `None`, so the comparison fails and the next job reads again.
fn auth_dir_stamp(dir: &Path) -> Option<Vec<(PathBuf, FileStamp)>> {
    match std::fs::metadata(dir) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    }
    let mut files = Vec::new();
    collect_stamps(dir, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Some(files)
}

/// Stamps the `*.json` files under `dir`, not following a symlinked directory, as `collect` does.
fn collect_stamps(dir: &Path, files: &mut Vec<(PathBuf, FileStamp)>) -> Option<()> {
    for entry in std::fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let path = entry.path();
        if entry.file_type().ok()?.is_dir() {
            collect_stamps(&path, files)?;
        } else if path.extension().is_some_and(|ext| ext == "json") {
            let stamp = stamp_file(&path)?;
            files.push((path, stamp));
        }
    }
    Some(())
}

fn failure_files(agent_dir: &Path, auth_dir: Option<&Path>) -> FailureFiles {
    (failure_layers(agent_dir), auth_dir.and_then(auth_dir_stamp))
}

struct FailuresStamp {
    agent: PathBuf,
    path: PathBuf,
    index: IndexStamp,
    missing: bool,
    files: FailureFiles,
    /// The `authDir` the read used, so its stamp can be taken again.
    auth_dir: Option<PathBuf>,
}

/// The last read's plan limits as the wire rows the panel document carries. Replaced with every read.
static WIRE_LIMITS: Mutex<Vec<frank_panel_wire::PlanLimit>> = Mutex::new(Vec::new());
/// The last read's accounts there are now and request failures among them. `None` before the first.
static ACCOUNTS_READ: Mutex<Option<(HeldAccounts, Vec<RequestFailure>)>> = Mutex::new(None);
/// Signalled once a plan-limit read has replaced `WIRE_LIMITS` or `ACCOUNTS_READ`; a signal with no
/// waiter is kept.
static PLAN_READ: tokio::sync::Notify = tokio::sync::Notify::const_new();
/// Set while a plan-limit job runs, so the calling thread starts at most one.
static PLAN_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
/// When the last plan-limit job ended, whatever its outcome. A failed or slow read is not started
/// again until `PROBE_FLOOR_MS` has passed.
static PLAN_ENDED: Mutex<Option<Instant>> = Mutex::new(None);
/// The `accounts.homeAccounts` list the Home tab draws, with the settings file it was read from.
static HOME_ACCOUNTS: Mutex<Option<HomeAccountsHeld>> = Mutex::new(None);

#[derive(Clone)]
struct SeatHeld {
    path: PathBuf,
    /// Index stamp when the rows were read; used only to retry an empty startup read.
    stamp: IndexStamp,
    at: Instant,
    seats: Vec<SeatSpend>,
    /// The trends of `TOKEN_RANGES[1..]`, the ranges the hour's day read does not cover.
    trends: Vec<UsageTrends>,
}

/// The last seat read, with the longer trend ranges read after it. The seat read costs about 150 to
/// 310 ms over a day of 207k calls with a warm page cache and seconds with a cold one, and the job runs
/// every `PROBE_FLOOR_MS`, so its rows are held; only an empty read retries early when the index stamp changes.
static SEAT_HELD: Mutex<Option<SeatHeld>> = Mutex::new(None);
/// Buckets per trend range: each range's span is cut into this many buckets.
const TREND_COLUMNS: usize = 48;
/// Width of one 1 h trend column. The day read's hour columns and its validity both move on it.
const HOUR_BUCKET_MS: i64 = TOKEN_RANGES[0].span_ms as i64 / TREND_COLUMNS as i64;
/// Bounds the request list to what a scrolled tab can use.
const RECENT_REQUESTS: usize = 50;

/// Starts a plan-limit read on a named std thread at most once per `PROBE_FLOOR_MS` when none runs,
/// and returns at once: the SQL runs off the calling thread and the result lands in the sidebar's
/// published rows, which a later call or feed message picks up. The same job publishes the last
/// day's spend and failed calls before the plan limits, and the day's spend per seat after them.
pub(crate) fn publish_plan_limits(agent_dir: &Path, seat_hold_secs: u64) {
    let due = PLAN_ENDED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_none_or(|at| at.elapsed() >= Duration::from_millis(PROBE_FLOOR_MS));
    if !due
        || PLAN_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
    {
        return;
    }
    start_plan_limits(agent_dir.to_path_buf(), seat_hold_secs);
}

fn start_plan_limits(agent_dir: PathBuf, seat_hold_secs: u64) {
    let job = move || read_plan_limits_job(&agent_dir, seat_hold_secs);
    if std::thread::Builder::new()
        .name("panel-plan-limits".to_owned())
        .spawn(job)
        .is_err()
    {
        PLAN_IN_FLIGHT.store(false, Ordering::Release);
    }
}

struct ClearPlanInFlight;
impl Drop for ClearPlanInFlight {
    fn drop(&mut self) {
        *PLAN_ENDED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
        PLAN_IN_FLIGHT.store(false, Ordering::Release);
    }
}

fn read_plan_limits_job(agent_dir: &Path, seat_hold_secs: u64) {
    let _clear = ClearPlanInFlight;
    let path = super::sessions::metrics_path(agent_dir);
    // Stamped before any read, so a write that lands during one is seen by the next job.
    let stamp = index_stamp(&path);
    let missing = stamp.0.is_none();
    let now_ms = Utc::now().timestamp_millis();
    // Outside the plan read's unchanged check: the 24 h window slides while the index stays the same.
    publish_day_spend(agent_dir, &path, &stamp, missing, now_ms, seat_hold_secs);
    publish_request_failures(agent_dir, &path, &stamp, missing);
    // The shown account names come from the login files, which change without the index, so they are read here too.
    frank_sidebar::publish_account_names(frank_archive::accounts::account_names(agent_dir));
    publish_limits_and_balances(agent_dir, &path, &stamp, missing);
    // Last, so the slow seat read delays nothing else. It is due on its own clock, so it runs even when
    // the day read was skipped. A missing index has no seat rows, and opening one would create the file.
    if !missing {
        publish_seat_spend(agent_dir, &path, &stamp, seat_hold_secs);
    }
}

/// Reads and publishes the plan limits and balances, unless the index is unchanged since the last
/// successful read. A failed read leaves what is already published.
fn publish_limits_and_balances(agent_dir: &Path, path: &Path, stamp: &IndexStamp, missing: bool) {
    if plan_unchanged(agent_dir, path, stamp, missing) {
        return;
    }
    let (limits, balances) = if missing {
        (Vec::new(), Vec::new())
    } else {
        match read_plan_limits(agent_dir) {
            Ok(read) => read,
            Err(_) => return,
        }
    };
    remember_plan(PlanStamp {
        agent: agent_dir.to_path_buf(),
        path: path.to_path_buf(),
        stamp: stamp.clone(),
        missing,
    });
    *WIRE_LIMITS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = wire_plan_limits(&limits);
    PLAN_READ.notify_one();
    frank_sidebar::publish_limits(limits);
    frank_sidebar::publish_balances(balances);
}

/// Reads the accounts there are now and which of their requests are failing, unless the index and
/// the files the read takes its rows from are unchanged since the last successful read. A failed
/// read leaves what is already held and forgets the stamp, so the next job reads again.
fn publish_request_failures(agent_dir: &Path, path: &Path, stamp: &IndexStamp, missing: bool) {
    if failures_unchanged(agent_dir, path, stamp, missing) {
        return;
    }
    let read = match read_request_failures(agent_dir, missing) {
        Ok(read) => read,
        Err(_) => {
            *FAILURES_STAMP
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            return;
        }
    };
    *FAILURES_STAMP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(FailuresStamp {
        agent: agent_dir.to_path_buf(),
        path: path.to_path_buf(),
        index: stamp.clone(),
        missing,
        files: read.files,
        auth_dir: read.auth_dir,
    });
    let rows = (read.held, read.failing);
    let mut slot = ACCOUNTS_READ
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if slot.as_ref() != Some(&rows) {
        *slot = Some(rows);
        PLAN_READ.notify_one();
    }
}

/// Whether the last successful request-failure read is still current: the same agent and index, and
/// the same settings, accounts file and `authDir` files it read.
fn failures_unchanged(agent_dir: &Path, path: &Path, stamp: &IndexStamp, missing: bool) -> bool {
    FAILURES_STAMP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .is_some_and(|held| {
            // An unstampable `authDir` is never unchanged: its files may be the ones that changed.
            let files = failure_files(agent_dir, held.auth_dir.as_deref());
            held.agent == agent_dir
                && held.path == path
                && held.index == *stamp
                && held.missing == missing
                && held.files == files
                && (held.auth_dir.is_none() || files.1.is_some())
        })
}

/// What one request-failure read produced, with the files it read stamped.
struct FailuresRead {
    files: FailureFiles,
    auth_dir: Option<PathBuf>,
    held: HeldAccounts,
    failing: Vec<RequestFailure>,
}

fn read_request_failures(agent_dir: &Path, missing: bool) -> anyhow::Result<FailuresRead> {
    let file = agent_dir.join(frank_settings::FILE);
    let layers = failure_layers(agent_dir);
    let settings = frank_settings::load(&file, &file, false)?.settings;
    let auth_dir =
        frank_archive::accounts::auth_dir(settings.auth_dir.as_deref()).map(Path::to_path_buf);
    let files = (layers, auth_dir.as_deref().and_then(auth_dir_stamp));
    let held = failures::held_accounts(agent_dir, settings.auth_dir.as_deref())?;
    let failing = if missing {
        Vec::new()
    } else {
        let location = super::sessions::metrics_location(agent_dir)?;
        match location.open_read_only()? {
            Some(store) => failures::request_failures(&store.conn, &held)?,
            None => Vec::new(),
        }
    };
    Ok(FailuresRead {
        files,
        auth_dir,
        held,
        failing,
    })
}

/// Publishes the last 24 h to the sidebar, `None` while there is no index file. The read is skipped
/// while the index and its trend bucket are unchanged. A failed read leaves what is already published
/// and forgets the day read, so the next job reads again.
fn publish_day_spend(
    agent_dir: &Path,
    path: &Path,
    stamp: &IndexStamp,
    missing: bool,
    now_ms: i64,
    seat_hold_secs: u64,
) {
    if day_unchanged(agent_dir, path, stamp, missing, now_ms) {
        return;
    }
    if missing {
        usage_db::publish_day(None);
        remember_day(agent_dir, path, stamp, missing, now_ms);
        return;
    }
    match read_day_spend(agent_dir, path, seat_hold_secs, now_ms) {
        Ok(()) => remember_day(agent_dir, path, stamp, missing, now_ms),
        Err(_) => clear_day(),
    }
}

/// Whether the last successful day read answers for these inputs still: the same agent and index,
/// and `now_ms` in the same trend bucket as the read, not before its start (the clock may step back).
fn day_unchanged(
    agent_dir: &Path,
    path: &Path,
    stamp: &IndexStamp,
    missing: bool,
    now_ms: i64,
) -> bool {
    DAY_STAMP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .is_some_and(|held| {
            held.agent == agent_dir
                && held.path == path
                && held.stamp == *stamp
                && held.missing == missing
                && now_ms >= held.valid_from_ms
                && now_ms < held.valid_until_ms
        })
}

/// Remembers a successful day read of `stamp` at `now_ms`. It holds for the trend bucket the read was
/// in: the 24 h and 7 d windows age by at most one bucket, and the 1 h columns do not shift within it.
/// A clock that steps back before the bucket's start is read again.
fn remember_day(agent_dir: &Path, path: &Path, stamp: &IndexStamp, missing: bool, now_ms: i64) {
    let valid_from_ms = now_ms.div_euclid(HOUR_BUCKET_MS) * HOUR_BUCKET_MS;
    *DAY_STAMP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(DayStamp {
        agent: agent_dir.to_path_buf(),
        path: path.to_path_buf(),
        stamp: stamp.clone(),
        missing,
        valid_from_ms,
        valid_until_ms: valid_from_ms + HOUR_BUCKET_MS,
    });
}

/// Forgets the last day read, so the next job reads the index again.
fn clear_day() {
    *DAY_STAMP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// Reads the day and publishes it with the held seat rows and the held longer trends.
fn read_day_spend(
    agent_dir: &Path,
    path: &Path,
    seat_hold_secs: u64,
    now_ms: i64,
) -> anyhow::Result<()> {
    let location = super::sessions::metrics_location(agent_dir)?;
    // Read-only while the rollup generation is current, so the read never takes the write lock; a
    // stale generation is rebuilt through the writable open.
    let store = location.open_read_only()?;
    let current = match &store {
        Some(store) => metrics::rollup::readiness::generation_current(&store.conn)?,
        None => false,
    };
    let conn = match store {
        Some(store) if current => store.conn,
        _ => {
            let frank_archive::index::Store { conn, .. } = location.open()?;
            metrics::ensure_generation(&conn)?;
            conn
        }
    };
    let since_ms = now_ms - DAY_MS as i64;
    let filter = Filter {
        since_ms: Some(since_ms),
        ..Filter::default()
    };
    let report = metrics::report(&conn, &filter, Some(GroupBy::Model), false)?;
    let week_since_ms = now_ms - TOKEN_RANGES[TOKEN_RANGES.len() - 1].span_ms as i64;
    let (seats, longer) = match held_seats(path, seat_hold_secs).0 {
        Some(held) => (Some(held.seats), held.trends),
        None => (None, Vec::new()),
    };
    let hour_span = TOKEN_RANGES[0].span_ms as i64;
    // The last whole boundary, so the 1h columns do not shift on each read.
    let hour_end = now_ms.div_euclid(HOUR_BUCKET_MS) * HOUR_BUCKET_MS;
    let hour = usage_trends(
        metrics::trends::trends(&conn, hour_end, HOUR_BUCKET_MS, TREND_COLUMNS)?,
        hour_span,
    );
    let mut trends = vec![hour];
    trends.extend(longer);
    let day = DayUsage {
        models: report.groups.into_iter().map(model_spend).collect(),
        failed: report.totals.failed,
        failures: recent_failures(&conn, week_since_ms, 8)?
            .into_iter()
            .map(failed_call)
            .collect(),
        seats,
        trends,
        recent: recent_calls(&conn, RECENT_REQUESTS)?
            .into_iter()
            .map(recent_request)
            .collect(),
    };
    usage_db::publish_day(Some(day));
    Ok(())
}

/// When the held seat rows are due, reads them and publishes the day again with them. A failed read
/// leaves the published day standing.
fn publish_seat_spend(agent_dir: &Path, path: &Path, stamp: &IndexStamp, seat_hold_secs: u64) {
    if !held_seats(path, seat_hold_secs).1 {
        return;
    }
    // The rows stay due, so the next job reads again.
    let _ = read_seat_spend(agent_dir, path, stamp);
}

/// Reads the seat rows and the longer trend ranges, holds them, and publishes them into the day with
/// the hour's trend it already has. A failed read of either holds and publishes nothing.
fn read_seat_spend(agent_dir: &Path, path: &Path, stamp: &IndexStamp) -> anyhow::Result<()> {
    let location = super::sessions::metrics_location(agent_dir)?;
    // Same read-first shape as the day read: the writable open only for a stale generation.
    let store = location.open_read_only()?;
    let current = match &store {
        Some(store) => metrics::rollup::readiness::generation_current(&store.conn)?,
        None => false,
    };
    let conn = match store {
        Some(store) if current => store.conn,
        _ => {
            let frank_archive::index::Store { conn, .. } = location.open()?;
            metrics::ensure_generation(&conn)?;
            conn
        }
    };
    let now_ms = Utc::now().timestamp_millis();
    let since_ms = now_ms - DAY_MS as i64;
    let seat_filter = Filter {
        since_ms: Some(since_ms),
        ..Filter::default()
    };
    let seats: Vec<SeatSpend> = metrics::report(&conn, &seat_filter, Some(GroupBy::Seat), false)?
        .groups
        .into_iter()
        .map(seat_spend)
        .collect();
    let trends = TOKEN_RANGES[1..]
        .iter()
        .map(|spec| -> anyhow::Result<UsageTrends> {
            let span_ms = spec.span_ms as i64;
            // `now_ms + 1` makes the newest bucket hold a call at `now_ms`, as the range totals do.
            let read = metrics::trends::trends(
                &conn,
                now_ms + 1,
                span_ms / TREND_COLUMNS as i64,
                TREND_COLUMNS,
            )?;
            Ok(usage_trends(read, span_ms))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    *SEAT_HELD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(SeatHeld {
        path: path.to_path_buf(),
        stamp: stamp.clone(),
        at: Instant::now(),
        seats: seats.clone(),
        trends: trends.clone(),
    });
    if let Some(day) = usage_db::day() {
        let hour = day
            .trends
            .iter()
            .filter(|range| range.span_ms == TOKEN_RANGES[0].span_ms as i64)
            .cloned();
        usage_db::publish_day(Some(DayUsage {
            seats: Some(seats),
            trends: hour.chain(trends).collect(),
            ..DayUsage::clone(&day)
        }));
    }
    Ok(())
}

/// The held seat read of `path`, `None` when none is held, and whether it is due: absent, expired,
/// or empty with a changed index stamp. Non-empty rows honor only the configured hold.
fn held_seats(path: &Path, seat_hold_secs: u64) -> (Option<SeatHeld>, bool) {
    let slot = SEAT_HELD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match slot.as_ref().filter(|held| held.path == path) {
        Some(held) => {
            let expired = held.at.elapsed() >= Duration::from_secs(seat_hold_secs);
            let empty_changed = held.seats.is_empty() && held.stamp != index_stamp(path);
            (Some(held.clone()), expired || empty_changed)
        }
        None => (None, true),
    }
}

/// The paid and list dollars, the account tokens and the account use text of a group's totals. Paid
/// money and list price stay apart: list price is never added to paid.
fn money_split(totals: &Totals) -> (f64, f64, u64, String) {
    (
        totals.paid_cost_nano as f64 / 1e9,
        totals.list_cost_nano as f64 / 1e9,
        totals.account_tokens,
        cost_split::account_use_summary(&totals.account_use),
    )
}

/// The seat report keys a call with no seat `unassigned` (`COALESCE(role, 'unassigned')`), so the key
/// is never NULL.
fn seat_spend(group: Group) -> SeatSpend {
    let totals = &group.totals;
    let (paid_cost_nano_usd, list_cost_nano_usd, account_tokens, account_use) = money_split(totals);
    SeatSpend {
        seat: group.key.unwrap_or_default(),
        calls: totals.calls,
        input: (totals.unknown_input < totals.calls).then_some(totals.input),
        output: (totals.unknown_output < totals.calls).then_some(totals.output),
        cost_nano_usd: (totals.unknown_cost < totals.calls).then_some(totals.cost_nano),
        failed: totals.failed,
        paid_cost_nano_usd,
        list_cost_nano_usd,
        account_tokens,
        account_use,
    }
}

fn usage_trends(trends: Trends, span_ms: i64) -> UsageTrends {
    UsageTrends {
        span_ms,
        start_ms: trends.start_ms,
        bucket_ms: trends.bucket_ms,
        buckets: trends
            .buckets
            .into_iter()
            .map(|bucket| TrendBucket {
                tokens: bucket.tokens,
                latency_ms: bucket.latency_ms,
            })
            .collect(),
    }
}

fn recent_request(call: RecentCall) -> RecentRequest {
    let failure = (call.outcome != "ok")
        .then(|| failure_reason(call.error_class, call.http_status, &call.outcome));
    RecentRequest {
        at_ms: call.at_ms,
        model: call.model,
        account: call.account,
        seat: call.seat,
        input: call.input,
        output: call.output,
        cache_read: call.cache_read,
        ttft_ms: call.ttft_ms,
        latency_ms: call.latency_ms,
        tok_per_sec: call.tok_per_sec,
        cost_nano_usd: call.cost_nano,
        outcome: call.outcome,
        http_status: call.http_status,
        failure,
    }
}

/// A group with no model is keyed `?`, as `frank usage` prints it. A token count no call of the
/// group reported is absent, never zero.
fn model_spend(group: Group) -> ModelSpend {
    let totals = group.totals;
    let (paid_cost_nano_usd, list_cost_nano_usd, account_tokens, account_use) =
        money_split(&totals);
    ModelSpend {
        model: group.key.unwrap_or_else(|| "?".to_owned()),
        calls: totals.calls,
        input: (totals.unknown_input < totals.calls).then_some(totals.input),
        output: (totals.unknown_output < totals.calls).then_some(totals.output),
        failed: totals.failed,
        paid_cost_nano_usd,
        list_cost_nano_usd,
        account_tokens,
        account_use,
    }
}

/// The error class and HTTP status of a failed call, or its outcome when it has neither.
fn failure_reason(error_class: Option<String>, http_status: Option<i64>, outcome: &str) -> String {
    match (error_class, http_status) {
        (Some(class), Some(status)) => format!("{class} {status}"),
        (Some(class), None) => class,
        (None, Some(status)) => status.to_string(),
        (None, None) => outcome.to_owned(),
    }
}

fn failed_call(failure: RecentFailure) -> FailedCall {
    let reason = failure_reason(failure.error_class, failure.http_status, &failure.outcome);
    FailedCall {
        at_ms: failure.at_ms,
        model: failure.model,
        account: failure.account,
        reason,
    }
}

/// Fills the plan rows of a panel document from the chat's own reads, the same read the Usage tab
/// draws, and starts a refresh when one is due. A daemon feed that carries plan limits or request
/// failures keeps them; the balances are always the chat's. The rows are empty until the first read
/// lands; a later call picks them up.
pub(crate) fn fill_plan_rows(state: &mut PanelState, agent_dir: &Path, seat_hold_secs: u64) {
    publish_plan_limits(agent_dir, seat_hold_secs);
    refresh_home_accounts(agent_dir);
    let accounts = ACCOUNTS_READ
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.plan_limits.is_none() {
        let mut limits = WIRE_LIMITS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some((held, _)) = accounts.as_ref() {
            limits.retain(|limit| {
                let account = limit.account.as_deref().unwrap_or_default();
                failures::is_held(held, &limit.provider, account)
            });
        }
        state.plan_limits = (!limits.is_empty()).then_some(limits);
    }
    if state.request_failures.is_none()
        && let Some((_, failing)) = accounts.as_ref()
    {
        state.request_failures = Some(failing.clone());
    }
    state.provider_balances = frank_sidebar::current_balances()
        .into_iter()
        .map(|line| ProviderBalance {
            remaining: if line.unit == "usd" {
                format!("${:.2}", line.remaining)
            } else {
                format!("{:.0} {}", line.remaining, line.unit)
            },
            provider: line.provider,
        })
        .collect();
}

struct HomeAccountsHeld {
    /// The settings files' stamp at the last load, failed or not.
    stamp: HomeStamp,
    list: Vec<String>,
}

/// The nominal settings path, and the modified time and length of each file a load of it may read:
/// the path itself, its `.yaml` twin and its `.yml` twin. `None` for a file that does not exist.
#[derive(PartialEq)]
struct HomeStamp {
    path: PathBuf,
    files: [Option<(Option<SystemTime>, u64)>; 3],
}

/// Reloads `accounts.homeAccounts` when the agent directory's settings file or one of its twins
/// has changed since the last load, so a running chat applies an edit. A load that fails keeps the
/// list held, or the built-in default when none is, and records the stamp too: a broken file is
/// loaded again only once it changes, so its `!command` values do not run on every call.
fn refresh_home_accounts(agent_dir: &Path) {
    let path = agent_dir.join(frank_settings::FILE);
    let file_stamp = |file: &Path| {
        let meta = std::fs::metadata(file).ok()?;
        Some((meta.modified().ok(), meta.len()))
    };
    let files = [
        file_stamp(&path),
        file_stamp(&path.with_extension("yaml")),
        file_stamp(&path.with_extension("yml")),
    ];
    let stamp = HomeStamp { path, files };
    let unchanged = HOME_ACCOUNTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .is_some_and(|held| held.stamp == stamp);
    if unchanged {
        return;
    }
    // Read without the lock held: a settings load parses the whole file.
    let loaded = frank_settings::load(&stamp.path, &stamp.path, false).map(|loaded| {
        loaded
            .settings
            .get::<frank_settings::providers::AccountsSettings>()
            .home_accounts
            .clone()
    });
    let mut slot = HOME_ACCOUNTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let list = loaded.unwrap_or_else(|_| {
        slot.take()
            .map_or_else(built_in_home_accounts, |held| held.list)
    });
    *slot = Some(HomeAccountsHeld { stamp, list });
}

/// The `accounts.homeAccounts` list the Home tab lists, as `fill_plan_rows` last read it.
pub(super) fn home_accounts() -> Vec<String> {
    HOME_ACCOUNTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .map_or_else(built_in_home_accounts, |held| held.list.clone())
}

/// The built-in `accounts.homeAccounts`, read from the settings crate's compiled-in defaults.
fn built_in_home_accounts() -> Vec<String> {
    let Ok(table) = frank_settings::defaults() else {
        return Vec::new();
    };
    table
        .get("accounts")
        .and_then(|group| group.get("homeAccounts"))
        .and_then(frank_settings::toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str().map(str::to_owned))
        .collect()
}

/// Waits until a plan-limit read has finished with new rows for `fill_plan_rows`.
pub(crate) async fn plan_limits_read() {
    PLAN_READ.notified().await;
}

/// One wire row per window in `limits`; a label other than `5h`, `weekly` and `opencode_weekly` is
/// `PlanWindow::Other`.
/// A window with no percent read is left out: the wire carries a percent, not an absence.
fn wire_plan_limits(limits: &[frank_sidebar::PlanLimit]) -> Vec<frank_panel_wire::PlanLimit> {
    limits
        .iter()
        .filter_map(|limit| {
            let window = match limit.window.as_str() {
                "5h" => frank_panel_wire::PlanWindow::FiveHour,
                "weekly" | "opencode_weekly" => frank_panel_wire::PlanWindow::Weekly,
                _ => frank_panel_wire::PlanWindow::Other,
            };
            let resets_at_ms = limit
                .resets_at
                .as_deref()
                .and_then(|secs| secs.parse::<u64>().ok())
                .and_then(|secs| secs.checked_mul(1000));
            Some(frank_panel_wire::PlanLimit {
                window,
                provider: limit.provider.clone(),
                account: (!limit.account.is_empty()).then(|| limit.account.clone()),
                used_percent: limit.used? * 100.0,
                resets_at_ms,
                failure: None,
            })
        })
        .collect()
}

fn plan_unchanged(agent_dir: &Path, path: &Path, stamp: &IndexStamp, missing: bool) -> bool {
    PLAN_STAMP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .is_some_and(|held| {
            held.agent == agent_dir
                && held.path == path
                && held.stamp == *stamp
                && held.missing == missing
        })
}

fn remember_plan(stamp: PlanStamp) {
    *PLAN_STAMP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stamp);
}

fn read_plan_limits(
    agent_dir: &Path,
) -> anyhow::Result<(
    Vec<frank_sidebar::PlanLimit>,
    Vec<frank_sidebar::BalanceLine>,
)> {
    let location = super::sessions::metrics_location(agent_dir)?;
    let Some(store) = location.open_read_only()? else {
        return Ok((Vec::new(), Vec::new()));
    };
    let conn = store.conn;
    let windows = frank_archive::metrics::quota::latest_active(&conn)?;
    let file = agent_dir.join(frank_settings::FILE);
    let settings = frank_settings::load(&file, &file, false)?.settings;
    let accounts = settings.get::<frank_settings::providers::AccountsSettings>();
    let lanes = settings.get::<frank_settings::lanes::LanesSettings>();
    let lookback_ms = i64::from(accounts.forecast_lookback_mins) * 60_000;
    let now_ms = Utc::now().timestamp_millis();
    let forecasts = forecast::forecast(
        &conn,
        now_ms,
        lookback_ms,
        (lanes.daily_max_usd > 0.0).then_some(lanes.daily_max_usd),
        (lanes.refill_max_usd > 0.0).then_some(lanes.refill_max_usd),
        (lanes.refill_max_usage_percent > 0).then_some(f64::from(lanes.refill_max_usage_percent)),
    )?;
    let limits: Vec<frank_sidebar::PlanLimit> = windows
        .iter()
        .map(|window| {
            let estimate = forecasts.iter().find(|row| {
                matches!(
                    &row.subject,
                    Subject::Window { account, window_id }
                        if account == &window.account_key && window_id == &window.window_id
                )
            });
            frank_sidebar::PlanLimit {
                provider: window.provider.clone(),
                account: window.account_key.clone(),
                window: frank_archive::accounts::usage::window_label(&window.window_id).to_owned(),
                used: Some(window.used_percent / 100.0),
                resets_at: window.cycle_end_ms.map(|ms| (ms / 1000).to_string()),
                runs_out: estimate.and_then(|row| runs_out_text(row.outlook, row.runs_out_ms)),
                runs_out_ms: estimate.and_then(|row| row.runs_out_ms),
                api_usd: forecasts
                    .iter()
                    .filter_map(|row| row.plan_value.as_ref())
                    .find(|v| {
                        v.label == window.account_key
                            && v.provider == window.provider
                            && v.window_id == window.window_id
                    })
                    .filter(|v| v.cycle_start_ms.is_some())
                    .map(|v| v.api_usd),
            }
        })
        .collect();
    let readings = frank_archive::metrics::quota::latest_balance(&conn)?;
    Ok((limits, balance_lines(readings, agent_dir)?))
}

/// The forecast row's outlook as the text the Usage tab shows on its plan-limit row.
fn runs_out_text(outlook: Outlook, runs_out_ms: Option<i64>) -> Option<String> {
    match outlook {
        Outlook::Out => Some("out now".to_owned()),
        Outlook::ResetsFirst => Some("resets first".to_owned()),
        Outlook::RunsOut => {
            let at = DateTime::<Utc>::from_timestamp_millis(runs_out_ms?)?;
            Some(format!("out ~{}", at.with_timezone(&Local).format("%H:%M")))
        }
        Outlook::Flat | Outlook::Unknown => None,
    }
}

/// The newest stored balance of each provider, catalog base URL and unit, with the accounts that
/// read it. Only a provider with a `balance` row counts. The threshold is the global
/// `accounts.lowBalanceUsd`; `0` turns the notice off.
fn balance_lines(
    readings: Vec<BalanceReading>,
    agent_dir: &Path,
) -> anyhow::Result<Vec<frank_sidebar::BalanceLine>> {
    if readings.is_empty() {
        return Ok(Vec::new());
    }
    let providers = frank_ai::catalog::providers(agent_dir)?;
    let file = agent_dir.join(frank_settings::FILE);
    let low_usd = frank_settings::load(&file, &file, false)?
        .settings
        .get::<frank_settings::providers::AccountsSettings>()
        .low_balance_usd;
    let mut groups: BTreeMap<(String, String, String), (BTreeSet<String>, BalanceReading)> =
        BTreeMap::new();
    for reading in readings {
        let Some(base_url) = providers
            .iter()
            .find(|row| row.id == reading.provider && row.balance.is_some())
            .and_then(|row| row.base_url.clone())
        else {
            continue;
        };
        let (accounts, newest) = groups
            .entry((base_url, reading.unit.clone(), reading.provider.clone()))
            .or_insert_with(|| (BTreeSet::new(), reading.clone()));
        accounts.insert(reading.account_key.clone());
        if reading.observed_at_ms > newest.observed_at_ms {
            *newest = reading;
        }
    }
    Ok(groups
        .into_values()
        .map(|(accounts, newest)| {
            let low = newest.unit == "usd" && low_usd > 0.0 && newest.remaining < low_usd;
            frank_sidebar::BalanceLine {
                provider: newest.provider,
                accounts: accounts.into_iter().collect(),
                remaining: newest.remaining,
                unit: newest.unit,
                observed_at_ms: newest.observed_at_ms,
                low_under: low.then_some(low_usd),
            }
        })
        .collect())
}
