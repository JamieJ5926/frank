use super::*;
use frank_session::session::store_caps::resolve_transcript;

/// The day `sessionSearch.toolRowRetentionDays` counts in.
const DAY_MS: i64 = 86_400_000;

/// Tool rows selected at a time; the ones to delete go in one transaction.
const BATCH_ROWS: i64 = 2000;

/// Batches that delete rows one pass commits before it stops and leaves the mark unset, so the next pass walks on
/// from the start past the rows already deleted. Bounds one pass's deletes to `MAX_BATCHES_PER_PASS * BATCH_ROWS` rows.
const MAX_BATCHES_PER_PASS: usize = 25;

/// The prune rule's version: 1 skipped every NULL-tool row; 2 prunes it like a named row.
const PRUNE_RULE_VERSION: i64 = 2;

/// The cutoff of the retention window the last pass stored, or 0 when none ran or retention is off. A `tool`
/// row older than it is not written again, so a later read of its transcript cannot bring back a row pruned
/// from outside the window.
pub(super) fn stored_floor(conn: &Connection) -> rusqlite::Result<i64> {
    Ok(conn
        .query_row("SELECT cutoff_ms FROM tool_row_floor WHERE id = 1", [], |row| row.get(0))
        .optional()?
        .unwrap_or(0))
}

/// The cutoff a prune of `retention_days` deletes before: `now_ms` less the window. `retention_days` of 0
/// turns the prune off, so there is no cutoff and this returns 0.
pub(super) fn cutoff_ms(retention_days: u64, now_ms: i64) -> anyhow::Result<i64> {
    if retention_days == 0 {
        return Ok(0);
    }
    let window = i64::try_from(retention_days)?
        .checked_mul(DAY_MS)
        .context("the tool row retention window overflows")?;
    now_ms
        .checked_sub(window)
        .context("the tool row retention window reaches before the representable past")
}

/// Whether the transcript recorded at `session_file`, or else its compressed `.jsonl.zst` form, is a
/// regular file this process can open. Any error reads as absent.
fn readable(session_file: &str) -> bool {
    resolve_transcript(Path::new(session_file)).is_some_and(|found| {
        fs::metadata(&found).is_ok_and(|metadata| metadata.is_file()) && fs::File::open(&found).is_ok()
    })
}

/// Run before a pass writes any row, so its ingest is not held to the floor of an earlier, shorter window.
///
/// A raised retention lowers the stored floor and mark to `cutoff`: rows inside the longer window are written
/// again when their transcript is read, and the mark must come down with them or a later prune, which starts
/// at it, would never delete them. It never raises either one; `prune` does that after the ingest.
/// `retention_days` of 0 clears both.
pub(super) fn before_ingest(conn: &Connection, retention_days: u64, cutoff: i64) -> anyhow::Result<()> {
    if retention_days == 0 {
        return prune(conn, 0, 0);
    }
    create_mark_table(conn)?;
    for sql in [
        "UPDATE tool_row_floor SET cutoff_ms = ?1 WHERE cutoff_ms > ?1",
        "UPDATE tool_prune_mark SET cutoff_ms = ?1 WHERE cutoff_ms > ?1",
    ] {
        conn.execute(sql, params![cutoff])?;
    }
    Ok(())
}

fn create_mark_table(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS tool_prune_mark (id INTEGER PRIMARY KEY CHECK (id = 1), cutoff_ms INTEGER NOT NULL)",
        [],
    )
}

