//! The copy rule for call rows: the index counts each model call once. A `task` call's entry is
//! copied into its parent journal and counts from its origin, or from the copy when no origin row
//! exists. A call a peer machine relayed through this one is also in the peer lane's mirrored
//! journal here, and the journal's row is the one kept, with the relay row's `machine` and `lane`: the
//! relay server records the lane this machine lists for the peer's lane, and the peer's journal header
//! names the peer's own id.

use std::thread;
use std::time::Instant;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::metrics::{ingest, rollup};
use frank_session::session::entries::CallEntry;

/// The rows of one model call. A copy gets its own entry id and timestamp in the parent journal, so
/// only the fields of the cloned call body identify it. A NULL in any part matches no row.
const SAME_CALL: &str = "provider = ?1 AND model_requested = ?2 AND attempt = ?3 \
     AND request_start_ms = ?4 AND done_ms = ?5";

/// The origin rows a relayed row and a journal row of one call are paired by: `SAME_CALL` and the
/// token counts, so another call that ran in the same milliseconds is not taken for it.
const TWIN: &str = "provider = ?1 AND model_requested = ?2 AND attempt = ?3 \
     AND request_start_ms = ?4 AND done_ms = ?5 AND copied = 0 AND input_tokens IS ?6 \
     AND output_tokens IS ?7 AND cache_read_tokens IS ?8 AND cache_write_tokens IS ?9";

// A relayed row is told from a journal row that took its `machine` by its entry id:
// `RelayServer::record_calls` names it `relay-...`, and a journal entry id is hex.

/// Relayed rows `merge_relayed` pairs per transaction.
const MERGE_BATCH_ROWS: usize = 100;

/// What `TWIN` binds as `?1` to `?9`.
struct Identity {
    provider: String,
    model_requested: String,
    attempt: i64,
    request_start_ms: Option<i64>,
    done_ms: Option<i64>,
    tokens: [Option<i64>; 4],
}

/// Whether a call entry is a copy of another session's call, which a `task` call writes into its
/// own journal for the transcript. A copy carries the child's lane; the session that made the call
/// writes the origin row, and `write_call` decides which row the index keeps. A session that lives in
/// a lane names the lane in its header instead, because its own calls carry no lane.
pub(crate) fn is_copied(entry: &CallEntry) -> bool {
    entry.call.lane.is_some()
}

