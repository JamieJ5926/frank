//! Moves the transcript search `hit` rows of the metrics index into the session archive, then drops the
//! search tables from the index.
//!
//! A `hit` row is a transcript entry the search index holds. A row is dropped only once a store provably
//! holds its text: either the archive's `session_messages` holds the same entry under its session id and
//! entry id, or the row is sealed (at or before its session's seal in `cold_session`) with a role the
//! cold file copies (`roles`, the archive roles). Any other row is moved into `session_messages`: with
//! `seq = -1` as an ordinary row, or with `seq = -2` when its session is sealed (the seal trigger would
//! refuse a `-1` row, and the seal never copies or deletes a `-2` row, since no cold copy takes its role).
//! A row the move cannot store stays in the `hit` table, so its text is not lost.
//!
//! Nothing stores a cursor: a row already held is the progress mark. Every pass rescans the `hit` table
//! while it exists, so a row a rollback re-wrote, or a move cut short by a deadline, a crash or the disk
//! floor, is found by the next pass.
//!
//! The steps, in order:
//! 1. `hit_move`, the state row in the archive, records what is missing (`missing_rows`, `missing_bytes`).
//! 2. The missing rows move in transactions of `MOVE_ROWS`, each with full durability. Before each one the
//!    caller's `has_room` is asked; when the disk is under its floor, or a chunk's probe refuses, the pass
//!    stops there and the search tables stay until a later pass finds room.
//! 3. A pass that stores nothing stops, leaving the rows no store holds in place.
//! 4. The search tables are dropped in short steps (`drop_hit_tables`). Rows still unheld keep `hit`
//!    (their text is not in a store). The index keeps the pages the dropped tables free, and new rows
//!    reuse them; nothing hands them back to the disk.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::{FRANK_SOURCE, with_full_durability};

/// The hit ids read per window. Missing rows are found and moved window by window, so no pass holds the
/// whole table in memory.
const WINDOW_ROWS: i64 = 5_000;
/// Missing rows moved per write transaction.
const MOVE_ROWS: usize = 100;
/// The `seq` of a moved row that its session's seal covers but no cold copy holds (its role is outside the
/// archive roles). The seal trigger lets such a row in, and the seal neither copies nor deletes it.
const SEQ_OUTSIDE_COLD: i64 = -2;

const STATE_DDL: &str = "CREATE TABLE IF NOT EXISTS hit_move (id INTEGER PRIMARY KEY CHECK (id = 1), \
     missing_rows INTEGER NOT NULL, missing_bytes INTEGER NOT NULL, moved_rows INTEGER NOT NULL DEFAULT 0, \
     moved_bytes INTEGER NOT NULL DEFAULT 0)";

/// One row of the metrics index's `hit` table, with the columns a move reads.
struct HitRow {
    id: i64,
    session_id: String,
    entry_id: String,
    session_path: String,
    session_dir: String,
    ts_ms: i64,
    role: String,
    text: String,
}

/// Where a moved row goes: the archived file it belongs to, with the owner that file's rows carry.
struct Target {
    path: String,
    workspace: String,
    source: String,
    lane: Option<String>,
    seat: Option<String>,
}

/// What one pass did: the rows and bytes it stored, whether the disk floor stopped it, and the rows and
/// bytes that no store holds (the pass could not store them, so they stay in `hit`).
struct Pass {
    rows: i64,
    bytes: i64,
    paused: bool,
    kept: i64,
    kept_bytes: i64,
}

/// One move step over the missing rows: the rows stored, and whether the disk floor refused a chunk.
struct Step {
    rows: i64,
    bytes: i64,
    refused: bool,
}

/// Whether the metrics index still holds the search `hit` table. While it does, the metrics prune runs
/// with its byte cap off, so the cap never deletes ledger days to pay for hit bytes.
pub fn hit_present(metrics: &Connection) -> anyhow::Result<bool> {
    table_exists(metrics, "hit")
}

