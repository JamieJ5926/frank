//! The search index's write path: one file's checkpoint, full indexing, appended indexing and
//! row deletion. `index.rs` drives these; the query half stays in `mod.rs`.

use std::fs;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::rows;
use super::{Row, modified_ms, path_text};
use crate::metrics::rollup;
use crate::session_archive;
use frank_session::session::SessionManager;
use frank_session::session::store::read_header;

/// What the index recorded of one session file when it last wrote its rows. `parsed_bytes`,
/// `head_hash` and `tail_hash` are the offset checkpoint `session_archive::appended_entries` reads;
/// `seq` is the file's entry count at that offset.
pub(crate) struct Checkpoint {
    pub mtime_ms: i64,
    pub size: i64,
    pub session_id: String,
    pub parsed_bytes: i64,
    pub head_hash: String,
    pub tail_hash: String,
    pub seq: i64,
}

pub(crate) fn checkpoint(conn: &Connection, path: &Path) -> anyhow::Result<Option<Checkpoint>> {
    Ok(conn
        .query_row(
            "SELECT mtime_ms, size, session_id, parsed_bytes, head_hash, tail_hash, seq \
             FROM indexed_file WHERE path = ?1",
            params![path_text(path)],
            |row| {
                Ok(Checkpoint {
                    mtime_ms: row.get(0)?,
                    size: row.get(1)?,
                    session_id: row.get(2)?,
                    parsed_bytes: row.get(3)?,
                    head_hash: row.get(4)?,
                    tail_hash: row.get(5)?,
                    seq: row.get(6)?,
                })
            },
        )
        .optional()?)
}

