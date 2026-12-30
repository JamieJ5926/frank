//! Two read paths: the rollup where it has the columns, else the call rows, since the rollup holds only whole days and a window's partial days come from `call` rows.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::Path;

use frank_types::{Price, Rates, Usage, tokens_per_second};
use rusqlite::types::Value;
use rusqlite::{Connection, Row, params, params_from_iter};

use super::cost_split;
use super::rollup::{self, BUCKET_MS};

mod reload;
use reload::reload_times;

/// Each field filters when set. `None` leaves the dimension unfiltered.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Filter {
    /// `call.ts_ms >= since_ms`.
    pub since_ms: Option<i64>,
    /// `call.ts_ms < until_ms`, exclusive.
    pub until_ms: Option<i64>,
    pub session: Option<String>,
    /// Matches `COALESCE(model_served, model_requested)`.
    pub model: Option<String>,
    pub provider: Option<String>,
    pub account: Option<String>,
    pub lane: Option<String>,
    /// Journal outcome wire name: `ok`, `error` or `aborted`.
    pub outcome: Option<String>,
    /// Journal purpose wire name: `turn`, `compaction`, `memory` or `advisor`.
    pub purpose: Option<String>,
    /// Matches sessions holding a `tool_call` row with this name.
    pub tool: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    Day,
    Model,
    Provider,
    Account,
    Lane,
    Session,
    Outcome,
    Tool,
    Purpose,
    Fingerprint,
    Seat,
    Trigger,
    Task,
}

const ALL_GROUPS: [GroupBy; 13] = [
    GroupBy::Day,
    GroupBy::Model,
    GroupBy::Provider,
    GroupBy::Account,
    GroupBy::Lane,
    GroupBy::Session,
    GroupBy::Outcome,
    GroupBy::Tool,
    GroupBy::Purpose,
    GroupBy::Fingerprint,
    GroupBy::Seat,
    GroupBy::Trigger,
    GroupBy::Task,
];

/// A session can hold several calls and several tool calls of one name. Joining the distinct
/// names keeps each call to one row per tool it used, so repeated tool calls do not multiply it.
const TOOL_JOIN: &str = "call JOIN (SELECT DISTINCT session_id, name FROM tool_call) AS tool_name \
     ON tool_name.session_id = call.session_id";

impl GroupBy {
    pub fn name(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Model => "model",
            Self::Provider => "provider",
            Self::Account => "account",
            Self::Lane => "lane",
            Self::Session => "session",
            Self::Outcome => "outcome",
            Self::Tool => "tool",
            Self::Purpose => "purpose",
            Self::Fingerprint => "fingerprint",
            Self::Seat => "seat",
            Self::Trigger => "trigger",
            // The group key is the same word as the task tool's name, so it is read from there and
            // this crate spells no second seat-name literal.
            Self::Task => frank_tool_api::names::TASK.as_str(),
        }
    }

    /// Whether the key reads the `session_lane` table, which `load_session_lanes` fills.
    pub fn reads_session_lanes(self) -> bool {
        matches!(self, Self::Lane | Self::Task)
    }

    pub fn from_name(name: &str) -> Option<GroupBy> {
        ALL_GROUPS.into_iter().find(|by| by.name() == name)
    }

    pub(super) fn key_sql(self) -> &'static str {
        match self {
            Self::Day => "strftime('%Y-%m-%d', call.ts_ms / 1000, 'unixepoch')",
            Self::Model => "COALESCE(call.model_served, call.model_requested)",
            Self::Provider => "call.provider",
            Self::Account => "call.account",
            // A call with no lane of its own takes the lane its session ran as (`session_lane`, loaded
            // from `lane_runs`). A session no lane ran is a root or chat session, grouped by its role.
            Self::Lane => {
                "COALESCE(call.lane, (SELECT session_lane.lane FROM session_lane \
                 WHERE session_lane.session_id = call.session_id), 'chat:' || COALESCE(call.role, '-'))"
            }
            Self::Session => "call.session_id",
            Self::Outcome => "call.outcome",
            Self::Tool => "tool_name.name",
            Self::Purpose => "call.purpose",
            Self::Fingerprint => "call.prompt_fingerprint",
            Self::Seat => super::tokens::SEAT_KEY,
            // `'root'` is `frank_tool_api::ROOT_ROLE`. A copied row carries the copying session's lane
            // and role, so a child's call whose origin is not indexed must not read as the chat's own.
            Self::Trigger => {
                "COALESCE(call.\"trigger\", CASE WHEN call.lane IS NULL AND call.role = 'root' \
                 AND call.copied = 0 THEN 'chat' ELSE 'unknown' END)"
            }
            // By session, never by `call.lane`: a peer machine's relayed call carries that machine's
            // lane id, which can name an unrelated lane here.
            Self::Task => {
                "(SELECT session_lane.unit FROM session_lane \
                 WHERE session_lane.session_id = call.session_id)"
            }
        }
    }

    /// The rollup key for this grouping. `''` is the rollup's stored unknown, read back as NULL.
    pub(super) fn rollup_key_sql(self) -> Option<&'static str> {
        match self {
            Self::Day => Some("strftime('%Y-%m-%d', rollup.bucket_ms / 1000, 'unixepoch')"),
            Self::Model => {
                Some("CASE WHEN rollup.model_served = '' THEN NULL ELSE rollup.model_served END")
            }
            Self::Provider => Some("rollup.provider"),
            Self::Account => {
                Some("CASE WHEN rollup.account = '' THEN NULL ELSE rollup.account END")
            }
            Self::Outcome => Some("rollup.outcome"),
            // Lane always reads `call` rows: attribution joins `session_lane` and falls back to
            // `chat:<role>` at report time, which the rollup's `lane` column cannot carry.
            // The rollup has no role column, so Seat reads `call` rows too. It has no trigger column
            // either. Task joins `session_lane` as Lane does.
            Self::Lane
            | Self::Session
            | Self::Tool
            | Self::Purpose
            | Self::Fingerprint
            | Self::Seat
            | Self::Trigger
            | Self::Task => None,
        }
    }

    pub(super) fn table_sql(self) -> &'static str {
        match self {
            Self::Tool => TOOL_JOIN,
            _ => "call",
        }
    }
}

