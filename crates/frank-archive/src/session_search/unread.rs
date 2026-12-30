//! The transcript text the archive has not read yet: the complete lines each session file gained past its
//! checkpoint (`archived_file`), held in memory so a search finds them before the archive pass writes
//! them. A checkpoint that no longer fits its file (the head or tail changed, or the file shrank) reads the
//! whole file and skips the entries the archive already holds. A `.jsonl.zst` whose plain file is archived
//! is skipped: the archive holds its text. The reads are capped at `sessionSearch.backfillBytesPerPass`
//! bytes, newest file first; a file past the cap is left out and counted, and the archive pass reads it.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use super::{modified_ms, path_text, rows, session_files};
use crate::session_archive::{Checkpoint, appended_entries, open_transcript};
use frank_session::session::SessionManager;

/// The unread messages. Declared like the archive's `session_messages_fts` (`session_archive.rs`), so both
/// tokenize the same way; the columns after `text` name the message and are not matched.
const SCHEMA: &str = "
CREATE VIRTUAL TABLE unread_fts USING fts5(
  text, session_file UNINDEXED, session_id UNINDEXED, entry_id UNINDEXED, role UNINDEXED, ts_ms UNINDEXED);";

/// The unread messages that hold the query, newest first, in the column order `mod.rs` reads hits in. The
/// bound values are those `mod.rs` `bound` gives: `?1` the query, `?2` the folder or NULL, `?3`..`?5` the
/// cursor or NULL, `?6` the limit.
pub(super) const HITS: &str = "
SELECT ts_ms, session_id, entry_id, session_file, role, snippet(unread_fts, 0, '[', ']', '...', 16)
FROM unread_fts
WHERE unread_fts MATCH ?1
  AND (?2 IS NULL OR (session_file > ?2 || '/' AND session_file < ?2 || '0' AND instr(substr(session_file, length(?2) + 2), '/') = 0))
  AND (?3 IS NULL OR (ts_ms, session_id, entry_id) < (?3, ?4, ?5))
ORDER BY ts_ms DESC, session_id DESC, entry_id DESC
LIMIT ?6";

/// The unread messages under a root, in a memory database, and the session files the budget left out.
pub struct Unread {
    pub conn: Connection,
    /// The session files the byte budget left out; the archive pass reads them.
    pub left_out: usize,
}

/// How one session file's read ended.
enum Outcome {
    /// The file was read; the bytes it cost against the budget.
    Read(u64),
    /// The archive holds the file's text: a compressed file whose plain file is archived.
    Held,
    /// The file needs more bytes than the budget has left.
    LeftOut,
}

/// The unread messages of the session files under `root`, newest file first, within `budget` bytes.
/// `archive` is the archive the checkpoints come from. `roles` are the roles the archive writes, so a
/// message of any other role is not searched.
pub fn read(archive: &Connection, root: &Path, budget: u64, roles: &[String]) -> Result<Unread> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch(SCHEMA)?;
    let mut files = Vec::new();
    collect(root, &mut files);
    let mut dated = files
        .into_iter()
        .map(|path| -> Result<(i64, PathBuf)> { Ok((modified_ms(&fs::metadata(&path)?), path)) })
        .collect::<Result<Vec<_>>>()?;
    dated.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut spent = 0u64;
    let mut left_out = 0;
    for (_, path) in &dated {
        match read_file(&conn, archive, path, roles, budget.saturating_sub(spent))? {
            Outcome::Read(bytes) => spent = spent.saturating_add(bytes),
            Outcome::Held => {}
            Outcome::LeftOut => left_out += 1,
        }
    }
    Ok(Unread { conn, left_out })
}

/// Every session file under `dir`, at any depth, without following a symlinked folder.
fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
    files.extend(session_files(dir));
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            collect(&entry.path(), files);
        }
    }
}

/// Reads the unread messages of the file at `path` if they fit in `room` bytes. The checkpoint's read
/// past its offset is sized first, so a file past the budget is not read.
fn read_file(
    conn: &Connection,
    archive: &Connection,
    path: &Path,
    roles: &[String],
    room: u64,
) -> Result<Outcome> {
    if is_compressed(path) && checkpoint_of(archive, &path.with_extension(""))?.is_some() {
        return Ok(Outcome::Held);
    }
    let checkpoint = checkpoint_of(archive, path)?;
    let (mut file, len) = open_transcript(path)?;
    let past = match &checkpoint {
        Some(checkpoint) => len.saturating_sub(u64::try_from(checkpoint.parsed_bytes)?),
        None => len,
    };
    if past > room {
        return Ok(Outcome::LeftOut);
    }
    if let Some(checkpoint) = &checkpoint
        && let Some(appended) = appended_entries(&mut file, checkpoint, len)?
    {
        let found = rows::rows_from(
            &checkpoint.session_id,
            appended.entries.as_slice(),
            usize::try_from(checkpoint.seq)?,
            false,
        )?;
        add(conn, path, &found, roles)?;
        return Ok(Outcome::Read(appended.consumed));
    }
    // The checkpoint does not fit the file, or there is none: the whole file, less what the archive holds.
    if len > room {
        return Ok(Outcome::LeftOut);
    }
    let manager = SessionManager::open_read_only(path)?;
    let archived = archived_entries(archive, path)?;
    let found: Vec<rows::Row> = rows::session_rows(&manager)?
        .into_iter()
        .filter(|row| !archived.contains(&row.entry_id))
        .collect();
    add(conn, path, &found, roles)?;
    Ok(Outcome::Read(len))
}

fn is_compressed(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "zst")
}

/// The archive's checkpoint row for the file at `path`, with the columns `checkpoint.rs` reads.
fn checkpoint_of(archive: &Connection, path: &Path) -> Result<Option<Checkpoint>> {
    Ok(archive
        .prepare_cached(
            "SELECT workspace, session_id, name, seq, parsed_bytes, head_hash, tail_hash, roles, turn \
             FROM archived_file WHERE path = ?1",
        )?
        .query_row(params![path_text(path)], |row| {
            Ok(Checkpoint {
                workspace: row.get(0)?,
                session_id: row.get(1)?,
                name: row.get(2)?,
                seq: row.get(3)?,
                parsed_bytes: row.get(4)?,
                head_hash: row.get(5)?,
                tail_hash: row.get(6)?,
                roles: row.get(7)?,
                turn: row.get(8)?,
            })
        })
        .optional()?)
}

/// The entry ids the archive holds for the file at `path`.
fn archived_entries(archive: &Connection, path: &Path) -> Result<HashSet<String>> {
    let mut statement =
        archive.prepare_cached("SELECT entry_id FROM session_messages WHERE session_file = ?1")?;
    let ids = statement
        .query_map(params![path_text(path)], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    Ok(ids)
}

/// Adds the rows of the file at `path` whose role the archive writes.
fn add(conn: &Connection, path: &Path, found: &[rows::Row], roles: &[String]) -> Result<()> {
    let file = path_text(path);
    let mut statement = conn.prepare_cached(
        "INSERT INTO unread_fts (text, session_file, session_id, entry_id, role, ts_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for row in found
        .iter()
        .filter(|row| roles.iter().any(|role| role.as_str() == &*row.role))
    {
        statement.execute(params![
            &row.text,
            &file,
            &row.session_id,
            &row.entry_id,
            &*row.role,
            row.ts_ms
        ])?;
    }
    Ok(())
}