/// Runs the move once: moves what is missing into `session_messages` and drops the search tables from the
/// index. `roles` are the archive roles, the roles a cold copy holds. `has_room` says whether the archive's
/// volume is above the free-space floor; while it is not, the move stops before its next chunk and leaves
/// the search tables in place, so the next pass carries on. Returns the log piece for what this run did, or
/// `None` when there was no `hit` table.
pub fn run(
    metrics: &Connection,
    archive: &Connection,
    now_ms: i64,
    roles: &[String],
    has_room: &dyn Fn() -> bool,
) -> anyhow::Result<Option<String>> {
    archive.execute_batch(STATE_DDL)?;
    if !table_exists(metrics, "hit")? {
        return Ok(None);
    }
    let pass = move_all(metrics, archive, now_ms, roles, has_room)?;
    if pass.paused {
        return Ok(Some(format!(
            "hit move: paused after {} search rows ({} bytes), the disk is under its floor",
            pass.rows, pass.bytes
        )));
    }
    drop_hit_tables(metrics, archive, roles, pass.kept > 0)?;
    let mut pieces = Vec::new();
    if pass.rows > 0 {
        pieces.push(format!(
            "moved {} search rows ({} bytes) into session_messages",
            pass.rows, pass.bytes
        ));
    }
    if pass.kept > 0 {
        pieces.push(format!(
            "kept {} search rows ({} bytes) that no store holds: a sealed session refuses them, they stay in the index",
            pass.kept, pass.kept_bytes
        ));
    } else {
        pieces.push("dropped the search tables from the index".to_owned());
    }
    Ok(Some(format!("hit move: {}", pieces.join(", "))))
}

/// Counts what is missing, moves it, and counts again until nothing is missing, the disk floor stops it, or
/// a pass stores nothing: the rows it still counts are then rows no store holds.
fn move_all(
    metrics: &Connection,
    archive: &Connection,
    now_ms: i64,
    roles: &[String],
    has_room: &dyn Fn() -> bool,
) -> anyhow::Result<Pass> {
    let mut pass = Pass {
        rows: 0,
        bytes: 0,
        paused: false,
        kept: 0,
        kept_bytes: 0,
    };
    loop {
        let (missing_rows, missing_bytes) = count_missing(metrics, archive, roles)?;
        write_missing(archive, missing_rows, missing_bytes)?;
        if missing_rows == 0 {
            return Ok(pass);
        }
        if !has_room() {
            pass.paused = true;
            return Ok(pass);
        }
        let step = move_missing(metrics, archive, now_ms, roles, has_room)?;
        pass.rows += step.rows;
        pass.bytes += step.bytes;
        if step.refused {
            pass.paused = true;
            return Ok(pass);
        }
        if step.rows == 0 {
            pass.kept = missing_rows;
            pass.kept_bytes = missing_bytes;
            return Ok(pass);
        }
    }
}

/// The rows and text bytes of the hit rows no store holds, counted window by window.
fn count_missing(metrics: &Connection, archive: &Connection, roles: &[String]) -> anyhow::Result<(i64, i64)> {
    let (mut rows, mut bytes) = (0, 0);
    let top = max_id(metrics)?;
    let mut lo = 0;
    while lo < top {
        for row in read_window(metrics, lo, lo + WINDOW_ROWS)? {
            if !held(archive, &row, roles)? {
                rows += 1;
                bytes += i64::try_from(row.text.len())?;
            }
        }
        lo += WINDOW_ROWS;
    }
    Ok((rows, bytes))
}

/// Moves the missing hit rows, window by window, in transactions of `MOVE_ROWS`. Stops early, with the rows
/// stored so far, once `has_room` is false before a chunk.
fn move_missing(
    metrics: &Connection,
    archive: &Connection,
    now_ms: i64,
    roles: &[String],
    has_room: &dyn Fn() -> bool,
) -> anyhow::Result<Step> {
    let mut step = Step {
        rows: 0,
        bytes: 0,
        refused: false,
    };
    let top = max_id(metrics)?;
    let mut lo = 0;
    while lo < top {
        let mut missing = Vec::new();
        for row in read_window(metrics, lo, lo + WINDOW_ROWS)? {
            if !held(archive, &row, roles)? {
                missing.push(row);
            }
        }
        for chunk in missing.chunks(MOVE_ROWS) {
            if !has_room() {
                step.refused = true;
                return Ok(step);
            }
            let (rows, bytes) = move_chunk(archive, chunk, now_ms, roles)?;
            step.rows += rows;
            step.bytes += bytes;
        }
        lo += WINDOW_ROWS;
    }
    Ok(step)
}

