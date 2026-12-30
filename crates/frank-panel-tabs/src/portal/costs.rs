//! The Costs page's numbers: what the calls cost over time, today's totals by model and by project, and what is left
//! of each allowance. Everything is read from the metrics index and the session archive, opened read-only.
//!
//! The chart reads whole UTC days from the daily rollup. For paired half days it reads the morning's calls
//! and subtracts them from the day's totals to get the afternoon.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{Datelike, TimeZone, Utc};
use frank_archive::accounts;
use frank_archive::index::Location;
use frank_archive::metrics::cost_split::account_tokens_expr;
use frank_archive::metrics::cost_split::{
    AccountUse, ProviderKind, account_cost_expr, attach_account_use, kind_of, paid_cost_expr,
};
use frank_archive::metrics::forecast::{Outlook, Subject, cap_forecast};
use frank_archive::metrics::{
    self, CostSourceMix, Filter, Group, GroupBy, ReadSource, Report, Totals, failures, quota,
};
use frank_archive::session_archive::{self, Connection};
use frank_settings::Settings;
use frank_settings::providers::AccountsSettings;
use frank_settings::session_search::SessionSearchSettings;

use crate::usage::account_name;

const DOT_GIT: &str = ".git";
const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;
/// 1970 began on a Thursday: the first Monday is four days in.
const FIRST_MONDAY_MS: i64 = 4 * DAY_MS;

/// How much time one bar covers. The number of bars of each is the approved page's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Span {
    Hour,
    HalfDay,
    Day,
    Week,
}

impl Span {
    pub fn from_name(name: &str) -> Option<Span> {
        match name {
            "hour" => Some(Span::Hour),
            "12h" => Some(Span::HalfDay),
            "day" => Some(Span::Day),
            "week" => Some(Span::Week),
            _ => None,
        }
    }

    /// The bars up to `now_ms`, oldest first, each the start of a stretch and its end left out: whole UTC hours, half
    /// days, days, and weeks from Monday. The last one is still filling.
    fn slots(self, now_ms: i64) -> impl Iterator<Item = (i64, i64)> {
        let (width, from, count) = match self {
            Span::Hour => (HOUR_MS, 0, 24),
            Span::HalfDay => (12 * HOUR_MS, 0, 14),
            Span::Day => (DAY_MS, 0, 14),
            Span::Week => (7 * DAY_MS, FIRST_MONDAY_MS, 4),
        };
        let last = now_ms - (now_ms - from).rem_euclid(width);
        (0..count).rev().map(move |back| {
            let start = last - back * width;
            (start, start + width)
        })
    }
}

/// The sums of a set of calls.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sums {
    pub calls: u64,
    /// `None` when no call carries a price.
    pub cost_nano: Option<i64>,
    /// Tokens sent fresh.
    pub sent: u64,
    pub written: u64,
    /// Tokens read again from the cache.
    pub reused: u64,
    /// Tokens saved to the cache.
    pub saved: u64,
    /// Priced cost of the paid-per-use providers: money the user pays.
    pub paid_nano: i64,
    /// Priced cost of the account providers at list price. Never added to `paid_nano`.
    pub list_nano: i64,
    /// Input + output + cache read + cache write tokens of the account providers.
    pub account_tokens: u64,
    /// Estimated use of each active account over the sums' period.
    pub account_use: Vec<AccountUse>,
}

impl Sums {
    fn of(totals: &Totals) -> Sums {
        Sums {
            calls: totals.calls,
            cost_nano: (totals.cost_source != CostSourceMix::NonePriced)
                .then_some(totals.cost_nano),
            sent: totals.input,
            written: totals.output,
            reused: totals.cache_read,
            saved: totals.cache_write,
            paid_nano: totals.paid_cost_nano,
            list_nano: totals.list_cost_nano,
            account_tokens: totals.account_tokens,
            account_use: totals.account_use.clone(),
        }
    }
}

fn add_into(total: &mut Sums, part: &Sums) {
    total.calls += part.calls;
    if let Some(nano) = part.cost_nano {
        total.cost_nano = Some(total.cost_nano.unwrap_or(0) + nano);
    }
    total.sent += part.sent;
    total.written += part.written;
    total.reused += part.reused;
    total.saved += part.saved;
    total.paid_nano += part.paid_nano;
    total.list_nano += part.list_nano;
    total.account_tokens += part.account_tokens;
}

/// One bar: the calls from `from_ms` up to `to_ms`, in total and by model.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Bar {
    pub from_ms: i64,
    pub to_ms: i64,
    pub total: Sums,
    pub models: BTreeMap<String, Sums>,
}

/// The stretch the project table counts: one UTC day, the week from Monday, or the month from the 1st.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectSpan {
    Day,
    Week,
    Month,
}

impl ProjectSpan {
    pub fn from_name(name: &str) -> Option<ProjectSpan> {
        match name {
            "day" => Some(ProjectSpan::Day),
            "week" => Some(ProjectSpan::Week),
            "month" => Some(ProjectSpan::Month),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ProjectSpan::Day => "day",
            ProjectSpan::Week => "week",
            ProjectSpan::Month => "month",
        }
    }

    /// Start (inclusive) and end (exclusive) in ms since epoch, UTC calendar windows.
    pub fn range(self, now_ms: i64) -> (i64, i64) {
        match self {
            ProjectSpan::Day => {
                let from = now_ms - now_ms.rem_euclid(DAY_MS);
                (from, from + DAY_MS)
            }
            ProjectSpan::Week => {
                let from = now_ms - (now_ms - FIRST_MONDAY_MS).rem_euclid(7 * DAY_MS);
                (from, from + 7 * DAY_MS)
            }
            ProjectSpan::Month => {
                let now = Utc
                    .timestamp_millis_opt(now_ms)
                    .single()
                    .unwrap_or_default();
                let (year, month) = (now.year(), now.month());
                let (next_year, next_month) = if month == 12 {
                    (year + 1, 1)
                } else {
                    (year, month + 1)
                };
                let at = |y: i32, m: u32| {
                    Utc.with_ymd_and_hms(y, m, 1, 0, 0, 0)
                        .single()
                        .map_or(0, |t| t.timestamp_millis())
                };
                (at(year, month), at(next_year, next_month))
            }
        }
    }
}

/// A project as the page knows it.
#[derive(Debug, Clone, Copy)]
pub struct ProjectFolder<'a> {
    pub key: &'a str,
    pub folder: &'a str,
    pub folders: &'a [String],
}

/// What one project's sessions spent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Share {
    pub calls: u64,
    pub cost_nano: Option<i64>,
    /// Priced cost of the paid-per-use providers.
    pub paid_nano: i64,
    /// Priced cost of the account providers at list price. Never added to `paid_nano`.
    pub list_nano: i64,
    /// Input + output + cache read + cache write tokens across every provider.
    pub tokens: u64,
    /// Input + output + cache read + cache write tokens of the account providers.
    pub account_tokens: u64,
}

/// One project's row: its share, its jobs, and the split by role and model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectCost {
    pub share: Share,
    /// Distinct jobs (lanes) that made calls in the span; root chats are not jobs.
    pub jobs: u64,
    /// Jobs whose lane finished: lane_runs.state = 'completed' or landed = 1.
    pub finished: u64,
    pub roles: BTreeMap<String, Share>,
    pub models: BTreeMap<String, Share>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectTable {
    pub span: ProjectSpan,
    pub from_ms: i64,
    pub to_ms: i64,
    /// Sum of every row below (projects + None), so the rows always add up to it.
    pub total: Share,
    /// By project key; `None` holds calls no project owns (shown as Other).
    pub projects: BTreeMap<Option<String>, ProjectCost>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Costs {
    /// Oldest first.
    pub bars: Vec<Bar>,
    /// The calls of this UTC day.
    pub today: Bar,
    /// Today's calls by project key. `None` is work outside every project the page knows.
    pub projects: BTreeMap<Option<String>, Share>,
    /// The calls of the bars' span, from the first bar's start to now, by provider. A call with no provider is `unknown`.
    pub providers: BTreeMap<String, Sums>,
}

fn stopped(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed)
}

