//! The session search index shape: one row per searchable transcript entry, its FTS5 companion,
//! and one checkpoint per session file.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::metrics::rollup::{Walk, timed_write};

pub const SCHEMA_VERSION: i64 = 1;
/// Bumped when the text or the role a row carries, or the index's own layout, changes, so an index
/// an older build wrote is rebuilt.
pub const STRUCTURE_REVISION: i64 = 3;

/// `hit_fts` as both a fresh file and `externalize_hit_fts` declare it. External content: the text
/// lives in `hit` only, so a `hit_fts` row must be deleted while `hit` still holds its old text.
macro_rules! hit_fts_using {
    () => {
        "hit_fts USING fts5(text, content = 'hit', content_rowid = 'id', tokenize = 'trigram', \
         detail = none, columnsize = 0)"
    };
}

const HIT_FTS_SQL: &str = concat!("CREATE VIRTUAL TABLE ", hit_fts_using!());

const DDL: &str = concat!(
    r#"
CREATE TABLE IF NOT EXISTS hit (
  id INTEGER PRIMARY KEY,
  session_id TEXT NOT NULL,
  entry_id TEXT NOT NULL,
  session_path TEXT NOT NULL,
  session_dir TEXT NOT NULL,
  ts_ms INTEGER NOT NULL,
  role TEXT NOT NULL,
  text TEXT NOT NULL,
  UNIQUE (session_id, entry_id)
);
CREATE INDEX IF NOT EXISTS hit_dir ON hit (session_dir, ts_ms);
CREATE INDEX IF NOT EXISTS hit_path ON hit (session_path);

-- The trigram tokenizer matches a substring of three characters or more, so a longer query never
-- reads the rows themselves. No positions are stored: a substring match needs no phrase, and the
-- row the terms narrow to is checked against the text itself.
"#,
    "CREATE VIRTUAL TABLE IF NOT EXISTS ",
    hit_fts_using!(),
    ";",
    r#"
CREATE TABLE IF NOT EXISTS indexed_file (
  path TEXT PRIMARY KEY,
  session_dir TEXT NOT NULL,
  session_id TEXT NOT NULL,
  mtime_ms INTEGER NOT NULL,
  size INTEGER NOT NULL,
  indexed_at_ms INTEGER NOT NULL,
  parsed_bytes INTEGER NOT NULL DEFAULT 0,
  head_hash TEXT NOT NULL DEFAULT '',
  tail_hash TEXT NOT NULL DEFAULT '',
  seq INTEGER NOT NULL DEFAULT 0
);
"#
);

const META: &str = "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);";

/// Creates the tables, or drops and recreates them when the file was written by another schema or
/// structure revision.
pub fn apply(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(META)?;
    // A reader's open must not wait for the write lock: the version check is the whole condition.
    if current(conn)? {
        return Ok(());
    }
    drop_all(conn)?;
    conn.execute_batch(DDL)?;
    // An index written before the offset checkpoint gets its columns here; the DEFAULTs make an old
    // checkpoint read as offset 0, so its file is indexed from byte 0 once.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for (column, kind) in [
        ("parsed_bytes", "INTEGER NOT NULL DEFAULT 0"),
        ("head_hash", "TEXT NOT NULL DEFAULT ''"),
        ("tail_hash", "TEXT NOT NULL DEFAULT ''"),
        ("seq", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        let has_column: i64 = tx.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('indexed_file') WHERE name = ?1",
            params![column],
            |row| row.get(0),
        )?;
        if has_column == 0 {
            tx.execute(
                &format!("ALTER TABLE indexed_file ADD COLUMN {column} {kind}"),
                [],
            )?;
        }
    }
    tx.commit()?;
    set(conn, "schema_version", SCHEMA_VERSION)?;
    set(conn, "structure_revision", STRUCTURE_REVISION)?;
    Ok(())
}

fn current(conn: &Connection) -> anyhow::Result<bool> {
    Ok(read(conn, "schema_version")? == Some(SCHEMA_VERSION)
        && read(conn, "structure_revision")? == Some(STRUCTURE_REVISION))
}

fn read(conn: &Connection, key: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| row.get::<_, String>(0),
    )
    .map(|value| value.parse().ok())
    .or_else(|error| match error {
        rusqlite::Error::QueryReturnedNoRows => Ok(None),
        other => Err(other),
    })
}

