//! The decision-call record: one `decision_calls` row for each call a decision model answers
//! (`decision.backend` `model` or `decisions`). `frank-runtime`'s `DecisionBackend` writes it through `record`, on
//! the archive `session_archive::open` opens, so every caller of the backend leaves a row.
//! `frank decide list` reads the newest rows back through `last`, and `frank decide`'s own call
//! reads the row its call wrote through `since`.
//!
//! A row says what was decided, not only that something was: `question` names the question the
//! model was asked, `excerpt` holds the first 200 characters of the input it read, `label` is the
//! answer, `probability` how sure it was, `model` who answered, `latency_ms` how long it took,
//! `cost_nano` what it cost and `effect` what the caller did with the answer.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, params};

/// How long a decision call's write waits for another process's lock. The value is the default of
/// `sessionSearch.archiveBusyTimeoutMs` (`frank-settings`, `session_search.rs`); the backend is opened
/// without the settings layers, so it cannot read the configured value.
pub const WRITE_BUSY_TIMEOUT_MS: u64 = 5_000;

/// How long a decision call's row keeps retrying a write that finds the database busy, after the
/// first `WRITE_BUSY_TIMEOUT_MS` wait has run out. The archive's longest writers hold the lock for a
/// whole pass (`archive_lanes` writes every lane in one transaction), which outlasts one busy wait.
pub const WRITE_RETRY_MS: u64 = 30_000;

/// The pause between two busy retries.
const RETRY_PAUSE_MS: u64 = 50;

/// How much of the input a row quotes.
pub const EXCERPT_CHARS: usize = 200;

/// The table. `label` is NULL when the call failed; `error_class` is NULL when it succeeded.
pub(super) const DECISION_CALLS_DDL: &str = "CREATE TABLE IF NOT EXISTS decision_calls (
  id INTEGER PRIMARY KEY, timestamp_ms INTEGER NOT NULL, label TEXT, latency_ms INTEGER NOT NULL,
  ok INTEGER NOT NULL, error_class TEXT, model TEXT NOT NULL,
  question TEXT, excerpt TEXT, probability REAL, cost_nano INTEGER, effect TEXT);";

/// One decision-model call, as it is written.
pub struct DecisionCallRecord<'a> {
    pub timestamp_ms: i64,
    /// The question the model was asked, or the caller's own name for the decision; `None` when the
    /// call never reached a question.
    pub question: Option<&'a str>,
    /// The first `EXCERPT_CHARS` characters of the input the model read, on one line.
    pub excerpt: Option<&'a str>,
    /// The answers as text: a choice's option, or a probability or score per question, joined by `, `.
    pub label: Option<&'a str>,
    /// How sure the answer was: a choice's confidence, a noul's `p_yes` or a score's value.
    pub probability: Option<f64>,
    pub latency_ms: i64,
    /// The charge for the call in nano-USD; `None` when the provider reported none.
    pub cost_nano: Option<i64>,
    pub ok: bool,
    /// `timeout`, `stream`, `stop`, `reply` or `request`, the stage that failed.
    pub error_class: Option<&'a str>,
    pub model: &'a str,
    /// What the caller did with the answer, written by `set_effect` once it knows; NULL while the
    /// call is in flight, and on a call whose caller names no effect.
    pub effect: Option<&'a str>,
}

/// A row `since` and `last` read back.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionCallRow {
    pub id: i64,
    pub timestamp_ms: i64,
    pub question: Option<String>,
    pub excerpt: Option<String>,
    pub label: Option<String>,
    pub probability: Option<f64>,
    pub latency_ms: i64,
    pub cost_nano: Option<i64>,
    pub ok: bool,
    pub error_class: Option<String>,
    pub model: String,
    pub effect: Option<String>,
}

/// The columns `ROW_COLUMNS` selects, in the order `row_of` reads them.
const ROW_COLUMNS: &str =
    "id, timestamp_ms, question, excerpt, label, probability, latency_ms, cost_nano, ok, error_class, model, effect";

fn row_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<DecisionCallRow> {
    Ok(DecisionCallRow {
        id: row.get(0)?,
        timestamp_ms: row.get(1)?,
        question: row.get(2)?,
        excerpt: row.get(3)?,
        label: row.get(4)?,
        probability: row.get(5)?,
        latency_ms: row.get(6)?,
        cost_nano: row.get(7)?,
        ok: row.get(8)?,
        error_class: row.get(9)?,
        model: row.get(10)?,
        effect: row.get(11)?,
    })
}

/// Writes one call's row.
pub fn record(conn: &Connection, call: &DecisionCallRecord) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO decision_calls (timestamp_ms, question, excerpt, label, probability, latency_ms, cost_nano, ok, error_class, model, effect)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            call.timestamp_ms,
            call.question,
            call.excerpt,
            call.label,
            call.probability,
            call.latency_ms,
            call.cost_nano,
            call.ok,
            call.error_class,
            call.model,
            call.effect
        ],
    )?;
    Ok(())
}

/// Writes what the caller did with the answer of row `id`, once it knows.
pub fn set_effect(conn: &Connection, id: i64, effect: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE decision_calls SET effect = ?1 WHERE id = ?2",
        params![effect, id],
    )?;
    Ok(())
}

/// The decision-call writer of one backend: one archive connection kept for the backend's life, so
/// a call does not re-run the archive's schema check, and a write that finds the database busy is
/// retried until `WRITE_RETRY_MS` has passed rather than dropped.
pub struct DecisionWriter {
    path: PathBuf,
    conn: Mutex<Option<Connection>>,
}