/// The bars of `span` up to now, and today's totals.
pub fn costs(
    agent_dir: &Path,
    span: Span,
    projects: &[ProjectFolder<'_>],
    cancel: Arc<AtomicBool>,
) -> Result<Costs> {
    anyhow::ensure!(!stopped(&cancel), "cancelled");
    let now_ms = Utc::now().timestamp_millis();
    let midnight = now_ms - now_ms.rem_euclid(DAY_MS);
    let mut found = Costs {
        bars: span
            .slots(now_ms)
            .map(|(from_ms, to_ms)| Bar {
                from_ms,
                to_ms,
                ..Bar::default()
            })
            .collect(),
        today: Bar {
            from_ms: midnight,
            to_ms: midnight + DAY_MS,
            ..Bar::default()
        },
        projects: BTreeMap::new(),
        providers: BTreeMap::new(),
    };
    let settings = global_settings(agent_dir)?;
    anyhow::ensure!(!stopped(&cancel), "cancelled");
    let Some(store) = Location::of(agent_dir, &settings).open_read_only()? else {
        return Ok(found);
    };
    let conn = &store.conn;
    let token = Arc::clone(&cancel);
    conn.progress_handler(1000, Some(move || stopped(&token)))?;
    anyhow::ensure!(!stopped(&cancel), "cancelled");
    fill_bars(conn, span, &mut found.bars)?;
    anyhow::ensure!(!stopped(&cancel), "cancelled");
    fill(conn, &mut found.today)?;
    anyhow::ensure!(!stopped(&cancel), "cancelled");
    let span_from_ms = found.bars.first().map_or(now_ms, |bar| bar.from_ms);
    found.providers = by_provider(conn, span_from_ms, now_ms)?;
    anyhow::ensure!(!stopped(&cancel), "cancelled");

    let by_project = project_shares(
        conn,
        midnight,
        midnight + DAY_MS,
        projects,
        agent_dir,
        &settings,
        &cancel,
    )?;
    found.projects = by_project
        .into_iter()
        .map(|(key, cost)| (key, cost.share))
        .collect();
    Ok(found)
}

/// Every span's project table, in the order of `spans`, from one read of today's calls. The days before today come
/// from `closed_rows`; attribution runs on every call, so each lane's `finished` is current.
pub fn project_costs(
    agent_dir: &Path,
    spans: &[ProjectSpan],
    projects: &[ProjectFolder<'_>],
) -> Result<Vec<ProjectTable>> {
    let now_ms = Utc::now().timestamp_millis();
    let midnight = now_ms - now_ms.rem_euclid(DAY_MS);
    let mut tables: Vec<ProjectTable> = spans
        .iter()
        .map(|&span| {
            let (from_ms, to_ms) = span.range(now_ms);
            ProjectTable {
                span,
                from_ms,
                to_ms,
                total: Share::default(),
                projects: BTreeMap::new(),
            }
        })
        .collect();
    let settings = global_settings(agent_dir)?;
    let Some(store) = Location::of(agent_dir, &settings).open_read_only()? else {
        return Ok(tables);
    };
    let conn = &store.conn;
    // Every span ends at the next midnight or later, so all of today's calls are in each.
    let today = call_groups(conn, midnight, midnight + DAY_MS)?;
    let closed = tables
        .iter()
        .map(|table| closed_rows(conn, table.from_ms, midnight))
        .collect::<Result<Vec<_>>>()?;
    if today.is_empty() && closed.iter().all(|rows| rows.is_empty()) {
        return Ok(tables);
    }
    let archive = open_archive(agent_dir, &settings)?;
    let mut attribution = Attribution::new(archive.as_ref(), projects);
    attribution.prime(closed.iter().flat_map(|rows| rows.iter()).chain(&today))?;
    let cancel = AtomicBool::new(false);
    for (table, rows) in tables.iter_mut().zip(&closed) {
        table.projects = attribution.shares(rows.iter().chain(&today), projects, &cancel)?;
        for cost in table.projects.values() {
            add_share(&mut table.total, &cost.share);
        }
    }
    Ok(tables)
}

fn add_share(target: &mut Share, add: &Share) {
    target.calls += add.calls;
    if let Some(nano) = add.cost_nano {
        target.cost_nano = Some(target.cost_nano.unwrap_or(0) + nano);
    }
    target.paid_nano += add.paid_nano;
    target.list_nano += add.list_nano;
    target.tokens += add.tokens;
    target.account_tokens += add.account_tokens;
}

/// A session's calls on one lane, role and model, as SQL sums them.
struct CallGroup {
    session: String,
    lane: Option<String>,
    role: String,
    model: String,
    calls: i64,
    cost_nano: Option<i64>,
    paid_nano: Option<i64>,
    list_nano: Option<i64>,
    tokens: Option<i64>,
    account_tokens: Option<i64>,
}

/// How long the calls before today are reused. Safety assumption: rows dated before today change only through
/// repricing, copy marking or re-ingest, and each of those shows within this window.
const CLOSED_TTL_SECS: u64 = 300;
const CLOSED_TTL: Duration = Duration::from_secs(CLOSED_TTL_SECS);

/// The calls before today, by (from, midnight), each with the time it was read. Entries of older midnights are dropped.
static CLOSED: Mutex<BTreeMap<(i64, i64), (Instant, Arc<Vec<CallGroup>>)>> =
    Mutex::new(BTreeMap::new());

/// The calls from `from_ms` up to `to_ms`, grouped by session, lane, role and model.
fn call_groups(conn: &Connection, from_ms: i64, to_ms: i64) -> Result<Vec<CallGroup>> {
    // The `+` keeps SQLite on the time index; the session index would walk every call there is.
    let mut statement = conn.prepare(&format!(
        "SELECT +session_id, lane, COALESCE(role,''), \
         COALESCE(NULLIF(model_served,''), model_requested, 'unknown'), COUNT(*), SUM(cost_nano), \
         SUM({}), SUM({}), \
         SUM(COALESCE(input_tokens,0)+COALESCE(output_tokens,0)+COALESCE(cache_read_tokens,0)+COALESCE(cache_write_tokens,0)), \
         SUM({}) FROM call WHERE ts_ms >= ?1 AND ts_ms < ?2 AND copied = 0 GROUP BY 1,2,3,4",
        paid_cost_expr("call.provider")?,
        account_cost_expr("call.provider")?,
        account_tokens_expr("call.provider")?,
    ))?;
    let rows = statement
        .query_map([from_ms, to_ms], |row| {
            Ok(CallGroup {
                session: row.get(0)?,
                lane: row.get(1)?,
                role: row.get(2)?,
                model: row.get(3)?,
                calls: row.get(4)?,
                cost_nano: row.get(5)?,
                paid_nano: row.get(6)?,
                list_nano: row.get(7)?,
                tokens: row.get(8)?,
                account_tokens: row.get(9)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The calls from `from_ms` up to `midnight`, as read within `CLOSED_TTL`.
fn closed_rows(conn: &Connection, from_ms: i64, midnight: i64) -> Result<Arc<Vec<CallGroup>>> {
    let key = (from_ms, midnight);
    let cached = CLOSED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .filter(|(read, _)| read.elapsed() < CLOSED_TTL)
        .map(|(_, rows)| Arc::clone(rows));
    if let Some(rows) = cached {
        return Ok(rows);
    }
    let rows = Arc::new(call_groups(conn, from_ms, midnight)?);
    let mut cache = CLOSED.lock().unwrap_or_else(PoisonError::into_inner);
    cache.retain(|&(_, day), _| day == midnight);
    cache.insert(key, (Instant::now(), Arc::clone(&rows)));
    Ok(rows)
}

/// The session archive, when Frank has written one.
fn open_archive(agent_dir: &Path, settings: &Settings) -> Result<Option<Connection>> {
    let search = settings.get::<SessionSearchSettings>();
    let archive_path = session_archive::archive_path(agent_dir, search.archive_path.as_deref())?;
    if !archive_path.try_exists()? {
        return Ok(None);
    }
    Ok(Some(session_archive::open_read_only_at(
        &archive_path,
        search.archive_read_busy_timeout_ms,
    )?))
}

/// What turns calls into projects: the archive and project lookups and each session's answer. Built once per read, so
/// every span of that read shares the answers.
struct Attribution<'a> {
    index: Option<ArchiveLookup<'a>>,
    lookup: ProjectLookup,
    cache: HashMap<(String, Option<String>), SessionProject>,
}

impl<'a> Attribution<'a> {
    fn new(archive: Option<&'a Connection>, projects: &[ProjectFolder<'_>]) -> Self {
        Self {
            index: archive.map(ArchiveLookup::new),
            lookup: ProjectLookup::new(projects),
            cache: HashMap::new(),
        }
    }

    /// Loads, in one query, the lanes of `rows` that `lane_runs` no longer holds.
    fn prime<'r>(&mut self, rows: impl IntoIterator<Item = &'r CallGroup>) -> Result<()> {
        match &mut self.index {
            Some(index) => index.prime(rows.into_iter().filter_map(|row| row.lane.clone())),
            None => Ok(()),
        }
    }

    /// The project shares of `rows`, each session looked up once across the whole read.
    fn shares<'r>(
        &mut self,
        rows: impl IntoIterator<Item = &'r CallGroup>,
        projects: &[ProjectFolder<'_>],
        cancel: &AtomicBool,
    ) -> Result<BTreeMap<Option<String>, ProjectCost>> {
        let Attribution {
            index,
            lookup,
            cache,
        } = self;
        let mut found: BTreeMap<Option<String>, ProjectCost> = BTreeMap::new();
        let mut lanes: HashMap<Option<String>, HashMap<String, bool>> = HashMap::new();
        for row in rows {
            anyhow::ensure!(!stopped(cancel), "cancelled");
            let cache_key = (row.session.clone(), row.lane.clone());
            let info = match cache.get(&cache_key) {
                Some(info) => info.clone(),
                None => {
                    let info = match index.as_mut() {
                        Some(index) => session_project(
                            index,
                            &row.session,
                            row.lane.as_deref(),
                            projects,
                            lookup,
                        )?,
                        None => SessionProject {
                            key: None,
                            finished: false,
                        },
                    };
                    cache.insert(cache_key, info.clone());
                    info
                }
            };
            let row_share = Share {
                calls: u64::try_from(row.calls)?,
                cost_nano: row.cost_nano,
                paid_nano: row.paid_nano.unwrap_or(0),
                list_nano: row.list_nano.unwrap_or(0),
                tokens: row.tokens.and_then(|n| u64::try_from(n).ok()).unwrap_or(0),
                account_tokens: row
                    .account_tokens
                    .and_then(|n| u64::try_from(n).ok())
                    .unwrap_or(0),
            };
            let cost = found.entry(info.key.clone()).or_default();
            add_share(&mut cost.share, &row_share);
            let role = if row.role.is_empty() {
                "unknown".to_owned()
            } else {
                row.role.clone()
            };
            add_share(&mut cost.roles.entry(role).or_default(), &row_share);
            add_share(
                &mut cost.models.entry(row.model.clone()).or_default(),
                &row_share,
            );
            if let Some(lane) = row.lane.as_deref().filter(|lane| !lane.is_empty()) {
                let by_lane = lanes.entry(info.key).or_default();
                let done = by_lane.entry(lane.to_owned()).or_insert(false);
                *done |= info.finished;
            }
        }
        for (key, by_lane) in lanes {
            let cost = found.entry(key).or_default();
            cost.jobs = u64::try_from(by_lane.len())?;
            cost.finished = u64::try_from(by_lane.values().filter(|&&done| done).count())?;
        }
        Ok(found)
    }
}

/// The project shares of the calls from `from_ms` up to `to_ms`, the attribution `costs()` shows for today.
fn project_shares(
    conn: &Connection,
    from_ms: i64,
    to_ms: i64,
    projects: &[ProjectFolder<'_>],
    agent_dir: &Path,
    settings: &Settings,
    cancel: &AtomicBool,
) -> Result<BTreeMap<Option<String>, ProjectCost>> {
    let rows = call_groups(conn, from_ms, to_ms)?;
    anyhow::ensure!(!stopped(cancel), "cancelled");
    if rows.is_empty() {
        return Ok(BTreeMap::new());
    }
    let archive = open_archive(agent_dir, settings)?;
    let mut attribution = Attribution::new(archive.as_ref(), projects);
    attribution.prime(&rows)?;
    attribution.shares(&rows, projects, cancel)
}

/// The sums of the calls from `since_ms` up to `until_ms` by provider key, `unknown` for a call with none.
fn by_provider(conn: &Connection, since_ms: i64, until_ms: i64) -> Result<BTreeMap<String, Sums>> {
    let filter = Filter {
        since_ms: Some(since_ms),
        until_ms: Some(until_ms),
        ..Filter::default()
    };
    // Match the metrics report's whole UTC days and partial edges, summing only what Sums displays.
    let day = 86_400_000i64;
    let floor_day = |t: i64| t - t.rem_euclid(day);
    let first = floor_day(since_ms.saturating_sub(1)) + day;
    let end = floor_day(until_ms);
    let mut arms = Vec::new();
    let mut values = Vec::new();
    let call_arm = || {
        format!(
            "SELECT call.provider AS key, COUNT(*) AS calls, \
             COALESCE(SUM(call.input_tokens), 0) AS input, COALESCE(SUM(call.output_tokens), 0) AS output, \
             COALESCE(SUM(call.cache_read_tokens), 0) AS cache_read, \
             COALESCE(SUM(call.cache_write_tokens), 0) AS cache_write, \
             COALESCE(SUM(call.cost_nano), 0) AS cost_nano, COUNT(call.cost_nano) AS priced \
             FROM call WHERE call.copied = 0 AND call.ts_ms >= ? AND call.ts_ms < ? GROUP BY 1",
        )
    };
    if first < end {
        arms.push(
            "SELECT rollup.provider AS key, COALESCE(SUM(rollup.calls), 0) AS calls, \
             COALESCE(SUM(rollup.input_tokens), 0) AS input, COALESCE(SUM(rollup.output_tokens), 0) AS output, \
             COALESCE(SUM(rollup.cache_read_tokens), 0) AS cache_read, \
             COALESCE(SUM(rollup.cache_write_tokens), 0) AS cache_write, \
             COALESCE(SUM(rollup.cost_nano), 0) AS cost_nano, \
             COALESCE(SUM(rollup.calls - rollup.unknown_cost), 0) AS priced \
             FROM rollup WHERE rollup.structure_revision = ? \
             AND rollup.bucket_ms >= ? AND rollup.bucket_ms < ? GROUP BY 1".to_owned(),
        );
        values.extend([metrics::structure_revision(), first, end]);
        if since_ms < first {
            arms.push(call_arm());
            values.extend([since_ms, first]);
        }
        if until_ms > end {
            arms.push(call_arm());
            values.extend([end, until_ms]);
        }
    } else {
        arms.push(call_arm());
        values.extend([since_ms, until_ms]);
    }
    let sql = format!(
        "SELECT key, COALESCE(SUM(calls), 0), COALESCE(SUM(input), 0), COALESCE(SUM(output), 0), \
         COALESCE(SUM(cache_read), 0), COALESCE(SUM(cache_write), 0), COALESCE(SUM(cost_nano), 0), \
         COALESCE(SUM(priced), 0) FROM ({}) GROUP BY 1 ORDER BY 1",
        arms.join(" UNION ALL "),
    );
    let mut statement = conn.prepare(&sql)?;
    let mut rows = match values.as_slice() {
        [a, b] => statement.query([*a, *b])?,
        [a, b, c] => statement.query([*a, *b, *c])?,
        [a, b, c, d, e] => statement.query([*a, *b, *c, *d, *e])?,
        [a, b, c, d, e, f, g] => statement.query([*a, *b, *c, *d, *e, *f, *g])?,
        _ => unreachable!(),
    };
    let mut groups = Vec::new();
    while let Some(row) = rows.next()? {
        let key: Option<String> = row.get(0)?;
        let calls = u64::try_from(row.get::<_, i64>(1)?)?;
        let input = u64::try_from(row.get::<_, i64>(2)?)?;
        let output = u64::try_from(row.get::<_, i64>(3)?)?;
        let cache_read = u64::try_from(row.get::<_, i64>(4)?)?;
        let cache_write = u64::try_from(row.get::<_, i64>(5)?)?;
        let cost_nano: i64 = row.get(6)?;
        let priced = row.get::<_, i64>(7)? > 0;
        let kind = key
            .as_deref()
            .map(kind_of)
            .transpose()?
            .unwrap_or(ProviderKind::Unknown);
        groups.push(Group {
            key,
            totals: Totals {
                calls,
                input,
                output,
                cache_read,
                cache_write,
                cost_nano,
                cost_source: if priced {
                    CostSourceMix::Mixed
                } else {
                    CostSourceMix::NonePriced
                },
                paid_cost_nano: if kind == ProviderKind::Paid {
                    cost_nano
                } else {
                    0
                },
                list_cost_nano: if kind == ProviderKind::Account {
                    cost_nano
                } else {
                    0
                },
                account_tokens: if kind == ProviderKind::Account {
                    input + output + cache_read + cache_write
                } else {
                    0
                },
                ..Totals::default()
            },
        });
    }
    let mut report = Report {
        source: ReadSource::Rollup,
        totals: Totals::default(),
        groups,
    };
    attach_account_use(conn, &filter, Some(GroupBy::Provider), &mut report, false)?;
    Ok(report
        .groups
        .iter()
        .map(|group| {
            let provider = group.key.clone().unwrap_or_else(|| "unknown".to_owned());
            (provider, Sums::of(&group.totals))
        })
        .collect())
}

/// The chart needs the cost split but not the account estimates that today's model table shows.
fn fill_bars(conn: &Connection, span: Span, bars: &mut [Bar]) -> Result<()> {
    if bars.is_empty() {
        return Ok(());
    }
    let first = bars[0].from_ms;
    let width = bars[0].to_ms - first;
    let last_end = bars[bars.len() - 1].to_ms;
    let (sql, params) = match span {
        Span::Day | Span::Week => (
            "SELECT (rollup.bucket_ms - ?1) / ?2 AS slot, \
             CASE WHEN rollup.model_served = '' THEN NULL ELSE rollup.model_served END AS model, \
             rollup.provider AS provider, COALESCE(SUM(rollup.calls), 0), \
             COALESCE(SUM(rollup.input_tokens), 0), COALESCE(SUM(rollup.output_tokens), 0), \
             COALESCE(SUM(rollup.cache_read_tokens), 0), COALESCE(SUM(rollup.cache_write_tokens), 0), \
             COALESCE(SUM(rollup.cost_nano), 0), COALESCE(SUM(rollup.calls - rollup.unknown_cost), 0) \
             FROM rollup WHERE rollup.structure_revision = ?4 \
             AND rollup.bucket_ms >= ?1 AND rollup.bucket_ms < ?3 GROUP BY 1, 2, 3 ORDER BY 1, 2, 3",
            vec![first, width, last_end, metrics::structure_revision()],
        ),
        Span::HalfDay => return fill_half_days(conn, bars),
        Span::Hour => (
            "SELECT (call.ts_ms - ?1) / ?2 AS slot, \
             COALESCE(call.model_served, call.model_requested) AS model, call.provider AS provider, COUNT(*), \
             COALESCE(SUM(call.input_tokens), 0), COALESCE(SUM(call.output_tokens), 0), \
             COALESCE(SUM(call.cache_read_tokens), 0), COALESCE(SUM(call.cache_write_tokens), 0), \
             COALESCE(SUM(call.cost_nano), 0), COUNT(call.cost_nano) \
             FROM call WHERE call.copied = 0 AND call.ts_ms >= ?1 AND call.ts_ms < ?3 \
             GROUP BY 1, 2, 3 ORDER BY 1, 2, 3",
            vec![first, width, last_end],
        ),
    };
    let mut statement = conn.prepare(sql)?;
    let mut rows = if params.len() == 4 {
        statement.query([params[0], params[1], params[2], params[3]])?
    } else {
        statement.query([params[0], params[1], params[2]])?
    };
    let mut totals = vec![Sums::default(); bars.len()];
    while let Some(row) = rows.next()? {
        let slot_i: i64 = row.get(0)?;
        let slot = usize::try_from(slot_i)?;
        anyhow::ensure!(slot < bars.len(), "invalid cost bar slot {slot}");
        let model = row
            .get::<_, Option<String>>(1)?
            .unwrap_or_else(|| "unknown".to_owned());
        let provider: String = row.get(2)?;
        let calls = u64::try_from(row.get::<_, i64>(3)?)?;
        let input = u64::try_from(row.get::<_, i64>(4)?)?;
        let output = u64::try_from(row.get::<_, i64>(5)?)?;
        let cache_read = u64::try_from(row.get::<_, i64>(6)?)?;
        let cache_write = u64::try_from(row.get::<_, i64>(7)?)?;
        let cost_nano: i64 = row.get(8)?;
        let priced_count: i64 = row.get(9)?;
        let kind = kind_of(&provider)?;
        let sums = Sums {
            calls,
            cost_nano: (priced_count > 0).then_some(cost_nano),
            sent: input,
            written: output,
            reused: cache_read,
            saved: cache_write,
            paid_nano: if kind == ProviderKind::Paid {
                cost_nano
            } else {
                0
            },
            list_nano: if kind == ProviderKind::Account {
                cost_nano
            } else {
                0
            },
            account_tokens: if kind == ProviderKind::Account {
                input + output + cache_read + cache_write
            } else {
                0
            },
            account_use: Vec::new(),
        };
        add_into(bars[slot].models.entry(model).or_default(), &sums);
        add_into(&mut totals[slot], &sums);
    }
    for (bar, total) in bars.iter_mut().zip(totals) {
        bar.total = total;
    }
    Ok(())
}

// Keep the seven SQL aggregates together until subtraction, before merging providers or pricing.
type HalfRows = BTreeMap<(Option<String>, String), [i64; 7]>;

fn afternoon(mut day: HalfRows, morning: &HalfRows) -> Option<HalfRows> {
    if day.is_empty() {
        return None;
    }
    // The rollup folds missing and empty model names together. Only calls can distinguish them.
    if day.keys().any(|(model, _)| model.is_none()) {
        return None;
    }
    for (key, values) in morning {
        if key.0.as_deref() == Some("") {
            return None;
        }
        // A missing key (including an entirely missing day) would give a negative call count.
        let remaining = day.get_mut(key)?;
        for (total, part) in remaining.iter_mut().zip(values) {
            *total = total.checked_sub(*part)?;
        }
    }
    if day.values().any(|values| {
        [0, 1, 2, 3, 4, 6]
            .into_iter()
            .any(|index| values[index] < 0)
    }) {
        return None;
    }
    day.retain(|_, values| values[0] != 0);
    Some(day)
}

fn add_half(bar: &mut Bar, total: &mut Sums, rows: &HalfRows) -> Result<()> {
    for ((model, provider), &values) in rows {
        let [
            calls,
            input,
            output,
            cache_read,
            cache_write,
            cost_nano,
            priced,
        ] = values;
        let calls = u64::try_from(calls)?;
        let input = u64::try_from(input)?;
        let output = u64::try_from(output)?;
        let cache_read = u64::try_from(cache_read)?;
        let cache_write = u64::try_from(cache_write)?;
        let priced = u64::try_from(priced)?;
        let kind = kind_of(provider)?;
        let sums = Sums {
            calls,
            cost_nano: (priced > 0).then_some(cost_nano),
            sent: input,
            written: output,
            reused: cache_read,
            saved: cache_write,
            paid_nano: if kind == ProviderKind::Paid {
                cost_nano
            } else {
                0
            },
            list_nano: if kind == ProviderKind::Account {
                cost_nano
            } else {
                0
            },
            account_tokens: if kind == ProviderKind::Account {
                input + output + cache_read + cache_write
            } else {
                0
            },
            account_use: Vec::new(),
        };
        let model = model.as_deref().unwrap_or("unknown").to_owned();
        add_into(bar.models.entry(model).or_default(), &sums);
        add_into(total, &sums);
    }
    Ok(())
}

fn fill_half_days(conn: &Connection, bars: &mut [Bar]) -> Result<()> {
    let mut days: BTreeMap<i64, [Option<usize>; 2]> = BTreeMap::new();
    for (slot, bar) in bars.iter().enumerate() {
        let day = bar.from_ms - bar.from_ms.rem_euclid(DAY_MS);
        let half = ((bar.from_ms - day) / (DAY_MS / 2)) as usize;
        days.entry(day).or_default()[half] = Some(slot);
    }

    // A concurrent index update must not change the day between reading it and its morning.
    let snapshot = conn.unchecked_transaction()?;
    let mut rollups = BTreeMap::<i64, HalfRows>::new();
    let mut paired = days.iter().filter_map(|(&day, halves)| match halves {
        [Some(_), Some(_)] => Some(day),
        _ => None,
    });
    if let Some(first) = paired.next() {
        let last = paired.next_back().unwrap_or(first);
        let mut statement = snapshot.prepare(
            "SELECT rollup.bucket_ms, CASE WHEN rollup.model_served = '' THEN NULL ELSE rollup.model_served END, \
             rollup.provider, COALESCE(SUM(rollup.calls), 0), \
             COALESCE(SUM(rollup.input_tokens), 0), COALESCE(SUM(rollup.output_tokens), 0), \
             COALESCE(SUM(rollup.cache_read_tokens), 0), COALESCE(SUM(rollup.cache_write_tokens), 0), \
             COALESCE(SUM(rollup.cost_nano), 0), COALESCE(SUM(rollup.calls - rollup.unknown_cost), 0) \
             FROM rollup WHERE rollup.structure_revision = ? \
             AND rollup.bucket_ms >= ? AND rollup.bucket_ms < ? GROUP BY 1, 2, 3 ORDER BY 1, 2, 3",
        )?;
        let mut rows = statement.query([metrics::structure_revision(), first, last + DAY_MS])?;
        while let Some(row) = rows.next()? {
            let day = row.get::<_, i64>(0)?;
            rollups.entry(day).or_default().insert(
                (row.get(1)?, row.get(2)?),
                [
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                ],
            );
        }
    }

    let mut statement = snapshot.prepare(
        "SELECT COALESCE(call.model_served, call.model_requested), call.provider, COUNT(*), \
         COALESCE(SUM(call.input_tokens), 0), COALESCE(SUM(call.output_tokens), 0), \
         COALESCE(SUM(call.cache_read_tokens), 0), COALESCE(SUM(call.cache_write_tokens), 0), \
         COALESCE(SUM(call.cost_nano), 0), COUNT(call.cost_nano) \
         FROM call WHERE call.copied = 0 AND call.ts_ms >= ?1 AND call.ts_ms < ?2 \
         GROUP BY 1, 2 ORDER BY 1, 2",
    )?;
    let mut direct = |bar: &Bar| -> Result<HalfRows> {
        let mut rows = statement.query([bar.from_ms, bar.to_ms])?;
        let mut groups = HalfRows::new();
        while let Some(row) = rows.next()? {
            groups.insert(
                (row.get(0)?, row.get(1)?),
                [
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ],
            );
        }
        Ok(groups)
    };
    let mut totals = vec![Sums::default(); bars.len()];
    for (day, halves) in days {
        let mut slots = halves.into_iter().flatten();
        let Some(first) = slots.next() else { continue };
        let rows = direct(&bars[first])?;
        add_half(&mut bars[first], &mut totals[first], &rows)?;
        if let Some(second) = slots.next() {
            let remaining = match rollups
                .remove(&day)
                .and_then(|day_rows| afternoon(day_rows, &rows))
            {
                Some(derived) => derived,
                None => direct(&bars[second])?,
            };
            add_half(&mut bars[second], &mut totals[second], &remaining)?;
        }
    }
    for (bar, total) in bars.iter_mut().zip(totals) {
        bar.total = total;
    }
    Ok(())
}

fn fill(conn: &Connection, bar: &mut Bar) -> Result<()> {
    let filter = Filter {
        since_ms: Some(bar.from_ms),
        until_ms: Some(bar.to_ms),
        ..Filter::default()
    };
    let report = metrics::report(conn, &filter, Some(GroupBy::Model), false)?;
    bar.total = Sums::of(&report.totals);
    bar.models = report
        .groups
        .iter()
        .map(|group| {
            let model = group.key.clone().unwrap_or_else(|| "unknown".to_owned());
            (model, Sums::of(&group.totals))
        })
        .collect();
    Ok(())
}

#[derive(Clone)]
struct SessionProject {
    key: Option<String>,
    finished: bool,
}

#[derive(Clone)]
struct LaneRow {
    lane: String,
    transcript: String,
    target_repo: Option<String>,
    parent: Option<String>,
    state: Option<String>,
    landed: i64,
}

macro_rules! lane_row {
    ($row:expr) => {
        LaneRow {
            lane: $row.get(0)?,
            transcript: $row.get(1)?,
            target_repo: $row.get(2)?,
            parent: $row.get(3)?,
            state: $row.get(4)?,
            landed: $row.get::<_, Option<i64>>(5)?.unwrap_or(0),
        }
    };
}

struct ArchiveLookup<'a> {
    archive: &'a Connection,
    by_lane: HashMap<String, Option<LaneRow>>,
    by_session: HashMap<String, Option<LaneRow>>,
    by_transcript: HashMap<String, Option<LaneRow>>,
    path_by_session: HashMap<String, Option<String>>,
    replaced: HashMap<String, LaneRow>,
}

impl<'a> ArchiveLookup<'a> {
    fn new(archive: &'a Connection) -> Self {
        Self {
            archive,
            by_lane: HashMap::new(),
            by_session: HashMap::new(),
            by_transcript: HashMap::new(),
            path_by_session: HashMap::new(),
            replaced: HashMap::new(),
        }
    }

    fn prime(&mut self, lanes: impl IntoIterator<Item = String>) -> Result<()> {
        let mut missing: Vec<String> = Vec::new();
        for lane in lanes {
            if self.lane_by_lane(&lane)?.is_none() {
                missing.push(lane);
            }
        }
        missing.sort();
        missing.dedup();
        if missing.is_empty() {
            return Ok(());
        }
        let has_backup: bool = self
            .archive
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master \
                 WHERE type = 'table' AND name = 'lane_runs_twins_backup')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);
        if !has_backup {
            return Ok(());
        }
        let json = format!(
            "[{}]",
            missing
                .iter()
                .map(|lane| format!("\"{}\"", lane.replace('\\', "\\\\").replace('"', "\\\"")))
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut statement = self.archive.prepare_cached(
            "SELECT lane, transcript, target_repo, parent, state, landed \
             FROM lane_runs_twins_backup WHERE lane IN (SELECT value FROM json_each(?1)) \
             ORDER BY updated_at_ms DESC",
        )?;
        let rows = statement.query_map([json], |row| Ok(lane_row!(row)))?;
        for row in rows {
            let row = row?;
            self.replaced.entry(row.lane.clone()).or_insert(row);
        }
        Ok(())
    }

    fn lane_by_lane(&mut self, lane: &str) -> Result<Option<LaneRow>> {
        if let Some(hit) = self.by_lane.get(lane) {
            return Ok(hit.clone());
        }
        let mut statement = self.archive.prepare_cached(
            "SELECT lane, transcript, target_repo, parent, state, landed \
             FROM lane_runs WHERE lane = ?1",
        )?;
        let row = statement
            .query_map([lane], |row| Ok(lane_row!(row)))?
            .next()
            .transpose()?;
        self.by_lane.insert(lane.to_owned(), row.clone());
        Ok(row)
    }

    fn lane_by_session(&mut self, session: &str) -> Result<Option<LaneRow>> {
        if let Some(hit) = self.by_session.get(session) {
            return Ok(hit.clone());
        }
        let mut statement = self.archive.prepare_cached(
            "SELECT lane, transcript, target_repo, parent, state, landed \
             FROM lane_runs WHERE session_id = ?1 ORDER BY updated_at_ms DESC LIMIT 1",
        )?;
        let row = statement
            .query_map([session], |row| Ok(lane_row!(row)))?
            .next()
            .transpose()?;
        self.by_session.insert(session.to_owned(), row.clone());
        Ok(row)
    }

    fn lane_by_transcript(&mut self, transcript: &str) -> Result<Option<LaneRow>> {
        if let Some(hit) = self.by_transcript.get(transcript) {
            return Ok(hit.clone());
        }
        let mut statement = self.archive.prepare_cached(
            "SELECT lane, transcript, target_repo, parent, state, landed \
             FROM lane_runs WHERE transcript = ?1 ORDER BY updated_at_ms DESC LIMIT 1",
        )?;
        let row = statement
            .query_map([transcript], |row| Ok(lane_row!(row)))?
            .next()
            .transpose()?;
        self.by_transcript.insert(transcript.to_owned(), row.clone());
        Ok(row)
    }

    fn path_by_session(&mut self, session: &str) -> Result<Option<String>> {
        if let Some(hit) = self.path_by_session.get(session) {
            return Ok(hit.clone());
        }
        let mut statement = self
            .archive
            .prepare_cached("SELECT path FROM archived_file WHERE session_id = ?1 LIMIT 1")?;
        let path = statement
            .query_map([session], |row| row.get::<_, String>(0))?
            .next()
            .transpose()?;
        self.path_by_session.insert(session.to_owned(), path.clone());
        Ok(path)
    }

    fn replaced(&self, lane: &str) -> Option<LaneRow> {
        self.replaced.get(lane).cloned()
    }
}

struct ProjectLookup {
    wire: Vec<crate::project::Project>,
    workspaces: HashMap<String, String>,
}

impl ProjectLookup {
    fn new(projects: &[ProjectFolder<'_>]) -> Self {
        let wire = projects
            .iter()
            .map(|pf| crate::project::Project {
                folder: pf.folder.to_owned(),
                folders: pf.folders.to_vec(),
                name: None,
            })
            .collect();
        let mut workspaces = HashMap::new();
        for pf in projects {
            for folder in pf.folders.iter().map(String::as_str).chain([pf.folder]) {
                workspaces
                    .entry(session_folder(folder))
                    .or_insert_with(|| pf.folder.to_owned());
                let worktrees = Path::new(folder).join(DOT_GIT).join("worktrees");
                if let Ok(entries) = std::fs::read_dir(worktrees) {
                    for entry in entries.flatten() {
                        if let Ok(text) = std::fs::read_to_string(entry.path().join("gitdir")) {
                            if let Some(worktree) = Path::new(text.trim()).parent() {
                                workspaces
                                    .entry(session_folder(&worktree.to_string_lossy()))
                                    .or_insert_with(|| pf.folder.to_owned());
                            }
                        }
                    }
                }
            }
        }
        Self { wire, workspaces }
    }
}

enum Candidate {
    Path(String),
    Workspace(String),
}

/// The project a session's work belongs to, and whether its lane finished.
fn session_project(
    index: &mut ArchiveLookup<'_>,
    session: &str,
    lane_name: Option<&str>,
    projects: &[ProjectFolder<'_>],
    lookup: &ProjectLookup,
) -> Result<SessionProject> {
    let (transcript, lane): (String, Option<LaneRow>) = match index.lane_by_session(session)? {
        Some(own) => (own.transcript.clone(), Some(own)),
        None => {
            // A relayed call records the peer's session digest and the holder's mirror lane id;
            // the mirror's lane_runs row keys its stub session as `lane:<id>`.
            let mirror = match lane_name.filter(|name| !name.is_empty()) {
                Some(name) => index.lane_by_lane(name)?,
                None => None,
            };
            if let Some(mirror) = mirror {
                (mirror.transcript.clone(), Some(mirror))
            } else {
                let Some(path) = index.path_by_session(session)? else {
                    return Ok(SessionProject {
                        key: None,
                        finished: false,
                    });
                };
                let by_transcript = index.lane_by_transcript(&path)?;
                (path, by_transcript)
            }
        }
    };

    let mut candidates = Vec::new();
    push_candidates(&mut candidates, lane.as_ref(), &transcript);
    // A revived lane reuses its predecessor's session digest, and upsert moves the earlier
    // lane_runs row to lane_runs_twins_backup. Take finished from the recorded lane's own row
    // when it names one (live or backed up); a task child's metrics alias is `{session}#{child}`,
    // not a lane id, so its finished state comes from the session's resolved row.
    let is_finished =
        |row: &LaneRow| row.state.as_deref() == Some("completed") || row.landed == 1;
    let finished = match lane_name.filter(|name| !name.is_empty()) {
        Some(name) => {
            if let Some(row) = index.lane_by_lane(name)? {
                is_finished(&row)
            } else if let Some(row) = index.replaced(name) {
                is_finished(&row)
            } else if name.contains('#') {
                lane.as_ref().is_some_and(is_finished)
            } else {
                false
            }
        }
        None => lane.as_ref().is_some_and(is_finished),
    };

    let mut parent = lane.as_ref().and_then(|row| row.parent.clone());
    let mut visited = HashSet::new();
    while let Some(name) = parent {
        if !visited.insert(name.clone()) {
            break;
        }
        match index.lane_by_lane(&name)? {
            Some(row) => {
                push_candidates(&mut candidates, Some(&row), &row.transcript);
                parent = row.parent.clone();
            }
            None => break,
        }
    }

    let key = key_from_candidates(&candidates, projects, lookup);
    Ok(SessionProject { key, finished })
}

fn push_candidates(out: &mut Vec<Candidate>, row: Option<&LaneRow>, transcript: &str) {
    if let Some(target) = row
        .and_then(|row| row.target_repo.as_deref())
        .filter(|target| Path::new(target).is_absolute())
    {
        out.push(Candidate::Path(target.to_owned()));
    }
    if let Some(workspace) = workspace_component(transcript) {
        out.push(Candidate::Workspace(workspace));
    }
}

/// A transcript path component `--Users-<user>-Projects-active-frank--` names the session's folder.
fn workspace_component(transcript: &str) -> Option<String> {
    Path::new(transcript)
        .components()
        .filter_map(|part| part.as_os_str().to_str())
        .find(|part| part.len() > 4 && part.starts_with("--") && part.ends_with("--"))
        .map(str::to_owned)
}

fn key_from_candidates(
    candidates: &[Candidate],
    projects: &[ProjectFolder<'_>],
    lookup: &ProjectLookup,
) -> Option<String> {
    for candidate in candidates {
        match candidate {
            Candidate::Workspace(workspace) => {
                let folder = lookup
                    .workspaces
                    .get(workspace)
                    .cloned()
                    .or_else(|| tail_workspace_match(workspace, projects))
                    .or_else(|| workspace_descendant_match(workspace, projects));
                if let Some(key) =
                    folder.and_then(|folder| key_for_folder(&folder, projects, &lookup.wire))
                {
                    return Some(key);
                }
            }
            Candidate::Path(path) => {
                let folder = if Path::new(path).exists() {
                    worktree_checkout(path).unwrap_or_else(|| path.clone())
                } else {
                    path.clone()
                };
                if let Some(key) = key_for_folder(&folder, projects, &lookup.wire) {
                    return Some(key);
                }
                if let Some(folder) = tail_path_match(path, projects) {
                    if let Some(key) = key_for_folder(&folder, projects, &lookup.wire) {
                        return Some(key);
                    }
                }
            }
        }
    }
    None
}

fn key_for_folder(
    folder: &str,
    projects: &[ProjectFolder<'_>],
    wire: &[crate::project::Project],
) -> Option<String> {
    let (canonical, _) = crate::project::resolve_project(folder, None, wire);
    projects
        .iter()
        .find(|pf| pf.folder == canonical || pf.folders.iter().any(|f| f == &canonical))
        .map(|pf| pf.key.to_owned())
}

/// The main checkout behind a worktree's `.git` file, else `None`.
fn worktree_checkout(candidate: &str) -> Option<String> {
    let dir = Path::new(candidate);
    let dot_git = dir.join(DOT_GIT);
    if !dot_git.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(dot_git).ok()?;
    let line = text.lines().find(|line| line.starts_with("gitdir:"))?;
    let raw = Path::new(line["gitdir:".len()..].trim());
    let gitdir = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        dir.join(raw)
    };
    let common = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(text) => {
            let raw = Path::new(text.trim());
            if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                gitdir.join(raw)
            }
        }
        Err(_) => gitdir,
    };
    std::fs::canonicalize(common)
        .ok()?
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
}

fn normal_parts(path: &str) -> Vec<String> {
    Path::new(path)
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

/// A peer machine's path with the same trailing folder components (at least two, longest match).
fn tail_path_match(candidate: &str, projects: &[ProjectFolder<'_>]) -> Option<String> {
    let parts = normal_parts(candidate);
    let mut best: Option<(usize, String)> = None;
    for pf in projects {
        for folder in pf.folders.iter().map(String::as_str).chain([pf.folder]) {
            let own = normal_parts(folder);
            let matched = parts
                .iter()
                .rev()
                .zip(own.iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            if matched >= 2 && best.as_ref().is_none_or(|(n, _)| matched > *n) {
                best = Some((matched, pf.folder.to_owned()));
            }
        }
    }
    best.map(|(_, folder)| folder)
}

/// A peer machine's encoded session folder with the same trailing path components joined by `-`.
fn tail_workspace_match(candidate: &str, projects: &[ProjectFolder<'_>]) -> Option<String> {
    let mut longest = 0;
    for pf in projects {
        for folder in pf.folders.iter().map(String::as_str).chain([pf.folder]) {
            longest = longest.max(normal_parts(folder).len());
        }
    }
    for count in (2..=longest).rev() {
        for pf in projects {
            for folder in pf.folders.iter().map(String::as_str).chain([pf.folder]) {
                let own = normal_parts(folder);
                if own.len() >= count {
                    let tail = own[own.len() - count..].join("-");
                    if candidate.ends_with(&format!("-{tail}--")) {
                        return Some(pf.folder.to_owned());
                    }
                }
            }
        }
    }
    None
}

/// An encoded session folder below a project's folder, joined by `-` (a `/` separator); longest folder wins.
fn workspace_descendant_match(candidate: &str, projects: &[ProjectFolder<'_>]) -> Option<String> {
    let inner = candidate.strip_prefix("--")?.strip_suffix("--")?;
    let mut best: Option<(usize, String)> = None;
    for pf in projects {
        for folder in pf.folders.iter().map(String::as_str).chain([pf.folder]) {
            let encoded = session_folder(folder);
            let Some(folder_inner) = encoded
                .strip_prefix("--")
                .and_then(|s| s.strip_suffix("--"))
            else {
                continue;
            };
            if inner.starts_with(&format!("{folder_inner}-"))
                && best
                    .as_ref()
                    .is_none_or(|(len, _)| folder_inner.len() > *len)
            {
                best = Some((folder_inner.len(), pf.folder.to_owned()));
            }
        }
    }
    best.map(|(_, folder)| folder)
}

/// The name of the folder that holds a project's transcripts, as `default_session_dir` in frank-session writes it.
fn session_folder(folder: &str) -> String {
    let inner = folder.strip_prefix(['/', '\\']).unwrap_or(folder);
    format!("--{}--", inner.replace(['/', '\\', ':'], "-"))
}

/// How a window will end at the pace of the last hours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    UsedUp,
    RunsOut,
    /// It lasts until it starts again.
    Enough,
    /// There is too little to read a pace from.
    Early,
}

/// Which window of an account this is: the short one, the week, the month, or another Frank reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    Short,
    Week,
    Month,
    Other,
}

/// One window of an allowance, such as its week.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub name: String,
    pub kind: WindowKind,
    /// Percent left. `None` when the window started again after Frank last read it, so the figure is not known.
    pub left: Option<f64>,
    pub pace: Pace,
    /// Given only with `Pace::RunsOut`.
    pub runs_out_ms: Option<i64>,
    pub starts_again_ms: Option<i64>,
    /// When Frank read this window's figures.
    pub as_of_ms: i64,
}

/// One subscription: its provider in plain words, and its account's name as the side panel shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Allowance {
    pub name: String,
    pub provider: String,
    /// The window that stops the work first comes first. Empty when Frank cannot read this one.
    pub windows: Vec<Window>,
    /// When `accounts.toml` disables this account until, while that time is still in the future.
    pub disabled_until_ms: Option<i64>,
}

/// Every allowance Frank has now, in provider order. The name is the side panel's: `account_name` of the account,
/// over the labels of the allowances on this page.
pub fn allowances(agent_dir: &Path) -> Result<Vec<Allowance>> {
    let settings = global_settings(agent_dir)?;
    let loaded = accounts::load(agent_dir, accounts::auth_dir(settings.auth_dir.as_deref()))?;
    let held: failures::HeldAccounts = loaded
        .file
        .accounts
        .iter()
        .map(|account| (account.provider.clone(), account.label.clone()))
        .collect();
    let now_ms = Utc::now().timestamp_millis();
    let disabled: HashMap<(String, String), i64> = loaded
        .file
        .accounts
        .iter()
        .filter(|account| account.is_disabled_at(u64::try_from(now_ms).unwrap_or(0)))
        .filter_map(|account| {
            account.disabled_until.as_ref().map(|until| {
                (
                    (account.provider.clone(), account.label.clone()),
                    until.timestamp_millis(),
                )
            })
        })
        .collect();
    let mut found: BTreeMap<String, BTreeMap<String, Vec<Window>>> = BTreeMap::new();
    for account in &loaded.file.accounts {
        if accounts::usage::polls_account(account) {
            found
                .entry(account.provider.clone())
                .or_default()
                .entry(account.label.clone())
                .or_default();
        }
    }
    if let Some(store) = Location::of(agent_dir, &settings).open_read_only()? {
        let lookback_ms =
            i64::from(settings.get::<AccountsSettings>().forecast_lookback_mins) * MINUTE_MS;
        for (provider, label, window) in windows(&store.conn, lookback_ms)? {
            if failures::is_held(&held, &provider, &label) {
                found
                    .entry(provider)
                    .or_default()
                    .entry(label)
                    .or_default()
                    .push(window);
            }
        }
    }
    let names = accounts::account_names(agent_dir);
    let on_screen: BTreeSet<String> = found
        .values()
        .flat_map(|subscriptions| subscriptions.keys().cloned())
        .collect();
    let mut named = Vec::new();
    for (provider, subscriptions) in found {
        let plain = provider_name(&provider);
        for (label, mut windows) in subscriptions {
            windows.sort_by(|a, b| stops_first(a).total_cmp(&stops_first(b)));
            let name = account_name(&label, &names, |key| on_screen.contains(key));
            let disabled_until_ms = disabled
                .get(&(provider.clone(), label.clone()))
                .copied();
            named.push(Allowance {
                name,
                provider: plain.to_owned(),
                windows,
                disabled_until_ms,
            });
        }
    }
    Ok(named)
}

/// Every active window with its provider and account label. The pace is the one `frank usage` prints: the climb over
/// the lookback divided by the lookback.
fn windows(conn: &Connection, lookback_ms: i64) -> Result<Vec<(String, String, Window)>> {
    let now_ms = Utc::now().timestamp_millis();
    let since_ms = now_ms.saturating_sub(lookback_ms);
    let climbs = quota::window_climb(conn, since_ms)?;
    let mut statement = conn.prepare(
        "SELECT account_key, provider, provider_window_id, MAX(observed_at_ms) - MIN(observed_at_ms) \
         FROM account_quota_snapshots WHERE observed_at_ms >= ?1 GROUP BY 1, 2, 3",
    )?;
    let watched: HashMap<(String, String, String), i64> = statement
        .query_map([since_ms], |row| {
            Ok(((row.get(0)?, row.get(1)?, row.get(2)?), row.get(3)?))
        })?
        .collect::<std::result::Result<_, _>>()?;
    let mut found = Vec::new();
    for window in quota::latest_active(conn)? {
        let kind = window_kind(&window.window_id);
        let name = window_name(kind, &window.window_id);
        // The reading is from before the window started again, so it says nothing about this one.
        if window.cycle_end_ms.is_some_and(|end| end <= now_ms) {
            found.push((
                window.provider,
                window.account_key,
                Window {
                    name,
                    kind,
                    left: None,
                    pace: Pace::Early,
                    runs_out_ms: None,
                    starts_again_ms: None,
                    as_of_ms: window.observed_at_ms,
                },
            ));
            continue;
        }
        let key = (window.account_key, window.provider, window.window_id);
        // Readings over less than half the lookback would be spread over all of it and read too slow.
        let long_enough = watched
            .get(&key)
            .is_some_and(|watched_ms| *watched_ms > 0 && watched_ms * 2 >= lookback_ms);
        let per_hour = climbs
            .iter()
            .find(|climb| {
                climb.account_key == key.0 && climb.provider == key.1 && climb.window_id == key.2
            })
            .and_then(|climb| climb.climb)
            .filter(|_| long_enough)
            .map(|climb| climb * HOUR_MS as f64 / lookback_ms as f64);
        let (account, provider, window_id) = key;
        let estimate = cap_forecast(
            Subject::Window {
                account: account.clone(),
                window_id,
            },
            100.0,
            window.used_percent,
            per_hour,
            now_ms,
        );
        let starts_first = estimate
            .runs_out_ms
            .zip(window.cycle_end_ms)
            .is_some_and(|(out, again)| again <= out);
        let pace = match estimate.outlook {
            Outlook::Out => Pace::UsedUp,
            Outlook::RunsOut if !starts_first => Pace::RunsOut,
            Outlook::RunsOut | Outlook::ResetsFirst | Outlook::Flat => Pace::Enough,
            Outlook::Unknown => Pace::Early,
        };
        found.push((
            provider,
            account,
            Window {
                name,
                kind,
                left: Some((100.0 - window.used_percent).max(0.0)),
                pace,
                runs_out_ms: estimate.runs_out_ms.filter(|_| pace == Pace::RunsOut),
                starts_again_ms: window.cycle_end_ms,
                as_of_ms: window.observed_at_ms,
            },
        ));
    }
    Ok(found)
}

/// Sorts an allowance's windows: a used-up one first, the one that is back last leading, since the work waits for
/// every one of them; then the one that runs out soonest; then the one with least left.
fn stops_first(window: &Window) -> f64 {
    const LATER: f64 = 1e15;
    match window.pace {
        Pace::UsedUp => -(window.starts_again_ms.unwrap_or(i64::MAX) as f64),
        Pace::RunsOut => window.runs_out_ms.unwrap_or(0) as f64,
        Pace::Enough | Pace::Early => LATER + window.left.unwrap_or(100.0),
    }
}

fn provider_name(provider: &str) -> &str {
    match provider {
        "anthropic" => "Claude",
        "chatgpt" => "ChatGPT",
        "opencode" => "OpenCode",
        "xai" => "xAI",
        other => other,
    }
}

fn window_kind(window_id: &str) -> WindowKind {
    let last = window_id.rsplit('_').next().unwrap_or(window_id);
    match (accounts::usage::window_label(window_id), last) {
        ("5h", _) | (_, "rolling") => WindowKind::Short,
        (_, "weekly") | ("weekly", _) => WindowKind::Week,
        (_, "monthly") => WindowKind::Month,
        _ => WindowKind::Other,
    }
}

fn window_name(kind: WindowKind, window_id: &str) -> String {
    match kind {
        WindowKind::Short => "5 hours".to_owned(),
        WindowKind::Week => "week".to_owned(),
        WindowKind::Month => "month".to_owned(),
        WindowKind::Other => window_id.replace('_', " "),
    }
}

/// The global settings file alone: the index's place, the accounts and the lookback are all global keys.
fn global_settings(agent_dir: &Path) -> Result<Settings> {
    let file = agent_dir.join(frank_settings::FILE);
    Ok(frank_settings::load(&file, &file, false)?.settings)
}
