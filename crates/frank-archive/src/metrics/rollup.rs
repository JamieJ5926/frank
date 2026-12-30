//! The per-day rollup of the `call` rows, so a report over a long window reads a few hundred rows
//! instead of every call. It is derived from `call`, which is derived from the journal, so either
//! layer can be rebuilt from the one below.
//!
//! Every measure is a sum plus a count. An average is a sum over its count, and a count of zero
//! means the value is unknown. `first_ts` and `last_ts` are the one exception: they are min and max,
//! which cannot be subtracted, so `write_span` widens them from the session's rows, and recomputes
//! them from `call` for a group whose span may have shrunk.
//!
//! Prune cuts at a bucket boundary. A day is either kept with all its call rows and rollup row, or
//! dropped with both, so the rollup never describes a day whose calls are gone.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use frank_types::fnv1a_64;
use rusqlite::types::Value;
use rusqlite::{
    Connection, OptionalExtension, Params, Row, Transaction, TransactionBehavior, params,
    params_from_iter,
};

use crate::metrics::{quota_history, schema};
mod cap;
pub mod readiness;
use cap::cap_to;

pub use crate::metrics::quota_history::{copy_daily, daily_copy_due};

pub const BUCKET_MS: i64 = 86_400_000;

const COUNTER_COUNT: usize = 26;
type Counters = [i64; COUNTER_COUNT];

const COUNTERS: [(&str, &str); COUNTER_COUNT] = [
    ("calls", "COUNT(*)"),
    ("ok", "COUNT(CASE WHEN outcome = 'ok' THEN 1 END)"),
    (
        "failed",
        "COUNT(*) - COUNT(CASE WHEN outcome = 'ok' THEN 1 END)",
    ),
    ("unknown_input", "COUNT(*) - COUNT(input_tokens)"),
    ("unknown_cost", "COUNT(*) - COUNT(cost_nano)"),
    ("unknown_output", "COUNT(*) - COUNT(output_tokens)"),
    ("unknown_cache_read", "COUNT(*) - COUNT(cache_read_tokens)"),
    ("unknown_cache_write", "COUNT(*) - COUNT(cache_write_tokens)"),
    ("unknown_reasoning", "COUNT(*) - COUNT(reasoning_tokens)"),
    ("zero_token_calls", "COUNT(CASE WHEN total_tokens = 0 THEN 1 END)"),
    ("input_tokens", "COALESCE(SUM(input_tokens), 0)"),
    ("output_tokens", "COALESCE(SUM(output_tokens), 0)"),
    ("cache_read_tokens", "COALESCE(SUM(cache_read_tokens), 0)"),
    ("cache_write_tokens", "COALESCE(SUM(cache_write_tokens), 0)"),
    (
        "cache_write_1h_tokens",
        "COALESCE(SUM(cache_write_1h_tokens), 0)",
    ),
    ("reasoning_tokens", "COALESCE(SUM(reasoning_tokens), 0)"),
    ("total_tokens", "COALESCE(SUM(total_tokens), 0)"),
    ("cost_nano", "COALESCE(SUM(cost_nano), 0)"),
    (
        "latency_sum_ms",
        "COALESCE(SUM(CASE WHEN done_ms - request_start_ms >= 0 THEN done_ms - request_start_ms END), 0)",
    ),
    (
        "latency_n",
        "COUNT(CASE WHEN done_ms - request_start_ms >= 0 THEN 1 END)",
    ),
    (
        "ttft_sum_ms",
        "COALESCE(SUM(CASE WHEN first_token_ms - request_start_ms >= 0 THEN first_token_ms - request_start_ms END), 0)",
    ),
    (
        "ttft_n",
        "COUNT(CASE WHEN first_token_ms - request_start_ms >= 0 THEN 1 END)",
    ),
    (
        "tps_sum",
        "COALESCE(SUM(CASE WHEN output_tokens IS NOT NULL AND done_ms - request_start_ms > 0 THEN output_tokens * 1000000 / (done_ms - request_start_ms) END), 0)",
    ),
    (
        "tps_n",
        "COUNT(CASE WHEN output_tokens IS NOT NULL AND done_ms - request_start_ms > 0 THEN 1 END)",
    ),
    (
        "timed_output_tokens",
        "COALESCE(SUM(CASE WHEN output_tokens IS NOT NULL AND done_ms - request_start_ms >= 0 THEN output_tokens END), 0)",
    ),
    (
        "timed_latency_ms",
        "COALESCE(SUM(CASE WHEN output_tokens IS NOT NULL AND done_ms - request_start_ms >= 0 THEN done_ms - request_start_ms END), 0)",
    ),
];

const KEY_COLUMNS: [&str; 7] = [
    "bucket_ms",
    "provider",
    "model_served",
    "account",
    "lane",
    "outcome",
    "cost_source",
];

fn rollup_columns() -> Vec<&'static str> {
    let mut columns = vec!["structure_revision"];
    columns.extend(KEY_COLUMNS);
    columns.extend(COUNTERS.iter().map(|(name, _)| *name));
    columns.extend(["first_ts", "last_ts"]);
    columns
}

/// FNV-1a 64 over the rollup column list and the dedupe marker, masked positive. A column change, or
/// a change to which call rows the rollup counts, yields a new revision, so rows written under the old
/// shape are never read as current.
pub fn structure_revision() -> i64 {
    let shape = format!("{}\ndedupe=copied0", rollup_columns().join(","));
    let hash = fnv1a_64(shape.as_bytes());
    (hash & 0x7fff_ffff_ffff_ffff) as i64
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    bucket_ms: i64,
    provider: String,
    model_served: String,
    account: String,
    lane: String,
    outcome: String,
    cost_source: String,
}

#[derive(Debug)]
struct Measures {
    counters: Counters,
    span: (i64, i64),
}

#[derive(Debug)]
pub struct Snapshot {
    stale: bool,
    groups: BTreeMap<Key, Measures>,
}

pub fn snapshot(conn: &Connection, session_id: &str) -> anyhow::Result<Snapshot> {
    Ok(Snapshot {
        stale: !readiness::generation_current(conn)?,
        groups: read_groups(conn, Some(session_id))?,
    })
}

