//! The newest calls, all of them or only those that did not succeed, read straight from the `call` rows.

use rusqlite::{Connection, Row, params};

use super::tokens::SEAT_KEY;

/// One call whose outcome is not `ok`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentFailure {
    pub at_ms: i64,
    /// `COALESCE(model_served, model_requested)`.
    pub model: String,
    pub account: Option<String>,
    /// Journal outcome wire name: `error` or `aborted`.
    pub outcome: String,
    pub error_class: Option<String>,
    pub http_status: Option<i64>,
}

/// At most `limit` failed calls with `ts_ms >= since_ms`, newest first.
pub fn recent_failures(
    conn: &Connection,
    since_ms: i64,
    limit: usize,
) -> anyhow::Result<Vec<RecentFailure>> {
    let mut statement = conn.prepare(
        "SELECT ts_ms, COALESCE(model_served, model_requested), account, outcome, error_class, \
         http_status FROM call WHERE ts_ms >= ?1 AND outcome <> 'ok' AND copied = 0 ORDER BY ts_ms DESC LIMIT ?2",
    )?;
    let rows = statement.query_map(params![since_ms, i64::try_from(limit)?], |row| {
        Ok(RecentFailure {
            at_ms: row.get(0)?,
            model: row.get(1)?,
            account: row.get(2)?,
            outcome: row.get(3)?,
            error_class: row.get(4)?,
            http_status: row.get(5)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// One call of any outcome. A count or duration that is NULL or negative is `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct RecentCall {
    pub at_ms: i64,
    /// `COALESCE(model_served, model_requested)`.
    pub model: String,
    pub account: Option<String>,
    pub seat: String,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub ttft_ms: Option<u64>,
    /// Request start to done.
    pub latency_ms: Option<u64>,
    /// Output tokens per second of decoding.
    pub tok_per_sec: Option<f64>,
    pub cost_nano: Option<i64>,
    /// Journal outcome wire name: `ok`, `error` or `aborted`.
    pub outcome: String,
    pub error_class: Option<String>,
    pub http_status: Option<i64>,
}

/// At most `limit` calls, newest first.
pub fn recent_calls(conn: &Connection, limit: usize) -> anyhow::Result<Vec<RecentCall>> {
    let mut statement = conn.prepare(&format!(
        "SELECT ts_ms, COALESCE(model_served, model_requested), account, {SEAT_KEY}, \
         input_tokens, output_tokens, cache_read_tokens, ttft_ms, done_ms - request_start_ms, \
         decode_tps, cost_nano, outcome, error_class, http_status \
         FROM call WHERE copied = 0 ORDER BY ts_ms DESC LIMIT ?1"
    ))?;
    let rows = statement.query_map(params![i64::try_from(limit)?], |row| {
        Ok(RecentCall {
            at_ms: row.get(0)?,
            model: row.get(1)?,
            account: row.get(2)?,
            seat: row.get(3)?,
            input: non_negative(row, 4)?,
            output: non_negative(row, 5)?,
            cache_read: non_negative(row, 6)?,
            ttft_ms: non_negative(row, 7)?,
            latency_ms: non_negative(row, 8)?,
            // A REAL column; rusqlite reads an integer value as f64 too.
            tok_per_sec: row.get(9)?,
            cost_nano: row.get(10)?,
            outcome: row.get(11)?,
            error_class: row.get(12)?,
            http_status: row.get(13)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// One call a peer machine made through this machine's relay. A count or duration that is NULL or
/// negative is `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct RelayedCall {
    pub at_ms: i64,
    pub provider: String,
    /// `COALESCE(model_served, model_requested)`.
    pub model: String,
    /// The peer machine that made the call.
    pub machine: String,
    /// The peer's lane id; `None` when the call ran outside a lane.
    pub lane: Option<String>,
    pub http_status: Option<i64>,
    /// Request start to done.
    pub latency_ms: Option<u64>,
    /// Total tokens the call reported.
    pub tokens: Option<u64>,
    pub error_class: Option<String>,
}

/// At most `limit` calls with a `machine`, newest first.
pub fn recent_relayed_calls(conn: &Connection, limit: usize) -> anyhow::Result<Vec<RelayedCall>> {
    let mut statement = conn.prepare(
        "SELECT ts_ms, provider, COALESCE(model_served, model_requested), machine, lane, http_status, \
         done_ms - request_start_ms, total_tokens, error_class \
         FROM call WHERE machine IS NOT NULL AND copied = 0 ORDER BY ts_ms DESC LIMIT ?1",
    )?;
    let rows = statement.query_map(params![i64::try_from(limit)?], |row| {
        Ok(RelayedCall {
            at_ms: row.get(0)?,
            provider: row.get(1)?,
            model: row.get(2)?,
            machine: row.get(3)?,
            lane: row.get(4)?,
            http_status: row.get(5)?,
            latency_ms: non_negative(row, 6)?,
            tokens: non_negative(row, 7)?,
            error_class: row.get(8)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn non_negative(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    Ok(row
        .get::<_, Option<i64>>(index)?
        .and_then(|value| u64::try_from(value).ok()))
}
