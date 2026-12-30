//! Copies the cli-proxy `usage_events` table into the metrics index as `cli_proxy_event`, one row per
//! proxy row keyed by its id, and prints those rows. The proxy's sqlite file is `metrics.cliProxyDb`.
//!
//! The newest-database lookup under `~/cpa-manager-plus` is lifted from old Frank's `default_db_path`
//! in `crates/sidebar/cpamp.rs`.

use std::fmt::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use frank_fs::path_utils::resolve_under;
use rusqlite::{Connection, Statement, types::ValueRef};

const COLUMNS: [&str; 18] = [
    "id",
    "timestamp_ms",
    "provider",
    "model",
    "account",
    "failed",
    "fail_status_code",
    "input_tokens",
    "output_tokens",
    "reasoning_tokens",
    "cached_tokens",
    "latency_ms",
    "ttft_ms",
    "reasoning_effort",
    "service_tier",
    "requested_model",
    "resolved_model",
    "total_tokens",
];

const CREATE_SQL: &str = "DROP TABLE IF EXISTS cli_proxy_event;
CREATE TABLE cli_proxy_event (
    source_row INTEGER PRIMARY KEY,
    id INTEGER,
    timestamp_ms INTEGER,
    provider TEXT,
    model TEXT,
    account TEXT,
    failed INTEGER,
    fail_status_code INTEGER,
    input_tokens INTEGER,
    output_tokens INTEGER,
    reasoning_tokens INTEGER,
    cached_tokens INTEGER,
    latency_ms INTEGER,
    ttft_ms INTEGER,
    reasoning_effort TEXT,
    service_tier TEXT,
    requested_model TEXT,
    resolved_model TEXT,
    total_tokens INTEGER
)";

const COPY_SQL: &str = "INSERT INTO cli_proxy_event SELECT
    rowid, id, timestamp_ms, provider, model, coalesce(nullif(auth_label_snapshot, ''), account_snapshot, ''),
    failed, fail_status_code, input_tokens, output_tokens, reasoning_tokens, cached_tokens,
    latency_ms, ttft_ms, reasoning_effort, service_tier, requested_model, resolved_model, total_tokens
    FROM cliproxy.usage_events";

/// The cli-proxy usage database `frank usage --source cli-proxy` reads. A configured path wins;
/// otherwise `FRANK_CPAMP_DB`, otherwise the newest `~/cpa-manager-plus/*/data/usage.sqlite`.
pub fn resolve_db(agent_dir: &Path, configured: Option<&str>) -> anyhow::Result<PathBuf> {
    if let Some(configured) = configured.filter(|text| !text.is_empty()) {
        return resolve_under(agent_dir, configured, "usage.sqlite", "metrics.cliProxyDb");
    }
    if let Some(path) = std::env::var_os("FRANK_CPAMP_DB") {
        return Ok(PathBuf::from(path));
    }
    newest_under_home().ok_or_else(|| {
        anyhow!(
            "no cli-proxy usage database: set metrics.cliProxyDb, or FRANK_CPAMP_DB, or create ~/cpa-manager-plus/*/data/usage.sqlite"
        )
    })
}

fn newest_under_home() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let root = home.join("cpa-manager-plus");
    let mut candidates = std::fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("data/usage.sqlite"))
        .filter(|path| path.is_file())
        .filter_map(|path| {
            let modified = path.metadata().ok()?.modified().ok()?;
            Some((path, modified))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(_, modified)| *modified);
    candidates.pop().map(|(path, _)| path)
}

/// Replaces `cli_proxy_event` with every `usage_events` row of `source`, one destination row per
/// source row (keyed by the source `rowid`, so a repeated or NULL proxy id is kept), and returns
/// the table's row count afterwards. The replace is one transaction, so a failed copy leaves the
/// previous rows in place.
pub fn ingest(conn: &Connection, source: &Path) -> anyhow::Result<i64> {
    if !source.is_file() {
        bail!(
            "cli-proxy usage database {} is not a file",
            source.display()
        );
    }
    let path = source
        .to_str()
        .with_context(|| format!("cli-proxy usage database {} is not UTF-8", source.display()))?;
    conn.execute("ATTACH DATABASE ?1 AS cliproxy", [path])
        .with_context(|| format!("attaching {}", source.display()))?;
    let copied: anyhow::Result<i64> = (|| {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(CREATE_SQL)?;
        tx.execute(COPY_SQL, [])?;
        let count = tx.query_row("SELECT count(*) FROM cli_proxy_event", [], |row| row.get(0))?;
        tx.commit()?;
        Ok(count)
    })();
    let detached = conn.execute_batch("DETACH DATABASE cliproxy");
    copied
        .with_context(|| format!("copying usage_events from {}", source.display()))
        .and_then(|count| detached.map(|()| count).context("detaching cliproxy"))
}

fn prepare_rows(conn: &Connection) -> rusqlite::Result<Statement<'_>> {
    conn.prepare(&format!(
        "SELECT {} FROM cli_proxy_event ORDER BY source_row",
        COLUMNS.join(", ")
    ))
}

/// One line per `cli_proxy_event` row, in `source_row` order, with no header. The columns are
/// tab-separated in the order of `COLUMNS`, and a NULL is an empty field.
pub fn text(conn: &Connection) -> anyhow::Result<String> {
    let mut out = String::new();
    let mut statement = prepare_rows(conn)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        for index in 0..COLUMNS.len() {
            if index > 0 {
                out.push('\t');
            }
            match row.get_ref(index)? {
                ValueRef::Null => {}
                ValueRef::Integer(number) => write!(out, "{number}")?,
                ValueRef::Real(number) => write!(out, "{number}")?,
                ValueRef::Text(bytes) => {
                    let text = std::str::from_utf8(bytes)
                        .map_err(|err| rusqlite::Error::Utf8Error(index, err))?;
                    out.push_str(text);
                }
                ValueRef::Blob(bytes) => out.push_str(&String::from_utf8_lossy(bytes)),
            }
        }
        out.push('\n');
    }
    Ok(out)
}

/// A JSON array with one object per `cli_proxy_event` row, in id order, keyed by the column names.
pub fn json_text(conn: &Connection) -> anyhow::Result<String> {
    let mut out = Vec::new();
    out.push(b'[');
    let mut statement = prepare_rows(conn)?;
    let mut rows = statement.query([])?;
    let mut first = true;
    while let Some(row) = rows.next()? {
        if !first {
            out.push(b',');
        }
        first = false;
        out.push(b'{');
        for (index, name) in COLUMNS.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            serde_json::to_writer(&mut out, name)?;
            out.push(b':');
            json_value(&mut out, index, row.get_ref(index)?)?;
        }
        out.push(b'}');
    }
    out.extend_from_slice(b"]\n");
    Ok(String::from_utf8(out)?)
}

fn json_value(out: &mut Vec<u8>, index: usize, value: ValueRef<'_>) -> anyhow::Result<()> {
    match value {
        ValueRef::Null => out.extend_from_slice(b"null"),
        ValueRef::Integer(number) => serde_json::to_writer(out, &number)?,
        ValueRef::Real(number) => serde_json::to_writer(out, &number)?,
        ValueRef::Text(bytes) => {
            let text = std::str::from_utf8(bytes)
                .map_err(|err| rusqlite::Error::Utf8Error(index, err))?;
            serde_json::to_writer(out, text)?;
        }
        ValueRef::Blob(bytes) => serde_json::to_writer(out, &*String::from_utf8_lossy(bytes))?,
    }
    Ok(())
}