/// Call rows `read_entry` has returned since the last reset. The counter is for measuring a read
/// path, `FRANK_METRICS_READ_COUNTER`.
static CALL_ROW_READS: AtomicU64 = AtomicU64::new(0);

pub fn call_row_reads() -> u64 {
    CALL_ROW_READS.load(Ordering::Relaxed)
}

pub fn reset_call_row_reads() {
    CALL_ROW_READS.store(0, Ordering::Relaxed);
}

/// The groups of one call row, read by its entry id.
pub fn snapshot_entry(
    conn: &Connection,
    session_id: &str,
    entry_id: &str,
) -> anyhow::Result<Snapshot> {
    Ok(Snapshot {
        stale: !readiness::generation_current(conn)?,
        groups: read_entry(conn, session_id, entry_id)?,
    })
}

/// Call it after the one call row `entry_id` changed, inside the same transaction.
pub fn advance_entry(
    conn: &Connection,
    session_id: &str,
    entry_id: &str,
    before: &Snapshot,
) -> anyhow::Result<()> {
    if before.stale {
        rebuild_rows(conn)?;
        return Ok(());
    }
    let after = read_entry(conn, session_id, entry_id)?;
    write_changes(conn, &before.groups, &after)
}

/// Call it after the call rows change, inside the same transaction.
pub fn advance(conn: &Connection, session_id: &str, before: &Snapshot) -> anyhow::Result<()> {
    if before.stale {
        rebuild_rows(conn)?;
        return Ok(());
    }
    let after = read_groups(conn, Some(session_id))?;
    write_changes(conn, &before.groups, &after)
}

/// Writes what changed between `before` and `after` to the rollup: each group's counters, then its
/// span. A group left with no calls is deleted. Only a group written here can reach zero calls, so
/// only its row is checked, by primary key.
fn write_changes(
    conn: &Connection,
    before: &BTreeMap<Key, Measures>,
    after: &BTreeMap<Key, Measures>,
) -> anyhow::Result<()> {
    let revision = structure_revision();
    let touched: BTreeSet<&Key> = before.keys().chain(after.keys()).collect();
    let sql = upsert_sql();
    for &key in &touched {
        let mut delta: Counters = [0; COUNTER_COUNT];
        if let Some(measures) = before.get(key) {
            for (slot, value) in delta.iter_mut().zip(measures.counters) {
                *slot -= value;
            }
        }
        if let Some(measures) = after.get(key) {
            for (slot, value) in delta.iter_mut().zip(measures.counters) {
                *slot += value;
            }
        }
        if delta.iter().any(|value| *value != 0) {
            write_group(conn, sql, revision, key, &delta, None)?;
            conn.prepare_cached(DROP_IF_EMPTY_SQL)?.execute(params![
                revision,
                key.bucket_ms,
                key.provider,
                key.model_served,
                key.account,
                key.lane,
                key.outcome,
                key.cost_source,
            ])?;
        }
    }
    for key in touched {
        write_span(
            conn,
            revision,
            key,
            before.get(key).map(|measures| measures.span),
            after.get(key).map(|measures| measures.span),
        )?;
    }
    Ok(())
}

/// Sets one group's span after the session's rows in it changed. `before` and `after` are the
/// (first, last) `ts_ms` of those rows, `None` when the session had or has none in the group.
///
/// While `after` covers `before`, every time the session held lies between two rows it holds now,
/// so widening the stored span by `after` gives what `rebuild_from_calls` would, however many rows
/// were added, dropped or replaced, and `call` is not read. The group is widened even when `before`
/// equals `after`: a copy removed earlier in the same transaction recomputes the span while the
/// session's rows are half written. Otherwise the span may have shrunk, and `span_sql` searches
/// `call`.
fn write_span(
    conn: &Connection,
    revision: i64,
    key: &Key,
    before: Option<(i64, i64)>,
    after: Option<(i64, i64)>,
) -> anyhow::Result<()> {
    match after {
        Some((first, last))
            if before
                .is_none_or(|(old_first, old_last)| first <= old_first && last >= old_last) =>
        {
            conn.prepare_cached(WIDEN_SPAN_SQL)?.execute(params![
                revision,
                key.bucket_ms,
                key.provider,
                key.model_served,
                key.account,
                key.lane,
                key.outcome,
                key.cost_source,
                first,
                last,
            ])?;
        }
        _ => {
            conn.prepare_cached(span_sql())?.execute(params![
                revision,
                key.bucket_ms,
                key.provider,
                key.model_served,
                key.account,
                key.lane,
                key.outcome,
                key.cost_source,
            ])?;
        }
    }
    Ok(())
}

pub fn rebuild_from_calls(conn: &Connection) -> anyhow::Result<u64> {
    let tx = conn.unchecked_transaction()?;
    let rows = rebuild_rows(&tx)?;
    tx.commit()?;
    Ok(rows)
}

// Memoized per connection in `readiness`: a proven generation stays current on that connection
// until `data_version` moves, so the probes below run once per connection, not per call.
pub fn ensure_generation(conn: &Connection) -> anyhow::Result<()> {
    readiness::ensure_generation(conn)
}
pub(crate) fn ensure_generation_uncached(conn: &Connection) -> anyhow::Result<()> {
    migrate_columns(conn)?;
    if !generation_is_current(conn)? {
        rebuild_from_calls(conn)?;
    }
    // No stamp on the `ingest` meta row: its `structure_revision` is `schema::STRUCTURE_REVISION`,
    // owned by `schema::apply`; the rollup's own revision lives in its rows.
    Ok(())
}

const ADDED_COLUMNS: [&str; 6] = [
    "unknown_output",
    "unknown_cache_read",
    "unknown_cache_write",
    "unknown_reasoning",
    "timed_output_tokens",
    "timed_latency_ms",
];