/// Writes one call row under the copy rule. An origin call replaces every other session's copy of the
/// same call, adjusting the rollup for each copy it removes. A copy is written only when no origin row
/// holds the same call. A relayed call and the journal's row of it pair one to one, whichever arrives
/// first: a relayed call gives the journal row its `machine` and `lane` and writes no row, and a journal
/// call removes the relayed row and takes both. `turn` is the call's turn in its session. `machine` is the peer machine that
/// made a relayed call, `None` for a call this machine made. Returns whether the row was written.
/// The caller's rollup advance covers the row this writes; the deleted rows of other sessions are
/// advanced here.
pub(super) fn write_call(
    conn: &Connection,
    session_id: &str,
    lane: Option<&str>,
    role: Option<&str>,
    machine: Option<&str>,
    entry: &CallEntry,
    turn: Option<i64>,
) -> anyhow::Result<bool> {
    let call = &entry.call;
    let attempt = i64::from(call.attempt);
    let request_start_ms = call
        .timing
        .request_start_ms
        .map(i64::try_from)
        .transpose()?;
    let done_ms = call.timing.done_ms.map(i64::try_from).transpose()?;
    let mut relayed: Option<RelayRow> = None;
    if is_copied(entry) {
        let origin: Option<i64> = conn
            .query_row(
                &format!("SELECT 1 FROM call WHERE {SAME_CALL} AND copied = 0"),
                params![
                    call.provider,
                    call.model_requested,
                    attempt,
                    request_start_ms,
                    done_ms
                ],
                |row| row.get(0),
            )
            .optional()?;
        if origin.is_some() {
            return Ok(false);
        }
    } else {
        let copies: Vec<(String, String)> = conn
            .prepare(&format!(
                "SELECT session_id, entry_id FROM call \
                 WHERE {SAME_CALL} AND copied = 1 AND session_id <> ?6"
            ))?
            .query_map(
                params![
                    call.provider,
                    call.model_requested,
                    attempt,
                    request_start_ms,
                    done_ms,
                    session_id
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;
        for (other, copy_id) in copies {
            remove_row(conn, &other, &copy_id)?;
        }
        let usage = &call.usage;
        let identity = Identity {
            provider: call.provider.clone(),
            model_requested: call.model_requested.clone(),
            attempt,
            request_start_ms,
            done_ms,
            tokens: [
                usage.input.map(i64::try_from).transpose()?,
                usage.output.map(i64::try_from).transpose()?,
                usage.cache_read.map(i64::try_from).transpose()?,
                usage.cache_write.map(i64::try_from).transpose()?,
            ],
        };
        if let Some(machine) = machine {
            let billed = call.billed.map(|basis| basis.db_value());
            if claim_journal_row(conn, &identity, machine, lane, billed)? {
                return Ok(false);
            }
        } else if let Some(row) = unpaired_relay_row(conn, &identity, session_id, &entry.id)? {
            relayed = Some(row);
        }
    }
    let mut billed = call.billed.map(|basis| basis.db_value());
    let (machine, lane) = match &relayed {
        Some(row) => {
            billed = billed.or(row.billed);
            (Some(row.machine.as_str()), row.lane.as_deref().or(lane))
        }
        None => (machine, lane),
    };
    ingest::upsert_call(conn, session_id, lane, role, machine, entry, turn, billed)?;
    if let Some(row) = &relayed {
        remove_row(conn, &row.session_id, &row.entry_id)?;
    }
    Ok(true)
}

/// Deletes one call row and takes it out of the rollup.
fn remove_row(conn: &Connection, session_id: &str, entry_id: &str) -> anyhow::Result<()> {
    let before = rollup::snapshot_entry(conn, session_id, entry_id)?;
    conn.execute(
        "DELETE FROM call WHERE session_id = ?1 AND entry_id = ?2",
        params![session_id, entry_id],
    )?;
    rollup::advance_entry(conn, session_id, entry_id, &before)
}

/// Sets `machine` and the relayed row's `lane` on one journal row of the relayed call that no relayed
/// call has marked yet, moving it to that lane in the rollup. A relayed call no lane made keeps the
/// journal row's lane. `billed` fills an unknown journal billing basis; a known one is kept.
/// Returns whether there was a row.
fn claim_journal_row(
    conn: &Connection,
    call: &Identity,
    machine: &str,
    lane: Option<&str>,
    billed: Option<i64>,
) -> anyhow::Result<bool> {
    let [input, output, cache_read, cache_write] = call.tokens;
    let found: Option<(String, String)> = conn
        .prepare_cached(&format!(
            "SELECT session_id, entry_id FROM call INDEXED BY call_request \
             WHERE {TWIN} AND machine IS NULL LIMIT 1"
        ))?
        .query_row(
            params![
                call.provider,
                call.model_requested,
                call.attempt,
                call.request_start_ms,
                call.done_ms,
                input,
                output,
                cache_read,
                cache_write
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((session_id, entry_id)) = found else {
        return Ok(false);
    };
    let before = rollup::snapshot_entry(conn, &session_id, &entry_id)?;
    conn.execute(
        "UPDATE call SET machine = ?3, lane = COALESCE(?4, lane), \
         billed = COALESCE(billed, ?5) \
         WHERE session_id = ?1 AND entry_id = ?2",
        params![session_id, entry_id, machine, lane, billed],
    )?;
    rollup::advance_entry(conn, &session_id, &entry_id, &before)?;
    Ok(true)
}

/// A relayed row a journal row stands for.
struct RelayRow {
    session_id: String,
    entry_id: String,
    machine: String,
    lane: Option<String>,
    billed: Option<i64>,
}

/// One relayed row the journal row being written stands for. None when that journal row already holds
/// a `machine`: it was paired on an earlier pass, and a second relayed row is another call.
fn unpaired_relay_row(
    conn: &Connection,
    call: &Identity,
    session_id: &str,
    entry_id: &str,
) -> anyhow::Result<Option<RelayRow>> {
    let [input, output, cache_read, cache_write] = call.tokens;
    Ok(conn
        .prepare_cached(&format!(
            "SELECT session_id, entry_id, machine, lane, billed FROM call INDEXED BY call_request \
             WHERE {TWIN} AND entry_id GLOB 'relay-*' AND NOT EXISTS (SELECT 1 FROM call WHERE session_id = ?10 AND entry_id = ?11 \
             AND machine IS NOT NULL) LIMIT 1"
        ))?
        .query_row(
            params![
                call.provider,
                call.model_requested,
                call.attempt,
                call.request_start_ms,
                call.done_ms,
                input,
                output,
                cache_read,
                cache_write,
                session_id,
                entry_id
            ],
            |row| {
                Ok(RelayRow {
                    session_id: row.get(0)?,
                    entry_id: row.get(1)?,
                    machine: row.get(2)?,
                    lane: row.get(3)?,
                    billed: row.get(4)?,
                })
            },
        )
        .optional()?)
}

/// Pairs the relayed rows that stand beside their journal rows, which an older build wrote as two. Each
/// pass reads only the rows written since the last one ended: a new relayed row is matched to any
/// journal row, and a new journal row to any relayed row. `relay_merge` keeps the last rowid done
/// (`next_rowid`) and the one this pass reads up to (`end_rowid`); deleting the newest row lowers both,
/// because SQLite gives its rowid to the next row (see the `relay_merge_reuse` trigger). Rows are found
/// with no write lock held, merged `MERGE_BATCH_ROWS` per transaction, and after each it sleeps as long
/// as that one took, so a waiting process gets the lock.
pub(super) fn merge_relayed(conn: &Connection) -> anyhow::Result<()> {
    let (next, end): (i64, i64) = conn.query_row(
        "SELECT COALESCE((SELECT next_rowid FROM relay_merge WHERE id = 1), 0), \
         COALESCE(MAX(rowid), 0) FROM call",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if next == end {
        return Ok(());
    }
    // A full VACUUM may have renumbered the rows below the last one done.
    let next = next.min(end);
    conn.execute(
        "INSERT INTO relay_merge (id, next_rowid, end_rowid) VALUES (1, ?1, ?2) \
         ON CONFLICT(id) DO UPDATE SET next_rowid = ?1, end_rowid = ?2",
        params![next, end],
    )?;
    rollup::ensure_generation(conn)?;
    // `at` is the new row that brought the relayed row `a` here. A pass from the start reads every
    // relayed row itself, so it looks for none by its journal row.
    let found: Vec<(i64, String, String, String, Option<String>, Identity, Option<i64>)> = conn
        .prepare(
            "WITH found (at, relay) AS ( \
               SELECT n.rowid, n.rowid FROM call AS n NOT INDEXED \
               WHERE n.rowid > ?1 AND n.rowid <= ?2 AND n.entry_id GLOB 'relay-*' \
               UNION ALL \
               SELECT n.rowid, r.rowid FROM call AS n NOT INDEXED \
               CROSS JOIN call AS r INDEXED BY call_request \
                 ON r.request_start_ms = n.request_start_ms AND r.done_ms = n.done_ms \
                 AND r.provider = n.provider AND r.model_requested = n.model_requested \
                 AND r.attempt = n.attempt AND r.entry_id GLOB 'relay-*' \
               WHERE ?1 > 0 AND n.rowid > ?1 AND n.rowid <= ?2 AND n.copied = 0 AND n.machine IS NULL) \
             SELECT f.at, a.session_id, a.entry_id, a.machine, a.lane, a.provider, \
             a.model_requested, a.attempt, a.request_start_ms, a.done_ms, a.input_tokens, \
             a.output_tokens, a.cache_read_tokens, a.cache_write_tokens, a.billed \
             FROM found AS f CROSS JOIN call AS a ON a.rowid = f.relay \
             WHERE a.copied = 0 AND a.machine IS NOT NULL \
             AND EXISTS (SELECT 1 FROM call AS b INDEXED BY call_request \
               WHERE b.request_start_ms = a.request_start_ms AND b.done_ms = a.done_ms \
               AND b.provider = a.provider AND b.model_requested = a.model_requested \
               AND b.attempt = a.attempt AND b.copied = 0 AND b.machine IS NULL \
               AND b.input_tokens IS a.input_tokens AND b.output_tokens IS a.output_tokens \
               AND b.cache_read_tokens IS a.cache_read_tokens \
               AND b.cache_write_tokens IS a.cache_write_tokens) \
             ORDER BY f.at",
        )?
        .query_map(params![next, end], |row| {
            let call = Identity {
                provider: row.get(5)?,
                model_requested: row.get(6)?,
                attempt: row.get(7)?,
                request_start_ms: row.get(8)?,
                done_ms: row.get(9)?,
                tokens: [row.get(10)?, row.get(11)?, row.get(12)?, row.get(13)?],
            };
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, call, row.get(14)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for batch in found.chunks(MERGE_BATCH_ROWS) {
        let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let locked = Instant::now();
        for (_, session_id, entry_id, machine, lane, call, billed) in batch {
            // Another process, or an earlier entry here, may have merged this row since the read.
            let present: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM call WHERE session_id = ?1 AND entry_id = ?2)",
                params![session_id, entry_id],
                |row| row.get(0),
            )?;
            if present && claim_journal_row(&transaction, call, machine, lane.as_deref(), *billed)? {
                remove_row(&transaction, session_id, entry_id)?;
            }
        }
        // One less than the last row read: the next entries may be for the same row.
        if let Some(last) = batch.last() {
            transaction.execute(
                "UPDATE relay_merge SET next_rowid = MIN(?1, end_rowid) WHERE id = 1",
                [last.0 - 1],
            )?;
        }
        transaction.commit()?;
        thread::sleep(locked.elapsed());
    }
    conn.execute("UPDATE relay_merge SET next_rowid = end_rowid WHERE id = 1", [])?;
    Ok(())
}
