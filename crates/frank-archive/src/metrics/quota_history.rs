//! The account quota snapshots and balance readings, kept in compressed files beside the index. They come from
//! live polls and no session file holds them, so the daemon copies the new ones here once a day (`copy_daily`),
//! and the prune copies each snapshot before it deletes it (`copy_rows`).
//!
//! One file holds one UTC month of `observed_at_ms`, as zstd-compressed JSON lines: one object per row, keyed
//! by column name. A snapshot has the key `used_percent` and a balance reading the key `remaining`.

use std::collections::{BTreeMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use frank_fs::durable_write::{durable_write_private, read_private_regular};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, Params, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

pub(super) const TABLE: &str = "account_quota_snapshots";

/// The tables the daily copy covers.
const DAILY_TABLES: [&str; 2] = [TABLE, "account_balance_readings"];

const DAY_MS: i64 = 86_400_000;

const ZSTD_LEVEL: i32 = 3;

/// The file that holds `month` (`YYYY-MM`) for the index at `db`: `metrics-quota-history-2026-11.jsonl.zst`
/// beside `metrics.sqlite`.
fn month_file(db: &Path, month: &str) -> PathBuf {
    let stem = db.file_stem().unwrap_or_default().to_string_lossy();
    db.with_file_name(format!("{stem}-quota-history-{month}.jsonl.zst"))
}

/// What the last daily copy saw, in `metrics-quota-history.json` beside the month files. It only saves work:
/// when it is missing or does not parse, the next copy compares every row with the files.
#[derive(Default, Serialize, Deserialize)]
struct Copied {
    /// When the last copy that ended without a failure started.
    at_ms: i64,
    months: BTreeMap<String, Seen>,
}

/// The rows of one month, of all `DAILY_TABLES`, at the time its file held them all.
#[derive(Serialize, Deserialize)]
struct Seen {
    rows: usize,
    newest_ms: i64,
}

impl Copied {
    fn path(db: &Path) -> PathBuf {
        let stem = db.file_stem().unwrap_or_default().to_string_lossy();
        db.with_file_name(format!("{stem}-quota-history.json"))
    }

    fn load(db: &Path) -> Self {
        read_private_regular(&Self::path(db))
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }
}

/// Whether a day has passed since the last daily copy for the index at `db`. A last copy in the future comes from
/// a clock that was since set back, so it does not delay the next one.
pub fn daily_copy_due(db: &Path, now_ms: i64) -> bool {
    let at_ms = Copied::load(db).at_ms;
    at_ms > now_ms || now_ms.saturating_sub(at_ms) >= DAY_MS
}

/// Adds the `DAILY_TABLES` rows the month files do not hold yet, deletes none, and returns how many it added. A
/// month that gained no row since the last copy is not opened while its file exists. A month that fails does not
/// stop the others: the first failure is returned at the end, and the copy stays due. Call it outside a
/// transaction, because it takes the write lock only to replace a file.
pub fn copy_daily(conn: &Connection, db: &Path, now_ms: i64) -> anyhow::Result<u64> {
    let mut months = BTreeMap::new();
    for table in DAILY_TABLES {
        read_rows(conn, table, "1", [], &mut months)?;
    }
    let before = Copied::load(db);
    let mut after = Copied::default();
    let mut added = 0;
    let mut failure = None;
    for (month, rows) in months {
        let path = month_file(db, &month);
        let now = Seen {
            rows: rows.lines.len(),
            newest_ms: rows.newest_ms,
        };
        // The count finds a row that was written late, with a time before the newest one copied.
        let unchanged = before
            .months
            .get(&month)
            .is_some_and(|seen| now.rows <= seen.rows && now.newest_ms <= seen.newest_ms);
        if !unchanged || !path.exists() {
            match append_unlocked(conn, &path, &rows.lines) {
                Ok(count) => added += count,
                Err(error) => {
                    failure.get_or_insert(error);
                    continue;
                }
            }
        }
        after.months.insert(month, now);
    }
    if failure.is_none() {
        after.at_ms = now_ms;
    }
    durable_write_private(&Copied::path(db), &serde_json::to_vec(&after)?)?;
    failure.map_or(Ok(added), Err)
}

/// Copies the `TABLE` rows that match `condition` to their month files, and returns once the files and their
/// directory are flushed. A row a file already holds is not written again, so an interrupted prune can repeat its
/// copy. Call it inside the write transaction that then deletes the same rows: the lock keeps another prune from
/// replacing a file between this one's read and write of it.
pub(super) fn copy_rows(
    conn: &Connection,
    db: &Path,
    condition: &str,
    params: impl Params,
) -> anyhow::Result<()> {
    let mut months = BTreeMap::new();
    read_rows(conn, TABLE, condition, params, &mut months)?;
    for (month, rows) in months {
        append(&month_file(db, &month), &rows.lines)?;
    }
    Ok(())
}

/// The rows of one month, each as its JSON line.
#[derive(Default)]
struct MonthRows {
    lines: Vec<String>,
    newest_ms: i64,
}

/// Adds the rows of `table` that match `condition` to `months`, by UTC month.
fn read_rows(
    conn: &Connection,
    table: &str,
    condition: &str,
    params: impl Params,
    months: &mut BTreeMap<String, MonthRows>,
) -> anyhow::Result<()> {
    let mut statement = conn.prepare(&format!("SELECT * FROM {table} WHERE {condition}"))?;
    let columns: Vec<String> = statement
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut rows = statement.query(params)?;
    while let Some(row) = rows.next()? {
        let observed_at_ms: i64 = row.get("observed_at_ms")?;
        let month = DateTime::<Utc>::from_timestamp_millis(observed_at_ms)
            .with_context(|| format!("observed_at_ms {observed_at_ms} is out of range"))?
            .format("%Y-%m")
            .to_string();
        let mut object = Map::new();
        for (index, column) in columns.iter().enumerate() {
            let value = json_value(row.get(index)?).with_context(|| format!("column {column}"))?;
            object.insert(column.clone(), value);
        }
        let month = months.entry(month).or_default();
        month.lines.push(Value::Object(object).to_string());
        month.newest_ms = month.newest_ms.max(observed_at_ms);
    }
    Ok(())
}

/// A column value as JSON. A value JSON cannot hold exactly is an error, so its row is kept.
fn json_value(value: SqlValue) -> anyhow::Result<Value> {
    Ok(match value {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(number) => Value::from(number),
        SqlValue::Real(number) => {
            Value::Number(Number::from_f64(number).context("the number is not finite")?)
        }
        SqlValue::Text(text) => Value::String(text),
        SqlValue::Blob(_) => anyhow::bail!("a blob has no JSON form"),
    })
}

/// Adds the lines `path` does not hold yet, for a caller that holds the index's write lock. The whole file is
/// replaced through a flushed temporary file, so a crash leaves the old file or the new one and never a torn
/// frame. A file that does not decode is an error and stays as it is.
fn append(path: &Path, lines: &[String]) -> anyhow::Result<()> {
    match with_new_lines(path, read_month(path)?, lines)? {
        Some((bytes, _)) => durable_write_private(path, &bytes),
        None => Ok(()),
    }
}

/// Does what `append` does for a caller without the write lock, and returns how many lines it added. It
/// compresses first and holds the lock only to replace the file. A prune replaces a file under the same lock and
/// then deletes the rows it wrote, so a file that changed since it was read is read and compressed again.
fn append_unlocked(conn: &Connection, path: &Path, lines: &[String]) -> anyhow::Result<u64> {
    loop {
        let old = read_month(path)?;
        let old_len = old.as_ref().map(Vec::len);
        let Some((bytes, added)) = with_new_lines(path, old, lines)? else {
            return Ok(0);
        };
        let lock = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        if read_month(path)?.as_deref() == old_len.map(|len| &bytes[..len]) {
            durable_write_private(path, &bytes)?;
            lock.commit()?;
            return Ok(added);
        }
    }
}

fn read_month(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    read_private_regular(path).with_context(|| format!("reading {}", path.display()))
}

/// `old`, the bytes of the month file at `path`, followed by one more zstd frame with the lines it does not hold
/// yet, and how many those are. `None` when it holds them all.
fn with_new_lines(
    path: &Path,
    old: Option<Vec<u8>>,
    lines: &[String],
) -> anyhow::Result<Option<(Vec<u8>, u64)>> {
    let held = match &old {
        Some(bytes) => zstd::stream::decode_all(bytes.as_slice())
            .with_context(|| format!("decompressing {}", path.display()))?,
        None => Vec::new(),
    };
    let held: HashSet<&[u8]> = held.split(|byte| *byte == b'\n').collect();
    let mut added = String::new();
    let mut count = 0;
    for line in lines {
        if !held.contains(line.as_bytes()) {
            added.push_str(line);
            added.push('\n');
            count += 1;
        }
    }
    if added.is_empty() {
        return Ok(None);
    }
    // The new frame goes after the old bytes.
    let mut encoder = zstd::stream::write::Encoder::new(old.unwrap_or_default(), ZSTD_LEVEL)?;
    encoder.include_checksum(true)?;
    encoder.write_all(added.as_bytes())?;
    Ok(Some((encoder.finish()?, count)))
}