/// The cost sources behind a group's priced rows.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum CostSourceMix {
    /// No selected row carries a cost.
    #[default]
    NonePriced,
    /// Every priced row carries this cost source.
    One(String),
    Mixed,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TimingStat {
    /// Nearest-rank median over the call rows.
    #[default]
    P50,
    /// Sum over count, from the rollup's timing sums.
    Mean,
}

impl TimingStat {
    pub fn name(self) -> &'static str {
        match self {
            Self::P50 => "p50",
            Self::Mean => "mean",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadSource {
    Rollup,
    Calls,
}

impl ReadSource {
    pub fn name(self) -> &'static str {
        match self {
            Self::Rollup => "rollup",
            Self::Calls => "calls",
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Totals {
    pub calls: u64,
    pub ok: u64,
    /// `calls - ok`: error and aborted attempts.
    pub failed: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    pub cost_nano: i64,
    pub unknown_input: u64,
    pub unknown_output: u64,
    pub unknown_cache_read: u64,
    pub unknown_cache_write: u64,
    pub unknown_reasoning: u64,
    pub unknown_cost: u64,
    pub cost_source: CostSourceMix,
    pub timing: TimingStat,
    pub ttft_ms: Option<u64>,
    pub latency_ms: Option<u64>,
    pub tok_per_sec: Option<f64>,
    /// Priced cost of the paid-kind providers: money the user pays per use.
    pub paid_cost_nano: i64,
    /// Priced cost of the account-kind providers at list price. It is never added to `paid_cost_nano`.
    pub list_cost_nano: i64,
    /// Input + output + cache read + cache write tokens of the account-kind providers.
    pub account_tokens: u64,
    /// Estimated use of each active account over the report, filled by `cost_split::attach_account_use`.
    pub account_use: Vec<cost_split::AccountUse>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    /// `None` is the NULL group key.
    pub key: Option<String>,
    pub totals: Totals,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub source: ReadSource,
    pub totals: Totals,
    pub groups: Vec<Group>,
}

/// Column order is `aggregate_row`'s contract.
const MEASURES: &str = "COUNT(*), COUNT(CASE WHEN call.outcome = 'ok' THEN 1 END), \
     COALESCE(SUM(call.input_tokens), 0), COUNT(call.input_tokens), \
     COALESCE(SUM(call.output_tokens), 0), COUNT(call.output_tokens), \
     COALESCE(SUM(call.cache_read_tokens), 0), COUNT(call.cache_read_tokens), \
     COALESCE(SUM(call.cache_write_tokens), 0), COUNT(call.cache_write_tokens), \
     COALESCE(SUM(call.reasoning_tokens), 0), COUNT(call.reasoning_tokens), \
     COALESCE(SUM(call.cost_nano), 0), COUNT(call.cost_nano), \
     COUNT(DISTINCT CASE WHEN call.cost_nano IS NOT NULL THEN call.cost_source END), \
     MIN(CASE WHEN call.cost_nano IS NOT NULL THEN call.cost_source END), \
    SUM(CASE WHEN call.output_tokens IS NOT NULL AND call.request_start_ms IS NOT NULL \
      AND call.done_ms IS NOT NULL AND call.done_ms - call.request_start_ms >= 0 \
      THEN call.output_tokens END), \
    SUM(CASE WHEN call.output_tokens IS NOT NULL AND call.request_start_ms IS NOT NULL \
      AND call.done_ms IS NOT NULL AND call.done_ms - call.request_start_ms >= 0 \
      THEN call.done_ms - call.request_start_ms END)";

const CALL_ROW: &str = "1 AS calls, CASE WHEN call.outcome = 'ok' THEN 1 ELSE 0 END AS ok, \
     CASE WHEN call.input_tokens IS NULL THEN 1 ELSE 0 END AS unknown_input, \
     CASE WHEN call.output_tokens IS NULL THEN 1 ELSE 0 END AS unknown_output, \
     CASE WHEN call.cache_read_tokens IS NULL THEN 1 ELSE 0 END AS unknown_cache_read, \
     CASE WHEN call.cache_write_tokens IS NULL THEN 1 ELSE 0 END AS unknown_cache_write, \
     CASE WHEN call.reasoning_tokens IS NULL THEN 1 ELSE 0 END AS unknown_reasoning, \
     CASE WHEN call.cost_nano IS NULL THEN 1 ELSE 0 END AS unknown_cost, \
     call.input_tokens AS input_tokens, call.output_tokens AS output_tokens, \
     call.cache_read_tokens AS cache_read_tokens, call.cache_write_tokens AS cache_write_tokens, \
     call.reasoning_tokens AS reasoning_tokens, call.cost_nano AS cost_nano, \
     call.cost_source AS cost_source, \
     CASE WHEN call.done_ms - call.request_start_ms >= 0 \
       THEN call.done_ms - call.request_start_ms END AS latency_sum_ms, \
     CASE WHEN call.done_ms - call.request_start_ms >= 0 THEN 1 ELSE 0 END AS latency_n, \
     CASE WHEN call.first_token_ms - call.request_start_ms >= 0 \
       THEN call.first_token_ms - call.request_start_ms END AS ttft_sum_ms, \
    CASE WHEN call.first_token_ms - call.request_start_ms >= 0 THEN 1 ELSE 0 END AS ttft_n, \
    CASE WHEN call.output_tokens IS NOT NULL AND call.done_ms - call.request_start_ms >= 0 \
      THEN call.output_tokens END AS timed_output_tokens, \
    CASE WHEN call.output_tokens IS NOT NULL AND call.done_ms - call.request_start_ms >= 0 \
      THEN call.done_ms - call.request_start_ms END AS timed_latency_ms";

/// Both shapes must keep these names aligned, so one outer aggregate reads either arm.
const ROLLUP_ROW: &str = "calls, ok, unknown_input, unknown_output, unknown_cache_read, \
     unknown_cache_write, unknown_reasoning, unknown_cost, input_tokens, output_tokens, \
     cache_read_tokens, cache_write_tokens, reasoning_tokens, cost_nano, cost_source, \
     latency_sum_ms, latency_n, ttft_sum_ms, ttft_n, timed_output_tokens, timed_latency_ms";

/// Mirrors `MEASURES` position for position.
const ROLLUP_MEASURES: &str = "COALESCE(SUM(calls), 0), COALESCE(SUM(ok), 0), \
     COALESCE(SUM(input_tokens), 0), COALESCE(SUM(calls - unknown_input), 0), \
     COALESCE(SUM(output_tokens), 0), COALESCE(SUM(calls - unknown_output), 0), \
     COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(calls - unknown_cache_read), 0), \
     COALESCE(SUM(cache_write_tokens), 0), COALESCE(SUM(calls - unknown_cache_write), 0), \
     COALESCE(SUM(reasoning_tokens), 0), COALESCE(SUM(calls - unknown_reasoning), 0), \
     COALESCE(SUM(cost_nano), 0), COALESCE(SUM(calls - unknown_cost), 0), \
     COUNT(DISTINCT CASE WHEN calls > unknown_cost THEN cost_source END), \
     MIN(CASE WHEN calls > unknown_cost THEN cost_source END), \
    SUM(timed_output_tokens), SUM(timed_latency_ms), \
     COALESCE(SUM(paid_cost_nano), 0), COALESCE(SUM(list_cost_nano), 0), \
     COALESCE(SUM(account_tokens), 0)";

/// The split sums that follow `MEASURES` in the call arm: paid cost, list-price cost and account tokens.
fn split_sums(col: &str) -> anyhow::Result<String> {
    Ok(format!(
        "COALESCE(SUM({}), 0), COALESCE(SUM({}), 0), COALESCE(SUM({}), 0)",
        cost_split::paid_cost_expr(col)?,
        cost_split::account_cost_expr(col)?,
        cost_split::account_tokens_expr(col)?
    ))
}

/// The per-row split columns both union arms select, named as `ROLLUP_MEASURES` reads them.
fn arm_split(col: &str) -> anyhow::Result<String> {
    Ok(format!(
        "{} AS paid_cost_nano, {} AS list_cost_nano, {} AS account_tokens",
        cost_split::paid_cost_expr(col)?,
        cost_split::account_cost_expr(col)?,
        cost_split::account_tokens_expr(col)?
    ))
}

const TTFT_SAMPLE: &str = "call.first_token_ms - call.request_start_ms";
const LATENCY_SAMPLE: &str = "call.done_ms - call.request_start_ms";

/// The day the rollup and the call rows are both cut on.
fn floor_day(t: i64) -> i64 {
    t - t.rem_euclid(BUCKET_MS)
}

pub(super) struct Covered {
    pub(super) first: Option<i64>,
    pub(super) end: Option<i64>,
}

/// Whole days only, so a rollup row and an edge call row never overlap.
pub(super) fn covered_buckets(filter: &Filter) -> Option<Covered> {
    let first = filter
        .since_ms
        .map(|since| floor_day(since.saturating_sub(1)) + BUCKET_MS);
    let end = filter.until_ms.map(floor_day);
    match (first, end) {
        (Some(first), Some(end)) if first >= end => None,
        _ => Some(Covered { first, end }),
    }
}

/// Fills the temp table `session_lane` on `metrics` with each lane run's session, lane and unit, read
/// from the archive. A call row with no lane of its own is then attributed to the lane its session ran
/// as, and every call to the unit of its session's lane.
pub fn load_session_lanes(metrics: &Connection, archive: &Connection) -> anyhow::Result<()> {
    ensure_session_lane(metrics)?;
    metrics.execute("DELETE FROM session_lane", [])?;
    let mut read = archive.prepare("SELECT session_id, lane, unit FROM lane_runs")?;
    let runs = read.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut insert = metrics.prepare(
        "INSERT OR IGNORE INTO session_lane (session_id, lane, unit) VALUES (?1, ?2, ?3)",
    )?;
    for run in runs {
        let (session_id, lane, unit) = run?;
        insert.execute(params![session_id, lane, unit])?;
    }
    Ok(())
}

fn ensure_session_lane(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS session_lane (session_id TEXT PRIMARY KEY, lane TEXT NOT NULL, unit TEXT)",
    )?;
    Ok(())
}

pub fn report(
    conn: &Connection,
    filter: &Filter,
    by: Option<GroupBy>,
    force_calls: bool,
) -> anyhow::Result<Report> {
    if by.is_some_and(GroupBy::reads_session_lanes) {
        ensure_session_lane(conn)?;
    }
    let mut report = match resolve_source(filter, by, force_calls) {
        ReadSource::Calls => calls_report(conn, filter, by)?,
        ReadSource::Rollup => rollup_report(conn, filter, by)?,
    };
    cost_split::attach_account_use(conn, filter, by, &mut report, true)?;
    Ok(report)
}

/// Session ids bound per statement: SQLite's oldest variable limit is 999.
const SESSION_CHUNK: usize = 500;

/// Each listed session's own totals over `call` and the model with the most calls in it, keyed by
/// session id: the fields a `report` filtered to that session and grouped by `Model` carries, read
/// for every listed session in two grouped statements per chunk instead of one report each. A
/// session with no call is absent. The model is `None` when every call of the session has a NULL
/// model; on a tie in call count the last model in ascending key order wins, NULL first, as
/// `report` ordered by its group key and `max_by_key` on calls picks it.
pub fn session_facts(
    conn: &Connection,
    ids: &[String],
) -> anyhow::Result<HashMap<String, (Totals, Option<String>)>> {
    let mut facts = HashMap::new();
    if ids.is_empty() {
        return Ok(facts);
    }
    let split = split_sums("call.provider")?;
    for chunk in ids.chunks(SESSION_CHUNK) {
        let marks = vec!["?"; chunk.len()].join(",");
        // `copied = 0` as `conditions` applies it: a copied row counts once, at its origin.
        let sql = format!(
            "SELECT call.session_id, {MEASURES}, {split} FROM call \
             WHERE call.copied = 0 AND call.session_id IN ({marks}) GROUP BY call.session_id"
        );
        let mut statement = conn.prepare(&sql)?;
        let rows = statement
            .query_map(params_from_iter(chunk.iter()), |row| {
                aggregate_row(row, TimingStat::P50)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (key, totals) in rows {
            if let Some(key) = key {
                facts.insert(key, (totals, None));
            }
        }

        let sql = format!(
            "SELECT call.session_id, COALESCE(call.model_served, call.model_requested), COUNT(*) \
             FROM call WHERE call.copied = 0 AND call.session_id IN ({marks}) \
             GROUP BY 1, 2 ORDER BY 1, 2"
        );
        let mut statement = conn.prepare(&sql)?;
        let models = statement.query_map(params_from_iter(chunk.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        // Ascending order, so a later model with an equal count replaces the kept one.
        let mut most: HashMap<String, (i64, Option<String>)> = HashMap::new();
        for row in models {
            let (session, model, count) = row?;
            if most.get(&session).is_none_or(|(kept, _)| count >= *kept) {
                most.insert(session, (count, model));
            }
        }
        for (session, (_, model)) in most {
            if let Some((_, slot)) = facts.get_mut(&session) {
                *slot = model;
            }
        }
    }
    Ok(facts)
}

/// One group's calls, token and cost sums. A sum is `None` when no call of the group reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spend {
    /// `None` is the NULL group key.
    pub key: Option<String>,
    pub calls: u64,
    /// Error and aborted attempts.
    pub failed: u64,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cost_nano: Option<i64>,
}

/// Spend of the calls with `ts_ms >= since_ms` per `by` key, most input first. Unlike [`report`] it
/// reads no timings and no cost source, which keeps the Seat sums inside the `call_ts_tokens` index.
pub fn spend(conn: &Connection, since_ms: i64, by: GroupBy) -> anyhow::Result<Vec<Spend>> {
    if by.reads_session_lanes() {
        ensure_session_lane(conn)?;
    }
    let key_sql = by.key_sql();
    let table_sql = by.table_sql();

    // `IN`, not `<> 'ok'`: it seeks `call_outcome_ts` and reads only the failed rows.
    let mut statement = conn.prepare(&format!(
        "SELECT {key_sql}, COUNT(*) FROM {table_sql} \
         WHERE call.outcome IN ('error', 'aborted') AND call.ts_ms >= ?1 AND call.copied = 0 GROUP BY 1"
    ))?;
    let failed = statement
        .query_map(params![since_ms], |row| {
            Ok((row.get::<_, Option<String>>(0)?, unsigned(row, 1)?))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;

    let mut statement = conn.prepare(&format!(
        "SELECT {key_sql}, COUNT(*), SUM(call.input_tokens), SUM(call.output_tokens), \
         SUM(call.cost_nano) FROM {table_sql} WHERE call.ts_ms >= ?1 AND call.copied = 0 GROUP BY 1"
    ))?;
    let rows = statement.query_map(params![since_ms], |row| {
        let key: Option<String> = row.get(0)?;
        Ok(Spend {
            failed: failed.get(&key).copied().unwrap_or(0),
            key,
            calls: unsigned(row, 1)?,
            input: row
                .get::<_, Option<i64>>(2)?
                .and_then(|sum| u64::try_from(sum).ok()),
            output: row
                .get::<_, Option<i64>>(3)?
                .and_then(|sum| u64::try_from(sum).ok()),
            cost_nano: row.get(4)?,
        })
    })?;
    let mut spend = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    spend.sort_by(|a, b| b.input.cmp(&a.input).then_with(|| a.key.cmp(&b.key)));
    Ok(spend)
}

fn resolve_source(filter: &Filter, by: Option<GroupBy>, force_calls: bool) -> ReadSource {
    let call_only_filter =
        filter.session.is_some() || filter.tool.is_some() || filter.purpose.is_some();
    let call_only_group = by.is_some_and(|group| group.rollup_key_sql().is_none());
    // The rollup stores `''` for an unknown account or lane, so an empty filter value matches
    // different rows there than in `call`.
    let empty_text = [
        &filter.model,
        &filter.provider,
        &filter.account,
        &filter.lane,
        &filter.outcome,
    ]
    .into_iter()
    .any(|value| value.as_deref() == Some(""));
    if force_calls || call_only_filter || call_only_group || empty_text {
        ReadSource::Calls
    } else {
        ReadSource::Rollup
    }
}

fn calls_report(conn: &Connection, filter: &Filter, by: Option<GroupBy>) -> anyhow::Result<Report> {
    let totals = calls_totals(conn, filter)?;
    let groups = match by {
        Some(by) => calls_groups(conn, filter, by)?,
        None => Vec::new(),
    };
    Ok(Report {
        source: ReadSource::Calls,
        totals,
        groups,
    })
}

fn calls_totals(conn: &Connection, filter: &Filter) -> anyhow::Result<Totals> {
    let (conds, values) = conditions(filter);
    let split = split_sums("call.provider")?;
    let sql = format!("SELECT NULL, {MEASURES}, {split} FROM call {}", where_clause(&conds));
    let (_, mut totals) = conn.query_row(&sql, params_from_iter(values), |row| {
        aggregate_row(row, TimingStat::P50)
    })?;
    let ttft = sample_map(conn, filter, "NULL", "call", TTFT_SAMPLE)?;
    let latency = sample_map(conn, filter, "NULL", "call", LATENCY_SAMPLE)?;
    totals.ttft_ms = nearest_rank_p50(ttft.get(&None::<String>).map(Vec::as_slice));
    totals.latency_ms = nearest_rank_p50(latency.get(&None::<String>).map(Vec::as_slice));
    Ok(totals)
}

fn calls_groups(conn: &Connection, filter: &Filter, by: GroupBy) -> anyhow::Result<Vec<Group>> {
    let key_sql = by.key_sql();
    let table_sql = by.table_sql();
    let (conds, values) = conditions(filter);
    let order = if by == GroupBy::Fingerprint {
        "MIN(call.ts_ms)"
    } else {
        "1"
    };
    let split = split_sums("call.provider")?;
    let sql = format!(
        "SELECT {key_sql}, {MEASURES}, {split} FROM {table_sql} {} GROUP BY {key_sql} ORDER BY {order}",
        where_clause(&conds)
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement
        .query_map(params_from_iter(values), |row| {
            aggregate_row(row, TimingStat::P50)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let ttft = sample_map(conn, filter, key_sql, table_sql, TTFT_SAMPLE)?;
    let latency = sample_map(conn, filter, key_sql, table_sql, LATENCY_SAMPLE)?;
    Ok(rows
        .into_iter()
        .map(|(key, mut totals)| {
            totals.ttft_ms = nearest_rank_p50(ttft.get(&key).map(Vec::as_slice));
            totals.latency_ms = nearest_rank_p50(latency.get(&key).map(Vec::as_slice));
            Group { key, totals }
        })
        .collect())
}

fn rollup_report(
    conn: &Connection,
    filter: &Filter,
    by: Option<GroupBy>,
) -> anyhow::Result<Report> {
    let revision = rollup::structure_revision();
    let (sql, values) = rollup_sql(filter, None, revision)?;
    let (_, totals) = conn.query_row(&sql, params_from_iter(values), rollup_row)?;
    let groups = match by {
        Some(by) => {
            let (sql, values) = rollup_sql(filter, Some(by), revision)?;
            let mut statement = conn.prepare(&sql)?;
            let rows = statement.query_map(params_from_iter(values), rollup_row)?;
            rows.map(|row| row.map(|(key, totals)| Group { key, totals }))
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        None => Vec::new(),
    };
    Ok(Report {
        source: ReadSource::Rollup,
        totals,
        groups,
    })
}

fn rollup_sql(
    filter: &Filter,
    by: Option<GroupBy>,
    revision: i64,
) -> anyhow::Result<(String, Vec<Value>)> {
    let (rollup_key, call_key, outer_key, group_sql) = match by {
        None => ("NULL", "NULL", "NULL", ""),
        Some(by) => {
            let rollup_key = by
                .rollup_key_sql()
                .ok_or_else(|| anyhow::anyhow!("grouping {} has no rollup column", by.name()))?;
            (rollup_key, by.key_sql(), "group_key", "GROUP BY group_key")
        }
    };
    let (arms, values) = union_arms(filter, rollup_key, call_key, revision)?;
    let sql = format!(
        "SELECT {outer_key}, {ROLLUP_MEASURES}, SUM(ttft_sum_ms), SUM(ttft_n), SUM(latency_n), \
         SUM(latency_sum_ms) FROM ({arms}) {group_sql} ORDER BY 1"
    );
    Ok((sql, values))
}

fn union_arms(
    filter: &Filter,
    rollup_key: &str,
    call_key: &str,
    revision: i64,
) -> anyhow::Result<(String, Vec<Value>)> {
    let Some(covered) = covered_buckets(filter) else {
        return call_arm(call_key, filter, filter.since_ms, filter.until_ms);
    };
    let (conds, mut values) = rollup_conditions(filter, revision, &covered);
    let mut arms = vec![format!(
        "SELECT {rollup_key} AS group_key, {ROLLUP_ROW}, {} FROM rollup {}",
        arm_split("provider")?,
        where_clause(&conds)
    )];
    if let (Some(since), Some(first)) = (filter.since_ms, covered.first)
        && first > since
    {
        let (arm, arm_values) = call_arm(call_key, filter, Some(since), Some(first))?;
        arms.push(arm);
        values.extend(arm_values);
    }
    if let (Some(until), Some(end)) = (filter.until_ms, covered.end)
        && until > end
    {
        let (arm, arm_values) = call_arm(call_key, filter, Some(end), Some(until))?;
        arms.push(arm);
        values.extend(arm_values);
    }
    Ok((arms.join(" UNION ALL "), values))
}

fn call_arm(
    key_sql: &str,
    filter: &Filter,
    since: Option<i64>,
    until: Option<i64>,
) -> anyhow::Result<(String, Vec<Value>)> {
    let narrowed = Filter {
        since_ms: since,
        until_ms: until,
        ..filter.clone()
    };
    let (conds, values) = conditions(&narrowed);
    let sql = format!(
        "SELECT {key_sql} AS group_key, {CALL_ROW}, {} FROM call {}",
        arm_split("call.provider")?,
        where_clause(&conds)
    );
    Ok((sql, values))
}

pub(super) fn rollup_conditions(
    filter: &Filter,
    revision: i64,
    covered: &Covered,
) -> (Vec<String>, Vec<Value>) {
    let mut conds = vec!["structure_revision = ?".to_owned()];
    let mut values = vec![Value::Integer(revision)];
    if let Some(first) = covered.first {
        conds.push("bucket_ms >= ?".to_owned());
        values.push(Value::Integer(first));
    }
    if let Some(end) = covered.end {
        conds.push("bucket_ms < ?".to_owned());
        values.push(Value::Integer(end));
    }
    let text_filters = [
        ("provider = ?", &filter.provider),
        ("model_served = ?", &filter.model),
        ("account = ?", &filter.account),
        ("lane = ?", &filter.lane),
        ("outcome = ?", &filter.outcome),
    ];
    for (condition, value) in text_filters {
        if let Some(value) = value {
            conds.push(condition.to_owned());
            values.push(Value::Text(value.clone()));
        }
    }
    (conds, values)
}

/// The filter as SQL conditions and their bound values, in the order the `?` placeholders appear.
pub(super) fn conditions(filter: &Filter) -> (Vec<String>, Vec<Value>) {
    // A copied row is the same call as the row it was copied from, so it counts once, there.
    let mut conds = vec!["call.copied = 0".to_owned()];
    let mut values = Vec::new();
    if let Some(since) = filter.since_ms {
        conds.push("call.ts_ms >= ?".to_owned());
        values.push(Value::Integer(since));
    }
    if let Some(until) = filter.until_ms {
        conds.push("call.ts_ms < ?".to_owned());
        values.push(Value::Integer(until));
    }
    let text_filters = [
        ("call.session_id = ?", &filter.session),
        (
            "COALESCE(call.model_served, call.model_requested) = ?",
            &filter.model,
        ),
        ("call.provider = ?", &filter.provider),
        ("call.account = ?", &filter.account),
        ("call.lane = ?", &filter.lane),
        ("call.outcome = ?", &filter.outcome),
        ("call.purpose = ?", &filter.purpose),
        (
            "call.session_id IN (SELECT session_id FROM tool_call WHERE name = ?)",
            &filter.tool,
        ),
    ];
    for (condition, value) in text_filters {
        if let Some(value) = value {
            conds.push(condition.to_owned());
            values.push(Value::Text(value.clone()));
        }
    }
    (conds, values)
}

pub(super) fn where_clause(conds: &[String]) -> String {
    if conds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conds.join(" AND "))
    }
}

/// Column 0 is the group key; the measures follow in `MEASURES` order.
fn aggregate_row(row: &Row<'_>, timing: TimingStat) -> rusqlite::Result<(Option<String>, Totals)> {
    let calls = unsigned(row, 1)?;
    let ok = unsigned(row, 2)?;
    let counted_input = unsigned(row, 4)?;
    let counted_output = unsigned(row, 6)?;
    let counted_cache_read = unsigned(row, 8)?;
    let counted_cache_write = unsigned(row, 10)?;
    let counted_reasoning = unsigned(row, 12)?;
    let counted_cost = unsigned(row, 14)?;
    let priced_sources = unsigned(row, 15)?;
    let source_word: Option<String> = row.get(16)?;
    let tps_output: Option<i64> = row.get(17)?;
    let tps_latency: Option<i64> = row.get(18)?;
    let cost_source = match (counted_cost, priced_sources, source_word) {
        (0, _, _) => CostSourceMix::NonePriced,
        (_, 1, Some(word)) => CostSourceMix::One(word),
        _ => CostSourceMix::Mixed,
    };
    let tok_per_sec = tokens_per_second(
        tps_output.and_then(|tokens| u64::try_from(tokens).ok()),
        tps_latency.and_then(|ms| u64::try_from(ms).ok()),
    );
    let totals = Totals {
        calls,
        ok,
        failed: calls - ok,
        input: unsigned(row, 3)?,
        output: unsigned(row, 5)?,
        cache_read: unsigned(row, 7)?,
        cache_write: unsigned(row, 9)?,
        reasoning: unsigned(row, 11)?,
        cost_nano: row.get(13)?,
        unknown_input: calls - counted_input,
        unknown_output: calls - counted_output,
        unknown_cache_read: calls - counted_cache_read,
        unknown_cache_write: calls - counted_cache_write,
        unknown_reasoning: calls - counted_reasoning,
        unknown_cost: calls - counted_cost,
        cost_source,
        timing,
        ttft_ms: None,
        latency_ms: None,
        tok_per_sec,
        paid_cost_nano: row.get(19)?,
        list_cost_nano: row.get(20)?,
        account_tokens: unsigned(row, 21)?,
        account_use: Vec::new(),
    };
    Ok((row.get(0)?, totals))
}

/// Timing sums are read from columns 22 to 25; columns 17 and 18 are the tok/s pair, and 19 to 21 the split sums.
fn rollup_row(row: &Row<'_>) -> rusqlite::Result<(Option<String>, Totals)> {
    let (key, mut totals) = aggregate_row(row, TimingStat::Mean)?;
    let ttft_sum: Option<i64> = row.get(22)?;
    let ttft_n: Option<i64> = row.get(23)?;
    let latency_n: Option<i64> = row.get(24)?;
    let latency_sum: Option<i64> = row.get(25)?;
    totals.ttft_ms = mean(ttft_sum, ttft_n);
    totals.latency_ms = mean(latency_sum, latency_n);
    Ok((key, totals))
}

/// The mean of a sum over its count. A group with no counted sample has no mean, so the result is
/// `None` rather than zero.
fn mean(sum: Option<i64>, count: Option<i64>) -> Option<u64> {
    match (sum, count) {
        (Some(sum), Some(count)) if count > 0 => u64::try_from(sum / count).ok(),
        _ => None,
    }
}

/// Counts are stored as signed integers; a negative one is a corrupt row, never zero.
fn unsigned(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

/// The sample values of one timing difference, per group key, in ascending order. Samples with a
/// negative difference or a NULL timing end never enter.
fn sample_map(
    conn: &Connection,
    filter: &Filter,
    key_sql: &str,
    table_sql: &str,
    sample_sql: &str,
) -> anyhow::Result<HashMap<Option<String>, Vec<u64>>> {
    let (mut conds, values) = conditions(filter);
    conds.push(format!("{sample_sql} >= 0"));
    let sql = format!(
        "SELECT {key_sql}, {sample_sql} FROM {table_sql} {} ORDER BY 1, 2",
        where_clause(&conds)
    );
    let mut statement = conn.prepare(&sql)?;
    let mut samples: HashMap<Option<String>, Vec<u64>> = HashMap::new();
    let rows = statement.query_map(params_from_iter(values), |row| {
        Ok((row.get::<_, Option<String>>(0)?, unsigned(row, 1)?))
    })?;
    for row in rows {
        let (key, value) = row?;
        samples.entry(key).or_default().push(value);
    }
    Ok(samples)
}

/// The element at index `(n - 1) / 2` of the ascending samples.
fn nearest_rank_p50(samples: Option<&[u64]>) -> Option<u64> {
    let samples = samples?;
    samples.get(samples.len().checked_sub(1)? / 2).copied()
}

/// A call's prompt-cache facts, as `cache_cause` and `is_miss` read them.
#[derive(Debug, Clone)]
struct CacheCall {
    /// input + cache_read + cache_write tokens.
    prefix: u64,
    cache_read: u64,
    /// The part of the cache write billed at the one-hour rate.
    cache_write_1h: u64,
    model: String,
    account: String,
    fingerprint: String,
    ts_ms: i64,
    attempt: u32,
    /// A daemon reload lies between the previous call and this one.
    reload_between: bool,
}

struct CallRow {
    session: String,
    provider: String,
    call: CacheCall,
}

/// Misses smaller than this are noise (provider cache block granularity).
const MIN_MISSED_TOKENS: u64 = 1_024;

/// OpenAI reports cache reads in 128-token blocks and routinely leaves the last ~1024 tokens of
/// the previous request uncached, so a shortfall just above 1024 tokens is not a miss. `chatgpt`
/// is Frank's provider id for OpenAI rows.
const OPENAI_MIN_MISSED_TOKENS: u64 = 2_048;

/// Gemini implicit caching leaves roughly the last ~2K tokens of the previous request uncached.
/// `google` is Frank's built-in Gemini provider id.
const GEMINI_MIN_MISSED_TOKENS: u64 = 3_072;

/// Tokens of the previous call's prefix a call may leave unread from cache before it counts as a
/// miss, by provider: 1024 default, 2048 for OpenAI, 3072 for Gemini.
fn min_missed_tokens_for_provider(provider: &str) -> u64 {
    let provider = provider.trim().to_ascii_lowercase();
    if provider.starts_with("openai") || provider.starts_with("chatgpt") {
        OPENAI_MIN_MISSED_TOKENS
    } else if provider.starts_with("antigravity")
        || provider.starts_with("gemini")
        || provider.starts_with("google")
    {
        GEMINI_MIN_MISSED_TOKENS
    } else {
        MIN_MISSED_TOKENS
    }
}

/// A miss: this call left at least the provider's miss tolerance of the previous call's prefix
/// unread from cache.
fn is_miss(prev: &CacheCall, cur: &CacheCall, provider: &str) -> bool {
    prev.prefix.saturating_sub(cur.cache_read) >= min_missed_tokens_for_provider(provider)
}

/// The cause of a miss. The first rule that holds names it. `moved` lists the prompt blocks whose
/// hash differs between the two fingerprints; `None` when either fingerprint has no block rows.
fn cache_cause(prev: &CacheCall, cur: &CacheCall, moved: Option<&[String]>) -> String {
    if (cur.prefix as f64) < 0.7 * prev.prefix as f64 {
        return "compaction".to_owned();
    }
    if cur.model != prev.model {
        return "model changed".to_owned();
    }
    if cur.account != prev.account {
        return "account changed".to_owned();
    }
    if cur.fingerprint != prev.fingerprint {
        return match moved {
            None => "prompt fingerprint changed (block not recorded)".to_owned(),
            Some([]) => "prompt fingerprint changed (unattributed)".to_owned(),
            Some(names) => format!("prompt fingerprint changed ({})", names.join(", ")),
        };
    }
    if cur.reload_between {
        return "daemon reload between".to_owned();
    }
    let window: u64 = if prev.cache_write_1h > 0 { 3600 } else { 300 };
    let gap_s = (cur.ts_ms - prev.ts_ms) as f64 / 1000.0;
    if gap_s > window as f64 {
        return format!("gap over cache window ({window}s)");
    }
    if cur.attempt > 0 {
        return "retry".to_owned();
    }
    "other".to_owned()
}

/// The Anthropic ok calls `filter` selects, in session order. The filter's own provider replaces
/// the Anthropic default; every other field filters as it does elsewhere.
fn cache_rows(conn: &Connection, filter: &Filter) -> anyhow::Result<Vec<CallRow>> {
    let (mut conds, values) = conditions(filter);
    conds.push("call.outcome = 'ok'".to_owned());
    if filter.provider.is_none() {
        conds.push("call.provider LIKE 'anthropic%'".to_owned());
    }
    let sql = format!(
        "SELECT call.session_id, call.provider, call.ts_ms, COALESCE(call.account, ''), \
         COALESCE(call.model_served, call.model_requested), COALESCE(call.input_tokens, 0), \
         COALESCE(call.cache_read_tokens, 0), COALESCE(call.cache_write_tokens, 0), \
         COALESCE(call.cache_write_1h_tokens, 0), COALESCE(call.prompt_fingerprint, ''), \
         COALESCE(call.attempt, 0) \
         FROM call {} ORDER BY call.session_id, call.ts_ms",
        where_clause(&conds)
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values), |row| {
        let input = unsigned(row, 5)?;
        let cache_read = unsigned(row, 6)?;
        let cache_write = unsigned(row, 7)?;
        let attempt: i64 = row.get(10)?;
        Ok(CallRow {
            session: row.get(0)?,
            provider: row.get(1)?,
            call: CacheCall {
                prefix: input + cache_read + cache_write,
                cache_read,
                cache_write_1h: unsigned(row, 8)?,
                model: row.get(4)?,
                account: row.get(3)?,
                fingerprint: row.get(9)?,
                ts_ms: row.get(2)?,
                attempt: u32::try_from(attempt)
                    .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(10, attempt))?,
                reload_between: false,
            },
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

struct CauseRow {
    cause: String,
    misses: u64,
    lost: u64,
    extra_usd: f64,
}

/// The prompt-cache report of the calls `filter` selects, as text. Each consecutive pair of calls in
/// one session whose previous prefix is at least `min_prefix` tokens is a continuation, split by a
/// daemon reload between the two calls and by a changed prompt fingerprint. A continuation is a
/// miss when the previous prefix was short by at least the provider's miss tolerance (1024 tokens
/// default, 2048 for OpenAI, 3072 for Gemini). A miss is named by its cause, and the causes are
/// listed by extra cost, largest first. `agent_dir` prices the calls and
/// `daemon_dir` holds the daemon's `daemon.log` files. Method:
/// `cache-misses.py` in the store named by `orchestrate.store`.
pub fn cache_report_text(
    conn: &Connection,
    filter: &Filter,
    min_prefix: u64,
    agent_dir: &Path,
    daemon_dir: &Path,
) -> anyhow::Result<String> {
    let rows = cache_rows(conn, filter)?;
    let reloads = reload_times(daemon_dir)?;
    let catalog = frank_ai::catalog::load_merged(agent_dir)?;
    // Keyed by (a reload lies between, the fingerprint changed): (pairs, missed).
    let mut continuations: BTreeMap<(bool, bool), (u64, u64)> = BTreeMap::new();
    let mut tally: BTreeMap<String, (u64, u64, f64)> = BTreeMap::new();
    for pair in rows.windows(2) {
        let (prev, cur) = (&pair[0], &pair[1]);
        if prev.session != cur.session || prev.call.prefix < min_prefix {
            continue;
        }
        let mut call = cur.call.clone();
        let first_after = reloads.partition_point(|reload| *reload <= prev.call.ts_ms);
        call.reload_between = reloads
            .get(first_after)
            .is_some_and(|reload| *reload <= call.ts_ms);
        let changed = prev.call.fingerprint != call.fingerprint;
        let cell = continuations
            .entry((call.reload_between, changed))
            .or_default();
        cell.0 += 1;
        if !is_miss(&prev.call, &call, &cur.provider) {
            continue;
        }
        cell.1 += 1;
        let moved = if changed {
            moved_blocks(conn, &prev.call.fingerprint, &call.fingerprint)?
        } else {
            None
        };
        let cause = cache_cause(&prev.call, &call, moved.as_deref());
        let lost = prev.call.prefix - call.cache_read;
        let extra = extra_usd(
            &catalog,
            &cur.provider,
            &call.model,
            prev.call.prefix,
            lost,
            call.cache_write_1h > 0,
        );
        let entry = tally.entry(cause).or_default();
        entry.0 += 1;
        entry.1 += lost;
        entry.2 += extra;
    }

    let mut causes: Vec<CauseRow> = tally
        .into_iter()
        .map(|(cause, (misses, lost, extra_usd))| CauseRow {
            cause,
            misses,
            lost,
            extra_usd,
        })
        .collect();
    causes.sort_by(|a, b| {
        b.extra_usd
            .total_cmp(&a.extra_usd)
            .then_with(|| a.cause.cmp(&b.cause))
    });
    let pairs: u64 = continuations.values().map(|cell| cell.0).sum();
    let mut out = format!(
        "calls {}, pairs {pairs} with a previous prefix of at least {min_prefix} tokens\n\n",
        rows.len()
    );
    out.push_str("continuation  fingerprint  pairs  missed\n");
    for (reload, changed) in [(false, false), (false, true), (true, false), (true, true)] {
        let (pairs, missed) = continuations
            .get(&(reload, changed))
            .copied()
            .unwrap_or_default();
        let restart = if reload { "restart" } else { "no restart" };
        let fingerprint = if changed { "changed" } else { "same" };
        writeln!(
            out,
            "{restart:<12}  {fingerprint:<11}  {pairs:>5}  {missed:>6}"
        )?;
    }
    out.push_str(
        "\ncause                                              misses  lost tokens  extra USD\n",
    );
    for row in &causes {
        writeln!(
            out,
            "{:<50}  {:>6}  {:>11}  {:>9.4}",
            row.cause, row.misses, row.lost, row.extra_usd
        )?;
    }
    Ok(out)
}

/// Extra cost in USD of re-writing `lost` tokens as a cache write instead of a read. The rates are
/// the `provider/model` catalog row's, or the `anthropic` row's, at the tier the previous prefix
/// selects. A one-hour write costs twice the input rate. A row without the rates counts as zero.
fn extra_usd(
    catalog: &[frank_ai::catalog::ModelRow],
    provider: &str,
    model: &str,
    prefix: u64,
    lost: u64,
    one_hour: bool,
) -> f64 {
    let rows = catalog;
    let row = rows
        .iter()
        .find(|row| row.model.provider == provider && row.model.id == model)
        .or_else(|| {
            rows.iter()
                .find(|row| row.model.provider == "anthropic" && row.model.id == model)
        });
    let Some(row) = row else {
        return 0.0;
    };
    let count = Usage {
        input: Some(prefix),
        cache_read: Some(0),
        cache_write: Some(0),
        ..Usage::default()
    };
    let Some(Rates {
        input: Some(input),
        cache_read: Some(read),
        cache_write: Some(write),
        ..
    }) = row.model.cost.rates_for(&count)
    else {
        return 0.0;
    };
    let write = if one_hour { Price(2 * input.0) } else { write };
    // Prices are nano-USD per million tokens: tokens * price / 1e6 is nano-USD, / 1e9 is USD.
    lost as f64 * (write.0 - read.0) as f64 / 1e15
}

/// The block names whose sha differs between two fingerprints, or that one side lacks. `None` when
/// either fingerprint has no `prompt_block` rows: the names are unknown, not all moved.
fn moved_blocks(
    conn: &Connection,
    before: &str,
    after: &str,
) -> anyhow::Result<Option<Vec<String>>> {
    let before = prompt_blocks(conn, before)?;
    let after = prompt_blocks(conn, after)?;
    if before.is_empty() || after.is_empty() {
        return Ok(None);
    }
    let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    Ok(Some(
        names
            .into_iter()
            .filter(|name| before.get(*name) != after.get(*name))
            .cloned()
            .collect(),
    ))
}

/// The block name to sha of one fingerprint's `prompt_block` rows.
fn prompt_blocks(conn: &Connection, fingerprint: &str) -> anyhow::Result<BTreeMap<String, String>> {
    let mut statement =
        conn.prepare_cached("SELECT block, sha FROM prompt_block WHERE fingerprint = ?1")?;
    let rows = statement.query_map(params![fingerprint], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<BTreeMap<String, String>>>()?)
}