/// Drops and re-creates the rollup table when it predates `ADDED_COLUMNS`. The rollup is derived
/// from `call`, so it is dropped rather than altered; the rebuild that follows in `ensure_generation`
/// refills it from the call rows.
fn migrate_columns(conn: &Connection) -> anyhow::Result<()> {
    let mut statement = conn.prepare_cached("SELECT name FROM pragma_table_info('rollup')")?;
    let present: BTreeSet<String> = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if ADDED_COLUMNS.iter().all(|name| present.contains(*name)) {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch("DROP TABLE IF EXISTS rollup")?;
    schema::apply(&tx)?;
    tx.commit()?;
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub retention_days: u64,
    pub cutoff_ms: i64,
    pub calls: u64,
    pub tool_calls: u64,
    pub rollup_rows: u64,
    pub events: u64,
    pub prompt_blocks: u64,
    pub pending_calls: u64,
    pub quota_snapshots: u64,
    /// Why quota snapshots older than the cutoff were kept: their copy to the history file failed. Empty when
    /// every copy was written.
    pub quota_copy_stop: String,
    pub hits: u64,
    pub batches: u64,
    pub longest_hold_ms: u64,
    pub already_pruned: bool,
    pub capped: bool,
    pub cap_cutoff_ms: i64,
    /// The newest cutoff a ledger day deleted under the byte cap; the only one the saved cutoff may take.
    pub ledger_cap_cutoff_ms: i64,
    pub file_bytes: u64,
    /// Why the byte cap stopped short; empty when it reached its size or did not run.
    pub cap_stop: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Reclaim {
    pub converted: bool,
    pub pages_freed: u64,
}

/// Deletes rows older than the retention window, cut at the last bucket boundary at or before
/// `now_ms - retention_days`. `event`, `pending_call` and a `tool_call` with a null `started_ms`
/// go when the session has no `call` at or after the cutoff, which also drops rows left behind by
/// an earlier prune that already deleted the calls. A `prompt_block` goes when no call at or after
/// the cutoff carries its fingerprint, including a fingerprint no call still names. Snapshots go by
/// `observed_at_ms`. A `tool_call` with `started_ms` set goes by that time. These run before the
/// `call` delete. Then `call` and `rollup` go by `ts_ms` and `bucket_ms`, and transcript search `hit`
/// rows (with their `hit_fts` rows) go by `ts_ms`. A zero retention deletes nothing by age.
///
/// Quota snapshots come from live polls and cannot be rebuilt, so each window of them, under retention and the
/// byte cap alike, is copied to a file beside the index before its delete (`quota_history`). When a copy fails,
/// the rows stay, `PruneReport::quota_copy_stop` says why, and every other table still prunes.
///
/// Then, when `max_db_bytes` is set and the file is over it, `cap_to` brings the file down to it: the FTS
/// index is merged and the free pages returned, then the oldest UTC days go, one day at a time, while the rows
/// the cap may still delete hold enough data to free a page; when they do not, none of them is deleted.
/// Ledger tables (`call` and the tables `delete_past` ages with it) keep the newest
/// max(`retention_days`, 1) days; transcript search `hit` rows, which are derived and rebuildable, may go one
/// UTC day at a time back to the newest UTC day only, so a file over the cap shrinks through its hits even
/// when every row is inside the retention window. The index is never wiped, and a hit-only group never
/// advances the stored cutoff, which names the ledger floor the retention prune reached; a ledger day the
/// cap deleted advances it, so those deleted ledger rows cannot resurrect on re-ingest. A stop is named in
/// `PruneReport::cap_stop`.
///
/// Each table is planned in rowid windows of `batch_rows`, and a window that had a matching row when it was
/// planned (`matching_windows`) is deleted in sub-windows, one write transaction each. The byte cap's FTS
/// merge and vacuum steps are one transaction each too (`timed_write`), so the write lock is held for one step
/// and never for a whole day or prune. `batch_rows` only caps a step's rows or pages; `BatchSize` adapts
/// each step to hold the lock about `TARGET_HOLD`.
/// The retention cutoff is stored last, after every window, so a run that
/// stopped part way leaves the old cutoff and the next run repeats the deletes that remain. A cap ledger day
/// stores its cutoff before its deletes. The stored cutoff only rises while pruning is on, except that one
/// past the start of the current day is lowered to it.
/// The byte cap deletes oldest-first, a UTC day at a time; ledger tables stop at the retention floor,
/// hit rows continue alone to the newest UTC day.
///
/// Before any delete, `externalize_hit_fts` drops the text copy an older `hit_fts` kept, so the cap
/// counts those pages as free.
///
/// A file still in default vacuum mode (`PRAGMA auto_vacuum = 0`) is converted by a full VACUUM
/// before the byte cap when it is over `max_db_bytes`, for either caller, because without the
/// conversion a delete returns no page to the file and the cap could never bring it under. A file
/// at or under the cap is converted only by `reclaim`, which `frank usage --prune` calls and which
/// honours `metrics.vacuumFreePercent` (`0` never shrinks a file at or under the cap). If that
/// conversion VACUUM fails without a database lock, `PruneReport::cap_stop` names the error, the
/// byte cap is skipped, and the prune still stores its cutoff, so the next pass does not repeat
/// the deletes that already committed; a database-lock error is returned for the caller to retry.
pub fn prune(
    conn: &Connection,
    retention_days: u64,
    now_ms: i64,
    batch_rows: u64,
    max_db_bytes: u64,
) -> anyhow::Result<PruneReport> {
    let mut walk = Walk::default();
    crate::session_search::schema::externalize_hit_fts(conn, batch_rows, &mut walk)?;
    if retention_days == 0 && max_db_bytes == 0 {
        conn.execute("DELETE FROM retention", [])?;
        return Ok(PruneReport {
            retention_days,
            ..PruneReport::default()
        });
    }
    let batch = i64::try_from(batch_rows.max(1))?;
    let mut report = PruneReport {
        retention_days,
        ..PruneReport::default()
    };
    // A cutoff past today's start would make ingest drop every new call. One an earlier run stored from a row
    // dated in the future comes back to today, before anything below reads it.
    let today_ms = now_ms - now_ms.rem_euclid(BUCKET_MS);
    conn.execute(
        "UPDATE retention SET cutoff_ms = ?1 WHERE id = 1 AND cutoff_ms > ?1",
        params![today_ms],
    )?;
    let mut final_cutoff = 0;
    if retention_days > 0 {
        let window_ms = i64::try_from(retention_days)?
            .checked_mul(BUCKET_MS)
            .context("retention window overflows")?;
        let boundary = now_ms
            .checked_sub(window_ms)
            .context("retention window reaches before the representable past")?;
        let cutoff_ms = boundary - boundary.rem_euclid(BUCKET_MS);
        report.cutoff_ms = cutoff_ms;
        // Rows older than the cutoff that a session file adds after this day's prune (a file new to the
        // index, or a write that races the walk) survive until the next UTC day's prune, which removes them.
        if stored_cutoff(conn)? >= cutoff_ms {
            report.already_pruned = true;
        } else {
            let plan = plan_past(conn, cutoff_ms, batch)?;
            delete_past(conn, &plan, batch, &mut walk, &mut report)?;
            final_cutoff = cutoff_ms;
        }
    }
    if max_db_bytes > 0 {
        report.file_bytes = file_bytes(conn)?;
        let mode: i64 = conn.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
        if mode != 2 && report.file_bytes > max_db_bytes {
            // Before any delete: a deleted page in default mode stays in the file, so the cap could never reach it.
            // A file over the bound converts for either caller, because the daemon's pass is the only prune
            // that runs on its own and nothing else would ever convert the file.
            match conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;") {
                Ok(()) => report.file_bytes = file_bytes(conn)?,
                // A lock is the caller's to retry (the daemon retries the whole prune on it).
                Err(error)
                    if crate::session_archive::LostCause::of_sqlite(&error)
                        == Some(crate::session_archive::LostCause::DatabaseLock) =>
                {
                    return Err(error.into());
                }
                // Any other failure leaves the file in default vacuum mode: name it in cap_stop and
                // keep the report and the cutoff stored below, so the next pass does not repeat the
                // deletes that already committed.
                Err(error) => {
                    report.cap_stop = format!("the default-vacuum conversion VACUUM failed: {error:#}");
                }
            }
        }
        if report.cap_stop.is_empty() && report.file_bytes > max_db_bytes {
            cap_to(
                conn,
                max_db_bytes,
                retention_days,
                batch_rows,
                today_ms,
                &mut walk,
                &mut report,
            )?;
        }
    }
    let stored = final_cutoff.max(report.ledger_cap_cutoff_ms);
    if stored > 0 {
        conn.execute(
            "INSERT INTO retention (id, cutoff_ms) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET cutoff_ms = max(cutoff_ms, excluded.cutoff_ms)",
            params![stored],
        )?;
    }
    report.batches = walk.batches;
    report.longest_hold_ms = walk.longest_hold_ms;
    report.quota_copy_stop = walk.quota_copy_stop;
    if !report.quota_copy_stop.is_empty() {
        eprintln!(
            "frank: metrics prune kept the old quota snapshots, because their copy failed: {}",
            report.quota_copy_stop
        );
    }
    Ok(report)
}

const WRITER_GAP_MS: u64 = 110;
/// How long a prune leaves the write lock free. A writer waiting in SQLite's busy handler polls at most 100 ms
/// apart, so a gap longer than that lets it in.
const WRITER_GAP: Duration = Duration::from_millis(WRITER_GAP_MS);

const HOLD_PER_GAP_SECS: u64 = 1;
/// Lock time a prune takes, over as many steps as that is, before it leaves `WRITER_GAP`. Steps run back to
/// back, so without the gap a waiting writer can miss every free moment until its busy timeout.
const HOLD_PER_GAP: Duration = Duration::from_secs(HOLD_PER_GAP_SECS);

/// The lock time a write batch aims at.
const TARGET_HOLD: Duration = Duration::from_millis(500);
/// The rows or pages of the first batch of each kind, when the cap allows it.
const FIRST_BATCH: i64 = 100;

/// The current size of one kind of write batch, in rows or pages; 0 before the first batch adapts it.
#[derive(Default)]
pub(crate) struct BatchSize {
    size: i64,
}

impl BatchSize {
    /// The size of the next batch, at least 1 and at most `cap`.
    pub(crate) fn next(&self, cap: i64) -> i64 {
        let size = if self.size == 0 {
            FIRST_BATCH
        } else {
            self.size
        };
        size.min(cap).max(1)
    }

    /// Resizes from how long the last batch held the lock: a hold over `TARGET_HOLD` scales the size down in
    /// proportion, one under half of it doubles the size up to `cap`. A row delete adapts through `adapt_rows`,
    /// which holds back growth after a sparse batch.
    pub(crate) fn adapt(&mut self, held: Duration, cap: i64) {
        let size = self.next(cap);
        self.size = if held > TARGET_HOLD {
            // Less than `size`, because `held` is over the target, so it fits.
            let scaled = u128::from(size.unsigned_abs()) * TARGET_HOLD.as_nanos() / held.as_nanos();
            i64::try_from(scaled).map_or(size, |scaled| scaled.max(1))
        } else if held < TARGET_HOLD / 2 {
            size.saturating_mul(2).min(cap)
        } else {
            size
        };
    }

    /// `adapt` for a row delete that removed `deleted` rows from a rowid sub-window of `span`: the size may only
    /// grow when the batch was at least half full, because a sparse range's short hold says nothing about the
    /// next dense one. A hold over `TARGET_HOLD` shrinks it either way.
    fn adapt_rows(&mut self, held: Duration, cap: i64, deleted: u64, span: i64) {
        let sparse = deleted.saturating_mul(2) < span.unsigned_abs();
        if !sparse || held > TARGET_HOLD {
            self.adapt(held, cap);
        }
    }
}

/// Runs `work` in its own write transaction, begun with BEGIN IMMEDIATE so the lock comes before its first read,
/// and records how long the lock was held (not the wait for it) in `walk`, `last_hold` included. Once the steps since the last gap
/// have held the lock for `HOLD_PER_GAP`, waits `WRITER_GAP` after the commit. An error drops the transaction,
/// which rolls it back.
pub(crate) fn timed_write<T>(
    conn: &Connection,
    walk: &mut Walk,
    work: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let started = Instant::now();
    let value = work()?;
    tx.commit()?;
    walk.last_hold = walk.held(started)?;
    Ok(value)
}

/// The oldest `ts_ms` of any call or hit row, or None when both tables are empty.
fn oldest_ts(conn: &Connection) -> anyhow::Result<Option<i64>> {
    Ok(conn.query_row(
        "SELECT MIN(ts_ms) FROM (SELECT MIN(ts_ms) AS ts_ms FROM call UNION ALL SELECT MIN(ts_ms) FROM hit)",
        [],
        |row| row.get(0),
    )?)
}

/// The oldest `ts_ms` of any hit row, or None when the table is empty.
fn oldest_hit_ts(conn: &Connection) -> anyhow::Result<Option<i64>> {
    Ok(conn.query_row("SELECT MIN(ts_ms) FROM hit", [], |row| row.get(0))?)
}

/// Measures the database file as `PRAGMA page_count` times `PRAGMA page_size`.
fn file_bytes(conn: &Connection) -> anyhow::Result<u64> {
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    Ok(u64::try_from(pages.saturating_mul(page_size).max(0))?)
}

/// The size the file has once its free pages are returned: `PRAGMA page_count` less `PRAGMA freelist_count`,
/// times `PRAGMA page_size`.
fn live_bytes(conn: &Connection) -> anyhow::Result<u64> {
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    let free: i64 = conn.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    Ok(u64::try_from(pages.saturating_sub(free).max(0))?.saturating_mul(u64::try_from(page_size)?))
}

/// The `PruneReport` count a table's deleted rows go to.
type Count = fn(&mut PruneReport) -> &mut u64;

/// The tables a ledger cutoff ages ahead of `hit`, in delete order, each with the condition its rows go by
/// (`?1` is the cutoff).
const PAST: [(&str, &str, Count); 7] = [
    (quota_history::TABLE, "observed_at_ms < ?1", |report| {
        &mut report.quota_snapshots
    }),
    // A session with no call at or after the cutoff includes one whose calls an earlier prune
    // already removed. Those leftover rows have no time column of their own.
    (
        "event",
        "NOT EXISTS (SELECT 1 FROM call WHERE call.session_id = event.session_id AND call.ts_ms >= ?1)",
        |report| &mut report.events,
    ),
    (
        "pending_call",
        "NOT EXISTS (SELECT 1 FROM call WHERE call.session_id = pending_call.session_id AND call.ts_ms >= ?1)",
        |report| &mut report.pending_calls,
    ),
    (
        "prompt_block",
        "NOT EXISTS (SELECT 1 FROM call WHERE call.prompt_fingerprint = prompt_block.fingerprint AND call.ts_ms >= ?1)",
        |report| &mut report.prompt_blocks,
    ),
    // tool_call.entry_id is the tool-result message, not call.entry_id, so a join on entry_id
    // matches nothing. A null start ages with the session: no call at or after the cutoff, including
    // a session whose calls are already gone.
    (
        "tool_call",
        "(started_ms IS NOT NULL AND started_ms < ?1) OR (started_ms IS NULL AND NOT EXISTS (SELECT 1 FROM call WHERE call.session_id = tool_call.session_id AND call.ts_ms >= ?1))",
        |report| &mut report.tool_calls,
    ),
    ("call", "ts_ms < ?1", |report| &mut report.calls),
    ("rollup", "bucket_ms < ?1", |report| &mut report.rollup_rows),
];

const OLD_HIT: &str = "ts_ms < ?1";

/// What one cutoff deletes: the rowid windows to visit, by their low end.
struct Plan {
    cutoff_ms: i64,
    /// One list per `PAST` table, in that order; empty when the plan deletes hit rows alone.
    past: Vec<Vec<i64>>,
    hits: Vec<i64>,
}

/// The rowid windows of `batch` rows in which `table` has a row that matches `condition`. They are found
/// before the write lock is taken, because reading a big file's empty windows under the lock would block
/// other writers for many seconds. Each window is read by its own statement, so no long read transaction
/// is held.
fn matching_windows(
    conn: &Connection,
    table: &str,
    condition: &str,
    cutoff_ms: i64,
    batch: i64,
) -> anyhow::Result<Vec<i64>> {
    let max: i64 = conn.query_row(
        &format!("SELECT COALESCE(MAX(rowid), 0) FROM {table}"),
        [],
        |row| row.get(0),
    )?;
    let sql =
        format!("SELECT 1 FROM {table} WHERE rowid > ?2 AND rowid <= ?3 AND ({condition}) LIMIT 1");
    let mut windows = Vec::new();
    let mut lo = 0;
    while lo < max {
        let hi = lo.saturating_add(batch);
        if has_row(conn, &sql, params![cutoff_ms, lo, hi])? {
            windows.push(lo);
        }
        lo = hi;
    }
    Ok(windows)
}

/// Plans the delete of the `hit` rows older than `cutoff_ms`.
fn plan_hits(conn: &Connection, cutoff_ms: i64, batch: i64) -> anyhow::Result<Plan> {
    Ok(Plan {
        cutoff_ms,
        past: Vec::new(),
        hits: matching_windows(conn, "hit", OLD_HIT, cutoff_ms, batch)?,
    })
}

/// Plans the delete of the rows older than `cutoff_ms` from every table a prune covers. Each condition
/// reads only its own row and the calls at or after the cutoff, which the deletes never touch, so all
/// tables are planned up front.
fn plan_past(conn: &Connection, cutoff_ms: i64, batch: i64) -> anyhow::Result<Plan> {
    let past = PAST
        .iter()
        .map(|(table, condition, _)| matching_windows(conn, table, condition, cutoff_ms, batch))
        .collect::<anyhow::Result<_>>()?;
    Ok(Plan {
        past,
        ..plan_hits(conn, cutoff_ms, batch)?
    })
}

/// Deletes what `plan` names, accumulating each count into `report`.
fn delete_past(
    conn: &Connection,
    plan: &Plan,
    batch: i64,
    walk: &mut Walk,
    report: &mut PruneReport,
) -> anyhow::Result<()> {
    for ((table, condition, count), windows) in PAST.iter().zip(&plan.past) {
        *count(report) += if *table == quota_history::TABLE {
            delete_quota_snapshots(conn, condition, plan.cutoff_ms, windows, batch, walk)?
        } else {
            delete_by_rowid(conn, table, condition, plan.cutoff_ms, windows, batch, walk)?
        };
    }
    report.hits += delete_hits(conn, plan.cutoff_ms, &plan.hits, batch, walk)?;
    Ok(())
}

/// Delete windows a prune ran, the longest time any of its transactions held the write lock, and why the quota
/// snapshot copy failed (empty while it has not).
#[derive(Default)]
pub(crate) struct Walk {
    batches: u64,
    longest_hold_ms: u64,
    held_since_gap: Duration,
    quota_copy_stop: String,
    /// How long the last `timed_write` held the lock.
    pub(crate) last_hold: Duration,
    /// Batch size of the row deletes.
    pub(crate) rows: BatchSize,
    /// Batch size of the `hit_fts` merge steps, in pages.
    merge_pages: BatchSize,
    /// Batch size of the incremental vacuum steps, in pages.
    vacuum_pages: BatchSize,
}

impl Walk {
    /// Records a lock held since `started` and now released, and leaves `WRITER_GAP` when one is due. Returns
    /// how long it was held.
    fn held(&mut self, started: Instant) -> anyhow::Result<Duration> {
        let held = started.elapsed();
        self.longest_hold_ms = self.longest_hold_ms.max(u64::try_from(held.as_millis())?);
        self.held_since_gap += held;
        if self.held_since_gap >= HOLD_PER_GAP {
            std::thread::sleep(WRITER_GAP);
            self.held_since_gap = Duration::ZERO;
        }
        Ok(held)
    }
}

/// Deletes the rows of `table` that match `condition` (which takes the cutoff as `?1`) in the rowid windows
/// of `batch` rows that start at `windows`, walking each window in consecutive sub-windows of `walk.rows`, one
/// sub-window per write transaction. Returns the rows deleted.
fn delete_by_rowid(
    conn: &Connection,
    table: &str,
    condition: &str,
    cutoff_ms: i64,
    windows: &[i64],
    batch: i64,
    walk: &mut Walk,
) -> anyhow::Result<u64> {
    let sql = format!("DELETE FROM {table} WHERE rowid > ?2 AND rowid <= ?3 AND ({condition})");
    let mut deleted = 0;
    for &window in windows {
        let end = window.saturating_add(batch);
        let mut lo = window;
        while lo < end {
            let hi = lo.saturating_add(walk.rows.next(batch)).min(end);
            let rows = timed_write(conn, walk, || {
                Ok(conn.execute(&sql, params![cutoff_ms, lo, hi])?)
            })?;
            let rows = u64::try_from(rows)?;
            walk.rows.adapt_rows(walk.last_hold, batch, rows, hi - lo);
            deleted += rows;
            walk.batches += 1;
            lo = hi;
        }
    }
    Ok(deleted)
}

/// Deletes quota snapshots as `delete_by_rowid` does, but copies each sub-window's rows to the history files first,
/// in the sub-window's own write transaction, so the rows copied are the rows deleted. The first copy that fails
/// ends this table's deletes for the whole prune. An in-memory index has no directory to copy to.
fn delete_quota_snapshots(
    conn: &Connection,
    condition: &str,
    cutoff_ms: i64,
    windows: &[i64],
    batch: i64,
    walk: &mut Walk,
) -> anyhow::Result<u64> {
    let table = quota_history::TABLE;
    let Some(db) = crate::index::record_path(conn) else {
        return delete_by_rowid(conn, table, condition, cutoff_ms, windows, batch, walk);
    };
    let matching = format!("rowid > ?2 AND rowid <= ?3 AND ({condition})");
    let sql = format!("DELETE FROM {table} WHERE {matching}");
    let mut deleted = 0;
    if !walk.quota_copy_stop.is_empty() {
        return Ok(deleted);
    }
    for &window in windows {
        let end = window.saturating_add(batch);
        let mut lo = window;
        while lo < end {
            let hi = lo.saturating_add(walk.rows.next(batch)).min(end);
            let bounds = [cutoff_ms, lo, hi];
            let mut copy_error = None;
            let rows = timed_write(conn, walk, || {
                match quota_history::copy_rows(conn, &db, &matching, bounds) {
                    Ok(()) => Ok(conn.execute(&sql, bounds)?),
                    Err(error) => {
                        copy_error = Some(error);
                        Ok(0)
                    }
                }
            })?;
            if let Some(error) = copy_error {
                walk.quota_copy_stop = format!("{error:#}");
                return Ok(deleted);
            }
            let rows = u64::try_from(rows)?;
            walk.rows.adapt_rows(walk.last_hold, batch, rows, hi - lo);
            deleted += rows;
            walk.batches += 1;
            lo = hi;
        }
    }
    Ok(deleted)
}

/// Deletes the transcript search `hit` rows older than the cutoff and their `hit_fts` rows, in rowid
/// windows of `batch` rows that start at `windows`, walked in sub-windows of `walk.rows`. A sub-window's
/// `hit_fts` and `hit` deletes share one transaction, so the trigram rows never name a `hit` row that is gone.
fn delete_hits(
    conn: &Connection,
    cutoff_ms: i64,
    windows: &[i64],
    batch: i64,
    walk: &mut Walk,
) -> anyhow::Result<u64> {
    let mut deleted = 0;
    for &window in windows {
        let end = window.saturating_add(batch);
        let mut lo = window;
        while lo < end {
            let hi = lo.saturating_add(walk.rows.next(batch)).min(end);
            let rows = timed_write(conn, walk, || {
                conn.execute(
                    "DELETE FROM hit_fts WHERE rowid IN (SELECT id FROM hit WHERE ts_ms < ?1 AND id > ?2 AND id <= ?3)",
                    params![cutoff_ms, lo, hi],
                )?;
                Ok(conn.execute(
                    "DELETE FROM hit WHERE id > ?2 AND id <= ?3 AND ts_ms < ?1",
                    params![cutoff_ms, lo, hi],
                )?)
            })?;
            let rows = u64::try_from(rows)?;
            walk.rows.adapt_rows(walk.last_hold, batch, rows, hi - lo);
            deleted += rows;
            walk.batches += 1;
            lo = hi;
        }
    }
    Ok(deleted)
}

/// The cutoff the last `prune` stored, or 0 when nothing has been pruned. Survives a rebuild of the index.
pub fn stored_cutoff(conn: &Connection) -> anyhow::Result<i64> {
    Ok(conn
        .query_row("SELECT cutoff_ms FROM retention WHERE id = 1", [], |row| {
            row.get(0)
        })
        .optional()?
        .unwrap_or(0))
}

/// Returns free pages to the filesystem once they reach `free_percent` of the file. An
/// incremental file (`auto_vacuum = 2`, set for new files in `index::open`) gives them back
/// at most `step_pages` at a time, each step its own statement, so other writers are not blocked for a
/// full copy. A file still in the default mode is rewritten only when `full_rewrite` is set, which
/// `frank usage --prune` passes; the rewrite also converts the file to incremental. The daemon
/// never rewrites the file here, because `VACUUM` holds the write lock for the length of the copy;
/// its prune converts a default-vacuum file itself only when the file is over `max_db_bytes`, and
/// never at or under it.
pub fn reclaim(
    conn: &Connection,
    free_percent: u64,
    step_pages: u64,
    full_rewrite: bool,
) -> anyhow::Result<Reclaim> {
    let none = Reclaim {
        converted: false,
        pages_freed: 0,
    };
    if free_percent == 0 {
        return Ok(none);
    }
    let free: i64 = conn.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    let pct = i64::try_from(free_percent).unwrap_or(i64::MAX);
    if pages <= 0 || free.saturating_mul(100) < pages.saturating_mul(pct) {
        return Ok(none);
    }
    let mode: i64 = conn.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
    if mode == 2 {
        // Another writer can grow the freelist between two steps; report only what this call returned.
        return Ok(Reclaim {
            converted: false,
            pages_freed: incremental_vacuum(conn, step_pages, &mut Walk::default())?,
        });
    }
    if !full_rewrite {
        return Ok(none);
    }
    conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")?;
    Ok(Reclaim {
        converted: true,
        pages_freed: u64::try_from(free)?,
    })
}

/// Returns free pages to the filesystem with `PRAGMA incremental_vacuum`, at most `step_pages` at a time
/// (`walk.vacuum_pages`), each step its own write transaction, until the freelist is empty or a step frees nothing. Returns the
/// pages freed. Progress is judged inside the step's own transaction, because another writer can free pages
/// between steps. Each row the pragma returns is one page, so it is stepped to the end.
fn incremental_vacuum(conn: &Connection, step_pages: u64, walk: &mut Walk) -> anyhow::Result<u64> {
    let cap = i64::try_from(step_pages.max(1))?;
    let mut freed = 0;
    loop {
        let free: i64 = conn.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
        if free == 0 {
            return Ok(freed);
        }
        let step = walk.vacuum_pages.next(cap);
        let (before, after) = timed_write(conn, walk, || {
            let before: i64 = conn.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
            let mut statement = conn.prepare(&format!("PRAGMA incremental_vacuum({step})"))?;
            let mut rows = statement.query([])?;
            while rows.next()?.is_some() {}
            let after: i64 = conn.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
            Ok((before, after))
        })?;
        walk.vacuum_pages.adapt(walk.last_hold, cap);
        if after >= before {
            return Ok(freed);
        }
        freed += u64::try_from(before - after)?;
    }
}

fn rebuild_rows(conn: &Connection) -> anyhow::Result<u64> {
    let revision = structure_revision();
    conn.execute("DELETE FROM rollup", [])?;
    let groups = read_groups(conn, None)?;
    let sql = upsert_sql();
    for (key, measures) in &groups {
        write_group(
            conn,
            sql,
            revision,
            key,
            &measures.counters,
            Some(measures.span),
        )?;
    }
    Ok(u64::try_from(groups.len())?)
}

fn generation_is_current(conn: &Connection) -> anyhow::Result<bool> {
    let revision = structure_revision();
    // The primary key leads with structure_revision, so each probe is one index seek.
    if has_row(
        conn,
        "SELECT 1 FROM rollup WHERE structure_revision < ?1 LIMIT 1",
        params![revision],
    )? || has_row(
        conn,
        "SELECT 1 FROM rollup WHERE structure_revision > ?1 LIMIT 1",
        params![revision],
    )? {
        return Ok(false);
    }
    if has_row(
        conn,
        "SELECT 1 FROM rollup WHERE structure_revision = ?1 LIMIT 1",
        params![revision],
    )? {
        return Ok(true);
    }
    Ok(!has_row(conn, "SELECT 1 FROM call LIMIT 1", [])?)
}

fn has_row<P: Params>(conn: &Connection, sql: &str, params: P) -> anyhow::Result<bool> {
    Ok(conn.prepare_cached(sql)?.exists(params)?)
}

fn read_groups(
    conn: &Connection,
    session_id: Option<&str>,
) -> anyhow::Result<BTreeMap<Key, Measures>> {
    let filter = if session_id.is_some() {
        "WHERE copied = 0 AND session_id = ?1"
    } else {
        "WHERE copied = 0"
    };
    let mut statement = conn.prepare(&aggregate_sql(filter))?;
    let mut rows = match session_id {
        Some(id) => statement.query(params![id])?,
        None => statement.query([])?,
    };
    let mut groups = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let (key, measures) = group(row)?;
        groups.insert(key, measures);
    }
    Ok(groups)
}

