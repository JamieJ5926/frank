//! Price missing calls once, then rescan while unpriced calls remain or catalog prices change.
//! Store the result on writable opens so report reads do no catalog work.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use frank_ai::catalog;
use frank_types::{ModelCost, Usage};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};

/// How a cache write with no one-hour split is priced. A change to this rule rescans the unpriced
/// calls once, so the rows it now prices get their cost.
const UNSPLIT_CACHE_WRITE_RULE: &str = "unsplit-cache-write-5m-v1";

fn file_stamp(agent_dir: &Path) -> String {
    static SHIPPED: LazyLock<String> =
        LazyLock::new(|| format!("{:x}", Sha256::digest(catalog::MODELS_TOML)));
    let path = agent_dir.join(catalog::USER_MODELS_FILE);
    let ns = |time: std::io::Result<SystemTime>| {
        time.ok()?
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_nanos())
    };
    let stamp = match fs::metadata(&path) {
        Ok(meta) => format!(
            "{}:{:?}:{:?}",
            meta.len(),
            ns(meta.modified()),
            ns(meta.created())
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "absent".to_owned(),
        Err(_) => {
            return format!(
                "{}:{UNSPLIT_CACHE_WRITE_RULE}:{path:?}:unstatted:{:?}",
                *SHIPPED,
                SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos())
            );
        }
    };
    format!("{}:{UNSPLIT_CACHE_WRITE_RULE}:{path:?}:{stamp}", *SHIPPED)
}

type Prices<'a> = BTreeMap<(&'a str, &'a str), &'a ModelCost>;

struct PriceState {
    file_stamp: String,
    pricing_stamp: String,
    dirty: bool,
    watermark: i64,
    unpriced: i64,
}