/// Inserts one transaction's rows into `session_messages` and adds the rows stored to the state row's
/// moved counts, in one write with full durability. A row the archive holds by the time the write lock is
/// taken is skipped, so a row another writer archived in between is not inserted twice. The seal trigger
/// refuses an insert at or before a sealed session's seal (`RAISE(IGNORE)`): such a row is not counted.
fn move_chunk(archive: &Connection, chunk: &[HitRow], now_ms: i64, roles: &[String]) -> anyhow::Result<(i64, i64)> {
    with_full_durability(archive, || {
        let tx = Transaction::new_unchecked(archive, TransactionBehavior::Immediate)?;
        let (mut rows, mut bytes) = (0, 0);
        for row in chunk {
            if held(&tx, row, roles)? {
                continue;
            }
            let target = target_file(&tx, row, now_ms)?;
            let seq = if covered_by_seal(&tx, row, &target)? {
                SEQ_OUTSIDE_COLD
            } else {
                -1
            };
            let stored = tx.execute(
                "INSERT INTO session_messages (workspace, session_file, seq, timestamp_ms, role, text, source, \
                 entry_id, lane, seat) VALUES (?1, ?2, ?10, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    target.workspace,
                    target.path,
                    row.ts_ms,
                    row.role,
                    row.text,
                    target.source,
                    row.entry_id,
                    target.lane,
                    target.seat,
                    seq
                ],
            )?;
            if stored == 0 {
                continue;
            }
            rows += 1;
            bytes += i64::try_from(row.text.len())?;
        }
        tx.execute(
            "UPDATE hit_move SET moved_rows = moved_rows + ?1, moved_bytes = moved_bytes + ?2 WHERE id = 1",
            params![rows, bytes],
        )?;
        tx.commit()?;
        Ok((rows, bytes))
    })
}

/// Whether a store provably holds this hit row's text. The archive holds it when a row under any archived
/// file of this session id has the same entry id. A sealed row is held by the cold file only when its role
/// is an archive role, since the cold file copies only those roles; a row of another role (such as `bash`)
/// that a sealed session wrote is in neither store. The sealed check matches by session id, not by path,
/// so a row whose file was re-keyed still reads as held.
fn held(archive: &Connection, row: &HitRow, roles: &[String]) -> anyhow::Result<bool> {
    if row.ts_ms > 0 && roles.iter().any(|role| role == &row.role) {
        let sealed: i64 = archive.query_row(
            "SELECT COALESCE(MAX(sealed_ms), -1) FROM cold_session WHERE session_id = ?1",
            params![row.session_id],
            |found| found.get(0),
        )?;
        if row.ts_ms <= sealed {
            return Ok(true);
        }
    }
    Ok(archive.query_row(
        "SELECT EXISTS (SELECT 1 FROM archived_file f JOIN session_messages m ON m.session_file = f.path \
         WHERE f.session_id = ?1 AND m.entry_id = ?2)",
        params![row.session_id, row.entry_id],
        |found| found.get(0),
    )?)
}

/// Whether the seal of the row's transcript covers the row's time, so the seal trigger would refuse an
/// insert of it. A row the move stores then is one no cold copy holds when its role is outside the archive
/// roles (`held` says so before it gets here).
fn covered_by_seal(archive: &Connection, row: &HitRow, target: &Target) -> anyhow::Result<bool> {
    Ok(row.ts_ms > 0
        && archive.query_row(
            "SELECT EXISTS (SELECT 1 FROM cold_session WHERE session_file = ?1 AND session_id = ?2 AND ?3 <= sealed_ms)",
            params![super::cold::seal_key(&target.path), row.session_id, row.ts_ms],
            |found| found.get(0),
        )?)
}