/// The groups of the one call row `entry_id` names, counted in `CALL_ROW_READS`.
fn read_entry(
    conn: &Connection,
    session_id: &str,
    entry_id: &str,
) -> anyhow::Result<BTreeMap<Key, Measures>> {
    let mut statement = conn.prepare_cached(entry_sql())?;
    let mut rows = statement.query(params![session_id, entry_id])?;
    let mut groups = BTreeMap::new();
    while let Some(row) = rows.next()? {
        CALL_ROW_READS.fetch_add(1, Ordering::Relaxed);
        let (key, measures) = group(row)?;
        groups.insert(key, measures);
    }
    Ok(groups)
}

fn group(row: &Row) -> rusqlite::Result<(Key, Measures)> {
    let key = Key {
        bucket_ms: row.get(0)?,
        provider: row.get(1)?,
        model_served: row.get(2)?,
        account: row.get(3)?,
        lane: row.get(4)?,
        outcome: row.get(5)?,
        cost_source: row.get(6)?,
    };
    let mut counters: Counters = [0; COUNTER_COUNT];
    for (index, slot) in counters.iter_mut().enumerate() {
        *slot = row.get(7 + index)?;
    }
    let measures = Measures {
        counters,
        span: (row.get(7 + COUNTER_COUNT)?, row.get(8 + COUNTER_COUNT)?),
    };
    Ok((key, measures))
}