/// Rewrites the rows of `path`, which `manager` read, and records its checkpoint.
pub(crate) fn index_file(
    conn: &Connection,
    manager: &SessionManager,
    path: &Path,
    mtime_ms: i64,
    size: i64,
    now_ms: i64,
) -> anyhow::Result<()> {
    let session_id = manager.header().id.clone();
    let rows = rows::session_rows(manager)?;
    let (parsed_bytes, head_hash, tail_hash) = session_archive::checkpoint_position(
        path, mtime_ms, size,
    )?
    .unwrap_or((0, String::new(), String::new()));
    let seq = i64::try_from(manager.entries()?.len())?;
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    delete_rows(&tx, &path_text(path))?;
    insert_rows(&tx, path, &rows)?;
    let dir = path.parent().unwrap_or_else(|| Path::new(""));
    tx.execute(
        "INSERT INTO indexed_file (path, session_dir, session_id, mtime_ms, size, indexed_at_ms, \
         parsed_bytes, head_hash, tail_hash, seq) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
         ON CONFLICT(path) DO UPDATE SET session_dir = excluded.session_dir, \
         session_id = excluded.session_id, mtime_ms = excluded.mtime_ms, size = excluded.size, \
         indexed_at_ms = excluded.indexed_at_ms, parsed_bytes = excluded.parsed_bytes, \
         head_hash = excluded.head_hash, tail_hash = excluded.tail_hash, seq = excluded.seq",
        params![
            path_text(path),
            path_text(dir),
            session_id,
            mtime_ms,
            size,
            now_ms,
            parsed_bytes,
            head_hash,
            tail_hash,
            seq,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Indexes only the entries `path` gained past its checkpoint offset. `Ok(None)` when the
/// checkpoint has no offset or the offset no longer describes the file, so the caller reads the
/// whole file. `Ok(Some(consumed))` is the appended byte count. A torn last line keeps the checkpoint's size, so the next pass sees the file as
/// changed and reads the rest.
pub(crate) fn try_index_appended(
    conn: &Connection,
    path: &Path,
    mtime_ms: i64,
    size: i64,
    now_ms: i64,
) -> anyhow::Result<Option<u64>> {
    let Some(stored) = checkpoint(conn, path)? else {
        return Ok(None);
    };
    if stored.parsed_bytes == 0 {
        return Ok(None);
    }
    let archive_checkpoint = session_archive::Checkpoint {
        workspace: String::new(),
        session_id: stored.session_id.clone(),
        name: String::new(),
        seq: stored.seq,
        parsed_bytes: stored.parsed_bytes,
        head_hash: stored.head_hash.clone(),
        tail_hash: stored.tail_hash.clone(),
        roles: String::new(),
        turn: "unknown".to_owned(),
    };
    let (mut file, decoded_len) = session_archive::open_transcript(path)?;
    let Some(appended) =
        session_archive::appended_entries(&mut file, &archive_checkpoint, decoded_len)?
    else {
        return Ok(None);
    };
    // A typed user message whose pre-reply entry sits before the checkpoint needs the whole file,
    // or its generated line stays searchable.
    if rows::leaves_batch(&appended.entries) {
        return Ok(None);
    }
    // A file that moved while it was read would give hashes of other bytes: the whole file is read.
    let after = fs::metadata(path)?;
    if modified_ms(&after) != mtime_ms || i64::try_from(after.len())? != size {
        return Ok(None);
    }
    let parsed_bytes = stored.parsed_bytes + i64::try_from(appended.consumed)?;
    let (head_hash, tail_hash) =
        session_archive::position_hashes(&mut file, u64::try_from(parsed_bytes)?)?;
    let decoded_len = i64::try_from(decoded_len)?;
    let seq = stored.seq + i64::try_from(appended.entries.len())?;
    // The header is on the file's first line, which the appended read does not parse.
    let Some(header) = read_header(path) else {
        return Ok(None);
    };
    let child = header.child_composition.is_some();
    let new_rows = rows::rows_from(
        &stored.session_id,
        &appended.entries,
        usize::try_from(stored.seq)?,
        child,
    )?;
    // Only a read that reached the file's end records the file's stat: a torn tail keeps the old
    // size, so the next pass does not take the file for fresh.
    let (mtime_ms, size) = if parsed_bytes == decoded_len {
        (mtime_ms, size)
    } else {
        (stored.mtime_ms, stored.size)
    };
    let dir = path.parent().unwrap_or_else(|| Path::new(""));
    // The offset is read again inside the write transaction, the same rule as
    // `metrics::ingest::ingest_appended`: a second catch-up that waited on the lock sees the
    // offset this one stored and inserts nothing twice. Inserting the same entries fails the
    // unique key and the caller's error path would drop the file's rows.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let Some(fresh) = checkpoint(&tx, path)? else {
        return Ok(None);
    };
    if fresh.parsed_bytes != stored.parsed_bytes
        || fresh.seq != stored.seq
        || fresh.tail_hash != stored.tail_hash
    {
        return Ok(Some(0));
    }
    insert_rows(&tx, path, &new_rows)?;
    tx.execute(
        "UPDATE indexed_file SET session_dir = ?2, mtime_ms = ?3, size = ?4, indexed_at_ms = ?5, \
         parsed_bytes = ?6, head_hash = ?7, tail_hash = ?8, seq = ?9 WHERE path = ?1",
        params![
            path_text(path),
            path_text(dir),
            mtime_ms,
            size,
            now_ms,
            parsed_bytes,
            head_hash,
            tail_hash,
            seq,
        ],
    )?;
    tx.commit()?;
    Ok(Some(appended.consumed))
}

/// Inserts the rows of the file at `path`, each with its FTS5 companion. A row older than the
/// metrics retention cutoff is skipped, so a re-index does not bring back what a prune deleted.
fn insert_rows(conn: &Connection, path: &Path, rows: &[Row]) -> anyhow::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new(""));
    let cutoff = rollup::stored_cutoff(conn)?;
    for row in rows {
        if cutoff > 0 && row.ts_ms < cutoff {
            continue;
        }
        // A re-read of a file re-derives its rows, so an entry that already exists is replaced in
        // place and keeps its id. The FTS companion shares that id, so its row is replaced too. It
        // is deleted first: an external content index reads the old text from `hit`.
        conn.prepare_cached(
            "DELETE FROM hit_fts WHERE rowid IN \
             (SELECT id FROM hit WHERE session_id = ?1 AND entry_id = ?2)",
        )?
        .execute(params![&row.session_id, &row.entry_id])?;
        let id: i64 = conn.query_row(
            "INSERT INTO hit (session_id, entry_id, session_path, session_dir, ts_ms, role, text) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT (session_id, entry_id) DO UPDATE SET session_path = excluded.session_path, \
             session_dir = excluded.session_dir, ts_ms = excluded.ts_ms, role = excluded.role, \
             text = excluded.text RETURNING id",
            params![
                &row.session_id,
                &row.entry_id,
                path_text(path),
                path_text(dir),
                row.ts_ms,
                row.role,
                &row.text,
            ],
            |found| found.get(0),
        )?;
        conn.execute(
            "INSERT INTO hit_fts (rowid, text) VALUES (?1, ?2)",
            params![id, &row.text],
        )?;
    }
    Ok(())
}

pub(crate) fn delete_file(conn: &Connection, path: &Path) -> anyhow::Result<()> {
    let path = path_text(path);
    // One transaction: a kill between the deletes must not leave a `hit` row with no index entry.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    delete_rows(&tx, &path)?;
    tx.execute("DELETE FROM indexed_file WHERE path = ?1", params![path])?;
    tx.commit()?;
    Ok(())
}

fn delete_rows(conn: &Connection, path: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM hit_fts WHERE rowid IN (SELECT id FROM hit WHERE session_path = ?1)",
        params![path],
    )?;
    conn.execute("DELETE FROM hit WHERE session_path = ?1", params![path])?;
    Ok(())
}