/// Deletes the `role = 'tool'` rows whose `timestamp_ms` is older than `cutoff`, the cutoff
/// `cutoff_ms` gives for `retention_days`, and whose transcript is `readable` for the recorded
/// `session_file`, plain or compressed. The prune keeps every other row, since it may be the only copy of
/// that result, and the calls that change a file (`edit`, `write`, `ast_rewrite`), whose path must stay findable.
///
/// The rows are walked on `(timestamp_ms, id)` from a cursor, `BATCH_ROWS` at a time, and the cursor
/// only moves forward. Each file is checked once per pass, outside any write transaction. A completed
/// pass stores its cutoff in `tool_prune_mark` and the next one starts there, so kept rows are not
/// walked again; an interrupted pass is redone.
///
/// `retention_days` of 0 turns the prune off and clears the stored cutoff, so the writers take every
/// `tool` row again. It also clears the mark, so the rows written while it was off are considered once
/// it is back on.
pub(super) fn prune(conn: &Connection, retention_days: u64, cutoff: i64) -> anyhow::Result<()> {
    create_mark_table(conn)?;
    if retention_days == 0 {
        conn.execute("DELETE FROM tool_row_floor", [])?;
        conn.execute("DELETE FROM tool_prune_mark", [])?;
        return Ok(());
    }
    // Stored before any delete, so a writer that runs during the prune is already held to the floor.
    conn.execute(
        "INSERT INTO tool_row_floor (id, cutoff_ms) VALUES (1, ?1) \
         ON CONFLICT(id) DO UPDATE SET cutoff_ms = excluded.cutoff_ms",
        params![cutoff],
    )?;
    // The mark is where the walk starts. A stored mark from an older rule may sit past rows that rule skipped
    // (NULL tool), so the first pass under a newer rule walks from the start once.
    conn.execute(
        "CREATE TABLE IF NOT EXISTS tool_prune_rule (id INTEGER PRIMARY KEY CHECK (id = 1), version INTEGER NOT NULL)",
        [],
    )?;
    let stored_rule: i64 = conn
        .query_row("SELECT version FROM tool_prune_rule WHERE id = 1", [], |row| row.get(0))
        .optional()?
        .unwrap_or(0);
    if stored_rule < PRUNE_RULE_VERSION {
        conn.execute("DELETE FROM tool_prune_mark", [])?;
        conn.execute(
            "INSERT INTO tool_prune_rule (id, version) VALUES (1, ?1) \
             ON CONFLICT(id) DO UPDATE SET version = excluded.version",
            params![PRUNE_RULE_VERSION],
        )?;
    }
    let mark = conn
        .query_row("SELECT cutoff_ms FROM tool_prune_mark WHERE id = 1", [], |row| row.get(0))
        .optional()?
        .unwrap_or(i64::MIN);
    let mut after = (mark, i64::MIN);
    let mut present: HashMap<String, bool> = HashMap::new();
    let mut batches = 0usize;
    loop {
        let batch: Vec<(i64, i64, String)> = {
            let mut statement = conn.prepare(
                "SELECT timestamp_ms, id, session_file FROM session_messages \
                 WHERE role = 'tool' AND timestamp_ms < ?1 AND (timestamp_ms, id) > (?2, ?3) \
                 AND (tool IS NULL OR tool NOT IN ('edit', 'write', 'ast_rewrite')) \
                 ORDER BY timestamp_ms, id LIMIT ?4",
            )?;
            let found = statement.query_map(params![cutoff, after.0, after.1, BATCH_ROWS], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
            found.collect::<rusqlite::Result<_>>()?
        };
        let Some(&(last_ms, last_id, _)) = batch.last() else {
            break;
        };
        let mut doomed: Vec<(i64, &str)> = Vec::new();
        for (_, id, session_file) in &batch {
            let found = match present.get(session_file) {
                Some(&found) => found,
                None => {
                    let found = readable(session_file);
                    present.insert(session_file.clone(), found);
                    found
                }
            };
            if found {
                doomed.push((*id, session_file));
            }
        }
        if !doomed.is_empty() {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let locked = std::time::Instant::now();
            {
                let mut delete = tx.prepare("DELETE FROM session_messages WHERE id = ?1 AND session_file = ?2")?;
                for (id, session_file) in doomed {
                    delete.execute(params![id, session_file])?;
                }
            }
            commit_then_leave_gap(tx, locked)?;
            batches += 1;
            if batches == MAX_BATCHES_PER_PASS {
                return Ok(());
            }
        }
        after = (last_ms, last_id);
    }
    // Stored only once the pass completes.
    conn.execute(
        "INSERT INTO tool_prune_mark (id, cutoff_ms) VALUES (1, ?1) \
         ON CONFLICT(id) DO UPDATE SET cutoff_ms = excluded.cutoff_ms",
        params![cutoff],
    )?;
    Ok(())
}