fn set(conn: &Connection, key: &str, value: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value.to_string()],
    )?;
    Ok(())
}

/// Turns a `hit_fts` that stores its own copy of `hit.text` into the external content form, once.
/// The index data is the same for both, so nothing is tokenized again: the declaration is switched
/// and `hit_fts_content` is emptied at most `batch_rows` rows per write transaction (`walk.rows` adapts
/// the count to the lock hold), then dropped. A run
/// killed at any point is finished by the next one.
pub(crate) fn externalize_hit_fts(
    conn: &Connection,
    batch_rows: u64,
    walk: &mut Walk,
) -> anyhow::Result<()> {
    if !has_hit_fts_content(conn)? {
        return Ok(());
    }
    if hit_fts_is_contentful(conn)? {
        switch_hit_fts(conn, walk)?;
    }
    let batch = i64::try_from(batch_rows.max(1))?;
    loop {
        let rows = walk.rows.next(batch);
        let more = timed_write(conn, walk, || {
            if !has_hit_fts_content(conn)? {
                return Ok(false);
            }
            let deleted = conn
                .prepare_cached(
                    "DELETE FROM hit_fts_content WHERE id IN \
                     (SELECT id FROM hit_fts_content ORDER BY id LIMIT ?1)",
                )?
                .execute(params![rows])?;
            if deleted == 0 {
                conn.execute_batch("DROP TABLE hit_fts_content")?;
            }
            Ok(deleted > 0)
        })?;
        walk.rows.adapt(walk.last_hold, batch);
        if !more {
            return Ok(());
        }
    }
}

fn has_hit_fts_content(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'hit_fts_content'")?
        .exists([])
}

fn hit_fts_is_contentful(conn: &Connection) -> rusqlite::Result<bool> {
    let sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'hit_fts'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(sql.is_some_and(|sql| !sql.contains("content =")))
}

/// Rewrites the declaration of a contentful `hit_fts` in one transaction.
fn switch_hit_fts(conn: &Connection, walk: &mut Walk) -> anyhow::Result<()> {
    // An external content index reads `hit`, so rows where the stored copy differs are indexed
    // again first. They are found before the write lock, because this reads every row.
    let differing: Vec<i64> = conn
        .prepare(
            "SELECT h.id FROM hit h LEFT JOIN hit_fts_content c ON c.id = h.id \
             WHERE c.id IS NULL OR c.c0 IS NOT h.text \
             UNION ALL \
             SELECT c.id FROM hit_fts_content c \
             WHERE NOT EXISTS (SELECT 1 FROM hit h WHERE h.id = c.id)",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let switched = timed_write(conn, walk, || {
        if !hit_fts_is_contentful(conn)? {
            return Ok(());
        }
        for id in &differing {
            conn.prepare_cached("DELETE FROM hit_fts WHERE rowid = ?1")?
                .execute(params![id])?;
            conn.prepare_cached(
                "INSERT INTO hit_fts (rowid, text) SELECT id, text FROM hit WHERE id = ?1",
            )?
            .execute(params![id])?;
        }
        let version: i64 = conn.query_row("PRAGMA schema_version", [], |row| row.get(0))?;
        conn.execute_batch("PRAGMA writable_schema = ON")?;
        conn.execute(
            "UPDATE sqlite_schema SET sql = ?1 WHERE type = 'table' AND name = 'hit_fts'",
            params![HIT_FTS_SQL],
        )?;
        conn.execute_batch(&format!("PRAGMA schema_version = {}", version + 1))?;
        Ok(())
    });
    // Turns `writable_schema` off and reloads the schema, after a failure too.
    let reset = conn.execute_batch("PRAGMA writable_schema = RESET");
    switched?;
    reset?;
    Ok(())
}

/// Empties the index so the next catch-up writes every file again.
pub fn drop_all(conn: &Connection) -> anyhow::Result<()> {
    // An external content `hit_fts` leaves a half-drained `hit_fts_content` behind.
    conn.execute_batch(
        "DROP TABLE IF EXISTS hit_fts; DROP TABLE IF EXISTS hit_fts_content; \
         DROP TABLE IF EXISTS hit; DROP TABLE IF EXISTS indexed_file;",
    )?;
    Ok(())
}
