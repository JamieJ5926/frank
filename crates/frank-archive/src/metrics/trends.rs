//! Tokens and latency of the successful calls per fixed time bucket.

use rusqlite::{Connection, params};

/// The `ok` calls of one bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrendBucket {
    /// Input plus output tokens; a count a call did not report adds nothing.
    pub tokens: u64,
    /// Integer mean of request start to done, in milliseconds. `None` when no call has a
    /// non-negative duration.
    pub latency_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trends {
    /// Start of the first bucket, in Unix epoch milliseconds.
    pub start_ms: i64,
    /// Width of each bucket, in milliseconds.
    pub bucket_ms: i64,
    /// Oldest first.
    pub buckets: Vec<TrendBucket>,
}

/// The `count` buckets of `bucket_ms` before `end_ms`, exclusive: the newest covers
/// `[end_ms - bucket_ms, end_ms)`. A call at or after `end_ms` is left out. The caller picks the end: a
/// whole epoch boundary keeps the columns still between reads, and `now_ms + 1` covers a rolling range.
pub fn trends(
    conn: &Connection,
    end_ms: i64,
    bucket_ms: i64,
    count: usize,
) -> anyhow::Result<Trends> {
    let start_ms = end_ms - bucket_ms * i64::try_from(count)?;
    let mut buckets = vec![
        TrendBucket {
            tokens: 0,
            latency_ms: None,
        };
        count
    ];
    let mut statement = conn.prepare(
        "SELECT (ts_ms - ?1) / ?3, SUM(COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0)), \
         SUM(CASE WHEN done_ms - request_start_ms >= 0 THEN done_ms - request_start_ms END) \
         / COUNT(CASE WHEN done_ms - request_start_ms >= 0 THEN 1 END) \
         FROM call WHERE outcome = 'ok' AND ts_ms >= ?1 AND ts_ms < ?2 GROUP BY 1",
    )?;
    let mut rows = statement.query(params![start_ms, end_ms, bucket_ms])?;
    while let Some(row) = rows.next()? {
        let index = usize::try_from(row.get::<_, i64>(0)?)?;
        let tokens: i64 = row.get(1)?;
        let latency: Option<i64> = row.get(2)?;
        buckets[index] = TrendBucket {
            tokens: u64::try_from(tokens)?,
            latency_ms: latency.map(u64::try_from).transpose()?,
        };
    }
    Ok(Trends {
        start_ms,
        bucket_ms,
        buckets,
    })
}