/// The archived file a moved row is filed under: the file of its session id whose path equals the hit's
/// when there is one, else any file of the session, with that file's workspace, source, lane and seat. A
/// session no archived file holds gets a placeholder file at mtime `-1` (the pending mark of
/// `session_archive.rs`, `PASS_PENDING_MTIME_MS`), so the next pass reads its transcript in full; the
/// moved text is the only copy until then. The placeholder's workspace is the hit's session directory.
fn target_file(archive: &Connection, row: &HitRow, now_ms: i64) -> anyhow::Result<Target> {
    let found = archive
        .query_row(
            "SELECT f.path, f.workspace, f.source, \
             (SELECT m.lane FROM session_messages m WHERE m.session_file = f.path LIMIT 1), \
             (SELECT m.seat FROM session_messages m WHERE m.session_file = f.path LIMIT 1) \
             FROM archived_file f WHERE f.session_id = ?1 ORDER BY (f.path = ?2) DESC, f.path LIMIT 1",
            params![row.session_id, row.session_path],
            |found| {
                Ok(Target {
                    path: found.get(0)?,
                    workspace: found.get(1)?,
                    source: found.get(2)?,
                    lane: found.get(3)?,
                    seat: found.get(4)?,
                })
            },
        )
        .optional()?;
    if let Some(target) = found {
        return Ok(target);
    }
    let name = Path::new(&row.session_path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    archive.execute(
        "INSERT INTO archived_file (path, workspace, session_id, name, mtime_ms, size, seq, archived_at_ms, source) \
         VALUES (?1, ?2, ?3, ?4, -1, 0, 0, ?5, ?6)",
        params![
            row.session_path,
            row.session_dir,
            row.session_id,
            name,
            now_ms,
            FRANK_SOURCE
        ],
    )?;
    Ok(Target {
        path: row.session_path.clone(),
        workspace: row.session_dir.clone(),
        source: FRANK_SOURCE.to_owned(),
        lane: None,
        seat: None,
    })
}

/// The hit rows whose ids lie in `(lo, hi]`, in id order.
fn read_window(metrics: &Connection, lo: i64, hi: i64) -> anyhow::Result<Vec<HitRow>> {
    let mut statement = metrics.prepare_cached(
        "SELECT id, session_id, entry_id, session_path, session_dir, ts_ms, role, text FROM hit \
         WHERE id > ?1 AND id <= ?2 ORDER BY id",
    )?;
    let rows = statement.query_map(params![lo, hi], |row| {
        Ok(HitRow {
            id: row.get(0)?,
            session_id: row.get(1)?,
            entry_id: row.get(2)?,
            session_path: row.get(3)?,
            session_dir: row.get(4)?,
            ts_ms: row.get(5)?,
            role: row.get(6)?,
            text: row.get(7)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn max_id(metrics: &Connection) -> anyhow::Result<i64> {
    Ok(metrics.query_row("SELECT COALESCE(MAX(id), 0) FROM hit", [], |row| row.get(0))?)
}

fn table_exists(conn: &Connection, name: &str) -> anyhow::Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        params![name],
        |row| row.get(0),
    )?)
}

/// Records what the count found missing: the state row is created here, by the first count of a pass.
fn write_missing(archive: &Connection, rows: i64, bytes: i64) -> anyhow::Result<()> {
    with_full_durability(archive, || {
        archive.execute(
            "INSERT INTO hit_move (id, missing_rows, missing_bytes) VALUES (1, ?1, ?2) \
             ON CONFLICT(id) DO UPDATE SET missing_rows = excluded.missing_rows, missing_bytes = excluded.missing_bytes",
            params![rows, bytes],
        )?;
        Ok(())
    })
}

/// Drops the search tables from the index in short steps: the meta row, the two search indexes, the
/// trigram index's rows in chunks, then the tables. With rows no store holds (`kept`), `hit` stays: each
/// window deletes only the rows a store now holds, so the held rows leave and the others remain. Each step
/// is its own write, and each finds what it names already gone or still present, so a pass cut short
/// resumes here.
fn drop_hit_tables(metrics: &Connection, archive: &Connection, roles: &[String], kept: bool) -> anyhow::Result<()> {
    if table_exists(metrics, "meta")? {
        metrics.execute("DELETE FROM meta", [])?;
    }
    metrics.execute_batch("DROP INDEX IF EXISTS hit_path; DROP INDEX IF EXISTS hit_dir;")?;
    if table_exists(metrics, "hit_fts_data")? {
        while metrics.execute(
            "DELETE FROM hit_fts_data WHERE id IN (SELECT id FROM hit_fts_data LIMIT ?1)",
            params![WINDOW_ROWS],
        )? > 0
        {}
    }
    metrics.execute_batch("DROP TABLE IF EXISTS hit_fts")?;
    let top = max_id(metrics)?;
    let mut lo = 0;
    while lo < top {
        if kept {
            for row in read_window(metrics, lo, lo + WINDOW_ROWS)? {
                if held(archive, &row, roles)? {
                    metrics.execute("DELETE FROM hit WHERE id = ?1", params![row.id])?;
                }
            }
        } else {
            metrics.execute(
                "DELETE FROM hit WHERE id > ?1 AND id <= ?2",
                params![lo, lo + WINDOW_ROWS],
            )?;
        }
        lo += WINDOW_ROWS;
    }
    if !kept {
        metrics.execute_batch("DROP TABLE IF EXISTS hit")?;
    }
    metrics.execute_batch(
        "DROP TABLE IF EXISTS indexed_file; DROP TABLE IF EXISTS failed_file; DROP TABLE IF EXISTS meta;",
    )?;
    Ok(())
}