impl DecisionWriter {
    /// A writer for the archive at `path`; nothing is opened until the first write.
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            conn: Mutex::new(None),
        }
    }

    /// Writes one call's row and returns its id.
    pub fn write_call(&self, call: &DecisionCallRecord) -> anyhow::Result<i64> {
        self.with_conn(|conn| {
            record(conn, call)?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// Writes what the caller did with the answer of row `id`.
    pub fn write_effect(&self, id: i64, effect: &str) -> anyhow::Result<()> {
        self.with_conn(|conn| set_effect(conn, id, effect))
    }

    /// Runs `write` on the held connection, opening it on first use. A busy open and a busy write are
    /// retried until `WRITE_RETRY_MS` has passed; any other write failure drops the connection so the
    /// next write opens a fresh one. The error names the phase that failed and the time spent.
    fn with_conn<T>(
        &self,
        write: impl Fn(&Connection) -> rusqlite::Result<T>,
    ) -> anyhow::Result<T> {
        let started = Instant::now();
        let deadline = started + Duration::from_millis(WRITE_RETRY_MS);
        let mut slot = self.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            let conn = match slot.take() {
                Some(conn) => conn,
                None => match super::open(&self.path, WRITE_BUSY_TIMEOUT_MS) {
                    Ok(conn) => conn,
                    Err(error)
                        if error.downcast_ref::<rusqlite::Error>().is_some_and(is_busy)
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(RETRY_PAUSE_MS));
                        continue;
                    }
                    Err(error) => {
                        let elapsed = started.elapsed().as_millis();
                        return Err(
                            error.context(format!("decision call open failed after {elapsed} ms"))
                        );
                    }
                },
            };
            match write(&conn) {
                Ok(value) => {
                    *slot = Some(conn);
                    return Ok(value);
                }
                Err(error) if is_busy(&error) && Instant::now() < deadline => {
                    *slot = Some(conn);
                    thread::sleep(Duration::from_millis(RETRY_PAUSE_MS));
                }
                Err(error) => {
                    let elapsed = started.elapsed().as_millis();
                    return Err(anyhow::Error::new(error)
                        .context(format!("decision call write failed after {elapsed} ms")));
                }
            }
        }
    }
}

/// Whether an open or a write failed because another connection holds the database.
fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(code.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// The newest row's id, or 0 when no call has been recorded.
pub fn last_id(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT COALESCE(MAX(id), 0) FROM decision_calls", [], |row| row.get(0))
}

/// The rows written after `id`, oldest first.
pub fn since(conn: &Connection, id: i64) -> rusqlite::Result<Vec<DecisionCallRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {ROW_COLUMNS} FROM decision_calls WHERE id > ?1 ORDER BY id"
    ))?;
    let rows = statement.query_map(params![id], row_of)?;
    rows.collect()
}

/// The newest `count` rows, newest first.
pub fn last(conn: &Connection, count: u32) -> rusqlite::Result<Vec<DecisionCallRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {ROW_COLUMNS} FROM decision_calls ORDER BY id DESC LIMIT ?1"
    ))?;
    let rows = statement.query_map(params![count], row_of)?;
    rows.collect()
}

/// The rows whose timestamp falls in `from_ms..=to_ms`, oldest first: the decisions a chat session
/// drew, for the Rules card.
pub fn in_window(
    conn: &Connection,
    from_ms: i64,
    to_ms: i64,
) -> rusqlite::Result<Vec<DecisionCallRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {ROW_COLUMNS} FROM decision_calls WHERE timestamp_ms >= ?1 AND timestamp_ms <= ?2 ORDER BY id"
    ))?;
    let rows = statement.query_map(params![from_ms, to_ms], row_of)?;
    rows.collect()
}

/// `text` cut to `EXCERPT_CHARS` characters, on one line, with `…` where it was cut.
pub fn excerpt(text: &str) -> String {
    // Stops at the first character past the limit, so the work and the memory follow the excerpt,
    // not the input.
    let mut out = String::with_capacity(EXCERPT_CHARS * 4 + 4);
    let mut chars = 0usize;
    let mut truncated = false;
    'words: for word in text.split_whitespace() {
        if chars > 0 {
            if chars == EXCERPT_CHARS {
                truncated = true;
                break;
            }
            out.push(' ');
            chars += 1;
        }
        for c in word.chars() {
            if chars == EXCERPT_CHARS {
                truncated = true;
                break 'words;
            }
            out.push(c);
            chars += 1;
        }
    }
    if truncated {
        out.push('…');
    }
    out
}

/// One row as the line `frank decide list` prints and the chat's Rules card draws:
/// `decision <question>: <answer> p=<probability> <model> <latency>ms $<cost> -> <effect>`.
/// A failed call says the stage that failed where the answer and probability would be; a field the
/// row does not hold is left out rather than filled with a guess.
pub fn line(row: &DecisionCallRow) -> String {
    let question = row.question.as_deref().unwrap_or("?");
    let mut line = format!("decision {question}: ");
    match (&row.label, &row.error_class) {
        (Some(label), _) => {
            line.push_str(label);
            if let Some(probability) = row.probability {
                line.push_str(&format!(" p={probability:.2}"));
            }
        }
        (None, Some(class)) => line.push_str(&format!("failed ({class})")),
        (None, None) => line.push_str("no answer"),
    }
    line.push_str(&format!(" {}", row.model));
    line.push_str(&format!(" {}ms", row.latency_ms));
    line.push_str(&match row.cost_nano {
        Some(nano) => format!(" ${:.6}", nano as f64 / 1e9),
        None => " $?".to_owned(),
    });
    if let Some(effect) = row.effect.as_deref().filter(|effect| !effect.is_empty()) {
        line.push_str(" -> ");
        line.push_str(effect);
    }
    line
}