/// The one-row read of `read_entry`, built once: every call runs the same statement.
fn entry_sql() -> &'static str {
    static SQL: LazyLock<String> =
        LazyLock::new(|| aggregate_sql("WHERE copied = 0 AND session_id = ?1 AND entry_id = ?2"));
    &SQL
}

fn aggregate_sql(filter: &str) -> String {
    let counters = COUNTERS
        .iter()
        .map(|(name, expr)| format!("{expr} AS {name}"))
        .collect::<Vec<_>>()
        .join(",\n  ");
    format!(
        "SELECT ts_ms - ((ts_ms % {BUCKET_MS}) + {BUCKET_MS}) % {BUCKET_MS} AS bucket_ms, \
         provider, COALESCE(model_served, model_requested), COALESCE(account, ''), \
         COALESCE(lane, ''), outcome, cost_source,\n  {counters},\n  MIN(ts_ms), MAX(ts_ms) \
         FROM call {filter} GROUP BY 1, 2, 3, 4, 5, 6, 7"
    )
}

/// The rollup upsert, built once: every call uses the same statement text.
fn upsert_sql() -> &'static str {
    static SQL: LazyLock<String> = LazyLock::new(upsert_sql_text);
    &SQL
}

fn upsert_sql_text() -> String {
    let columns = rollup_columns();
    let placeholders = (1..=columns.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let conflict = columns[..=KEY_COLUMNS.len()].join(", ");
    let sums = COUNTERS
        .iter()
        .map(|(name, _)| format!("{name} = {name} + excluded.{name}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "INSERT INTO rollup ({}) VALUES ({placeholders}) ON CONFLICT({conflict}) DO UPDATE SET {sums}",
        columns.join(", ")
    )
}

/// The span search, built once: every group that needs it uses the same statement text.
fn span_sql() -> &'static str {
    static SQL: LazyLock<String> = LazyLock::new(span_sql_text);
    &SQL
}

fn span_sql_text() -> String {
    let matching = format!(
        "ts_ms >= ?2 AND ts_ms < ?2 + {BUCKET_MS} AND provider = ?3 \
         AND COALESCE(model_served, model_requested) = ?4 AND COALESCE(account, '') = ?5 \
         AND COALESCE(lane, '') = ?6 AND outcome = ?7 AND cost_source = ?8 AND copied = 0"
    );
    format!(
        "UPDATE rollup SET first_ts = (SELECT MIN(ts_ms) FROM call WHERE {matching}), \
         last_ts = (SELECT MAX(ts_ms) FROM call WHERE {matching}) \
         WHERE structure_revision = ?1 AND bucket_ms = ?2 AND provider = ?3 AND model_served = ?4 \
         AND account = ?5 AND lane = ?6 AND outcome = ?7 AND cost_source = ?8"
    )
}

const DROP_IF_EMPTY_SQL: &str = "DELETE FROM rollup WHERE structure_revision = ?1 AND bucket_ms = ?2 \
    AND provider = ?3 AND model_served = ?4 AND account = ?5 AND lane = ?6 AND outcome = ?7 \
    AND cost_source = ?8 AND calls <= 0";
/// Widens a group's span to include the times `?9` and `?10`, without reading `call`.
const WIDEN_SPAN_SQL: &str = "UPDATE rollup SET \
    first_ts = CASE WHEN first_ts IS NULL OR first_ts > ?9 THEN ?9 ELSE first_ts END, \
    last_ts = CASE WHEN last_ts IS NULL OR last_ts < ?10 THEN ?10 ELSE last_ts END \
    WHERE structure_revision = ?1 AND bucket_ms = ?2 AND provider = ?3 AND model_served = ?4 \
    AND account = ?5 AND lane = ?6 AND outcome = ?7 AND cost_source = ?8";

fn write_group(
    conn: &Connection,
    sql: &str,
    revision: i64,
    key: &Key,
    counters: &Counters,
    span: Option<(i64, i64)>,
) -> anyhow::Result<()> {
    let mut values = vec![
        Value::Integer(revision),
        Value::Integer(key.bucket_ms),
        Value::Text(key.provider.clone()),
        Value::Text(key.model_served.clone()),
        Value::Text(key.account.clone()),
        Value::Text(key.lane.clone()),
        Value::Text(key.outcome.clone()),
        Value::Text(key.cost_source.clone()),
    ];
    values.extend(counters.iter().map(|value| Value::Integer(*value)));
    match span {
        Some((first, last)) => {
            values.push(Value::Integer(first));
            values.push(Value::Integer(last));
        }
        None => {
            values.push(Value::Null);
            values.push(Value::Null);
        }
    }
    conn.prepare_cached(sql)?
        .execute(params_from_iter(values))?;
    Ok(())
}