fn has_column(conn: &Connection, column: &str) -> rusqlite::Result<bool> {
    let mut columns = conn.prepare("PRAGMA table_info(model_price_state)")?;
    let mut rows = columns.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

const CANDIDATE: &str = "cost_nano IS NULL AND copied = 0
    AND (COALESCE(input_tokens,0) + COALESCE(output_tokens,0)
       + COALESCE(cache_read_tokens,0) + COALESCE(cache_write_tokens,0)
       + COALESCE(cache_write_1h_tokens,0) + COALESCE(reasoning_tokens,0)
       + COALESCE(total_tokens,0)) > 0";

fn ensure_state(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS model_price_state (
           id INTEGER PRIMARY KEY CHECK (id = 1), file_stamp TEXT NOT NULL,
           pricing_stamp TEXT NOT NULL, dirty INTEGER NOT NULL,
           watermark INTEGER NOT NULL DEFAULT 0, unpriced INTEGER NOT NULL DEFAULT 0
         )",
    )?;
    if !has_column(conn, "watermark")? || !has_column(conn, "unpriced")? {
        // Another opener may have migrated while we waited for the lock.
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        if !has_column(&tx, "watermark")? {
            tx.execute_batch(
                "ALTER TABLE model_price_state ADD COLUMN watermark INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        if !has_column(&tx, "unpriced")? {
            tx.execute_batch(
                "ALTER TABLE model_price_state ADD COLUMN unpriced INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        tx.commit()?;
    }
    conn.execute(
        &format!("CREATE INDEX IF NOT EXISTS call_unpriced ON call(ts_ms) WHERE {CANDIDATE}"),
        [],
    )?;
    // SQLite gives the rowid of a deleted newest row to the next row, so the watermark steps back
    // below it. Created here, after the table it names: without the table every `call` delete fails.
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS call_tail_delete AFTER DELETE ON call
         WHEN OLD.rowid > (SELECT COALESCE(MAX(rowid), 0) FROM call)
         BEGIN
           UPDATE model_price_state SET
             watermark = MIN(watermark, (SELECT COALESCE(MAX(rowid), 0) FROM call));
         END;",
    )?;
    Ok(())
}

fn read_state(conn: &Connection) -> rusqlite::Result<Option<PriceState>> {
    conn.query_row(
        "SELECT file_stamp, pricing_stamp, dirty, watermark, unpriced FROM model_price_state WHERE id = 1",
        [],
        |row| {
            Ok(PriceState {
                file_stamp: row.get(0)?,
                pricing_stamp: row.get(1)?,
                dirty: row.get(2)?,
                watermark: row.get(3)?,
                unpriced: row.get(4)?,
            })
        },
    )
    .optional()
}

/// The newest rowid of `call` and its number of unpriced candidates, read in one snapshot.
fn call_totals(conn: &Connection) -> rusqlite::Result<(i64, i64)> {
    conn.query_row(
        &format!(
            "SELECT (SELECT COALESCE(MAX(rowid), 0) FROM call),
                    (SELECT COUNT(*) FROM call WHERE {CANDIDATE})"
        ),
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

/// Called only on a writable index. Keep the price stamp independent of schema revisions:
/// a price change needs neither a journal replay nor a rewrite of already priced calls.
pub fn price_stored_calls(conn: &Connection, agent_dir: &Path) -> anyhow::Result<()> {
    ensure_state(conn)?;
    let state = read_state(conn)?;
    let file = file_stamp(agent_dir);
    let (max_rowid, unpriced) = call_totals(conn)?;
    if let Some(old) = state.as_ref().filter(|s| !s.dirty && s.file_stamp == file) {
        if old.unpriced == unpriced && old.watermark <= max_rowid {
            if old.watermark == max_rowid {
                return Ok(());
            }
            // An equal count can hide new rows: old candidates may have left as these arrived.
            // One statement checks for them and moves the watermark, so no row lands in between.
            let updated = conn.execute(
                &format!(
                    "UPDATE model_price_state
                     SET watermark = (SELECT COALESCE(MAX(rowid), 0) FROM call)
                     WHERE id = 1 AND file_stamp = ?1 AND pricing_stamp = ?2 AND watermark = ?3
                       AND unpriced = ?4 AND dirty = 0
                       AND NOT EXISTS(SELECT 1 FROM call WHERE rowid > ?3 AND {CANDIDATE})"
                ),
                params![file, old.pricing_stamp, old.watermark, old.unpriced],
            )?;
            if updated == 1 {
                return Ok(());
            }
        }
    }

    // A catalog that cannot be read must not fail the metrics open: leave the stored rows and
    // state as they are, so the next writable open tries again once models.toml loads.
    let rows = match catalog::load_lenient(agent_dir) {
        Ok(loaded) => loaded.rows,
        Err(_) => return Ok(()),
    };
    let mut prices = Prices::new();
    for row in &rows {
        let model = &row.model;
        prices.insert((model.provider.as_str(), model.id.as_str()), &model.cost);
    }
    // Serialize in key order so a rearrangement of the file is not a price change.
    let bytes = serde_json::to_vec(&prices.iter().collect::<Vec<_>>())?;
    let pricing = format!("{:x}", Sha256::digest(bytes));

    // One write transaction covers the scan and the watermark and count stored from it. A tail
    // delete then commits before the scan or lowers the watermark this pass stored.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let current = read_state(&tx)?;
    if let Some(now) = &current
        && now.pricing_stamp != pricing
        && state
            .as_ref()
            .is_none_or(|s| s.pricing_stamp != now.pricing_stamp)
    {
        // A different catalog won the race. Don't persist stale prices or state.
        tx.commit()?;
        return Ok(());
    }
    let (max_rowid, unpriced) = call_totals(&tx)?;
    let costs = pending_costs(&tx, &prices)?;
    let mut changed: i64 = 0;
    {
        let mut update = tx.prepare(
            "UPDATE call SET cost_nano = ?1, cost_source = 'catalog'
             WHERE session_id = ?2 AND entry_id = ?3 AND cost_nano IS NULL",
        )?;
        for (session_id, entry_id, cost_nano) in costs {
            changed += i64::try_from(update.execute(params![cost_nano, session_id, entry_id])?)?;
        }
    }
    let dirty = current.is_some_and(|s| s.dirty) || changed > 0;
    tx.execute(
        "INSERT OR REPLACE INTO model_price_state
         (id, file_stamp, pricing_stamp, dirty, watermark, unpriced)
         VALUES (1, ?1, ?2, ?3, ?4, ?5)",
        params![
            file,
            pricing,
            dirty,
            max_rowid,
            unpriced.saturating_sub(changed)
        ],
    )?;
    tx.commit()?;

    // The rebuild owns its transaction. A crash leaves dirty set even if the next open
    // has no new prices to fill. Never clear a newer catalog's pending rebuild.
    if dirty {
        super::rollup::rebuild_from_calls(conn)?;
        conn.execute(
            "UPDATE model_price_state SET dirty = 0
             WHERE file_stamp = ?1 AND pricing_stamp = ?2 AND dirty = 1",
            params![file, pricing],
        )?;
    }
    Ok(())
}

fn tokens(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Option<u64>> {
    Ok(row
        .get::<_, Option<i64>>(column)?
        .and_then(|n| u64::try_from(n).ok()))
}

fn pending_costs(
    conn: &Connection,
    prices: &Prices<'_>,
) -> anyhow::Result<Vec<(String, String, i64)>> {
    let mut candidates = conn.prepare(&format!(
        "SELECT session_id, entry_id, provider, COALESCE(NULLIF(model_served,''), model_requested),
                input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                cache_write_1h_tokens, reasoning_tokens, total_tokens, api
         FROM call WHERE {CANDIDATE}"
    ))?;
    let mut rows = candidates.query([])?;
    let mut costs = Vec::new();
    while let Some(row) = rows.next()? {
        let key = (row.get_ref(2)?.as_str()?, row.get_ref(3)?.as_str()?);
        let Some(cost) = prices.get(&key) else {
            continue;
        };
        let asked_1h = row.get_ref(11)?.as_str()? == "anthropic-messages";
        let usage = Usage {
            input: tokens(row, 4)?,
            output: tokens(row, 5)?,
            cache_read: tokens(row, 6)?,
            cache_write: tokens(row, 7)?,
            cache_write_1h: tokens(row, 8)?,
            reasoning: tokens(row, 9)?,
            total_tokens: tokens(row, 10)?,
            cost: Default::default(),
        };
        if let Some(total) = cost.cost_of_request(&usage, asked_1h).total() {
            costs.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?, total.0));
        }
    }
    Ok(costs)
}
