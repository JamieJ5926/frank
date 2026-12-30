//! The redaction of one archived message: its `session_messages` row read, its text rewritten and a
//! tombstone kept, and the counts of the other archive tables that hold the same text. `frank sessions redact` drives
//! these; the session file line is rewritten by `frank_session`.

use super::relay_links;
use anyhow::bail;
use rusqlite::{
    Connection, OptionalExtension, Statement, Transaction, TransactionBehavior, params,
    params_from_iter,
};
use sha2::{Digest, Sha256};

/// The text a redacted message is left with.
pub const MARKER: &str = "[removed at the user's request: contained a password]";

/// The fixed start and end of [`MARKER`]. A row redacted under an earlier wording of the marker keeps
/// the same start and end, so it is still a redacted row.
const MARKER_PREFIX: &str = "[removed at ";
const MARKER_SUFFIX: &str = "'s request: contained a password]";

pub(super) fn is_marked(text: &str) -> bool {
    text.starts_with(MARKER_PREFIX) && text.ends_with(MARKER_SUFFIX)
}

/// Cold files are sealed and keep the old text, so the hot archive remembers which messages were
/// redacted. `text_sha256` is NULL for one redacted before this table existed; where set, it also
/// catches the same text archived under another key (a fork or a moved file).
const REDACTED_DDL: &str = "CREATE TABLE IF NOT EXISTS redacted_message (
  session_file TEXT NOT NULL,
  entry_id TEXT NOT NULL,
  text_sha256 TEXT,
  PRIMARY KEY (session_file, entry_id)
);
CREATE INDEX IF NOT EXISTS redacted_message_text ON redacted_message (text_sha256);";

/// One `session_messages` row a redaction reads.
pub struct MessageRow {
    pub id: i64,
    pub session_file: String,
    pub entry_id: String,
    pub text: String,
}

/// The `(table, column)` pairs that can hold a copy of a message's text. The names are fixed here and
/// are the only ones the SQL below is built from.
const TEXT_COLUMNS: [(&str, &str); 9] = [
    ("session_messages", "text"),
    ("session_messages_dropped", "text"),
    ("user_asks", "text"),
    ("doc", "text"),
    ("review_briefs", "text"),
    ("review_findings", "body"),
    ("lane_runs", "report"),
    ("decision_calls", "question"),
    ("decision_calls", "excerpt"),
];

/// The row `id` of `session_messages`, or `None` when no row has that id.
pub fn message_row(conn: &Connection, id: i64) -> anyhow::Result<Option<MessageRow>> {
    let row = conn
        .query_row(
            "SELECT id, session_file, entry_id, text FROM session_messages WHERE id = ?1",
            params![id],
            |row| {
                Ok(MessageRow {
                    id: row.get(0)?,
                    session_file: row.get(1)?,
                    entry_id: row.get(2)?,
                    text: row.get(3)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// Replaces the text of `session_messages` row `id` with [`MARKER`] and records its tombstone in the
/// same transaction. The `_au` trigger keeps the FTS index in step.
pub fn redact_row(conn: &Connection, id: i64) -> anyhow::Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute_batch(REDACTED_DDL)?;
    let Some(row) = message_row(&tx, id)? else {
        bail!("session_messages row {id}: no such row");
    };
    let hash = (!is_marked(&row.text)).then(|| text_hash(&row.text));
    tx.execute(
        "INSERT INTO redacted_message (session_file, entry_id, text_sha256) VALUES (?1, ?2, ?3)
         ON CONFLICT(session_file, entry_id)
         DO UPDATE SET text_sha256 = coalesce(excluded.text_sha256, text_sha256)",
        params![row.session_file, row.entry_id, hash],
    )?;
    tx.execute(
        "UPDATE session_messages SET text = ?2 WHERE id = ?1",
        params![id, MARKER],
    )?;
    // `relay_word_link` holds one row per relayed message; drop it when this row is the relay. A typed row's links
    // stay: a relay that also quotes another typed message keeps its only row.
    tx.execute_batch(relay_links::RELAY_LINK_DDL)?;
    tx.execute("DELETE FROM relay_word_link WHERE relay_id = ?1", params![id])?;
    tx.commit()?;
    Ok(())
}

/// Records a tombstone for every row that already holds a removal marker: a later rewind can move such a
/// row out of `session_messages`, after which nothing else would hide its cold copy. The rows come from the FTS index, not a
/// table scan.
pub(super) fn remember_marked_rows(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(REDACTED_DDL)?;
    let phrase = format!("\"{}\"", MARKER_SUFFIX.replace('"', "\"\""));
    conn.execute(
        "INSERT OR IGNORE INTO redacted_message (session_file, entry_id, text_sha256)
         SELECT session_file, entry_id, NULL FROM session_messages
         WHERE id IN (SELECT rowid FROM session_messages_fts WHERE session_messages_fts MATCH ?1)
           AND text LIKE ?2 AND text LIKE ?3",
        params![phrase, format!("{MARKER_PREFIX}%"), format!("%{MARKER_SUFFIX}")],
    )?;
    Ok(())
}

/// The tombstone lookup of one search. An archive opened read-only may have no tombstone table, and
/// then nothing in it was redacted.
pub(super) struct Tombstones<'conn> {
    lookup: Option<Statement<'conn>>,
}

impl<'conn> Tombstones<'conn> {
    pub(super) fn open(conn: &'conn Connection) -> anyhow::Result<Self> {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'redacted_message')",
            [],
            |row| row.get(0),
        )?;
        let lookup = exists
            .then(|| {
                conn.prepare(
                    "SELECT EXISTS(SELECT 1 FROM redacted_message WHERE session_file = ?1 AND entry_id = ?2)
                       OR EXISTS(SELECT 1 FROM redacted_message WHERE text_sha256 = ?3)",
                )
            })
            .transpose()?;
        Ok(Self { lookup })
    }

    /// Whether a tombstone names this message's key or its text.
    pub(super) fn is_redacted(
        &mut self,
        session_file: &str,
        entry_id: &str,
        text: &str,
    ) -> anyhow::Result<bool> {
        let Some(lookup) = self.lookup.as_mut() else {
            return Ok(false);
        };
        let hash = text_hash(text);
        Ok(lookup.query_row(params![session_file, entry_id, hash], |row| row.get(0))?)
    }
}

fn text_hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// For each `(table, column)` of `TEXT_COLUMNS`, how many rows hold one of `texts`, as
/// `(table, column, count)`; a pair with no such row is left out, and so is a table the archive does
/// not have (`session_messages_dropped` appears with its first dropped row).
pub fn same_text_counts(
    conn: &Connection,
    texts: &[&str],
) -> anyhow::Result<Vec<(String, &'static str, i64)>> {
    let marks = vec!["?"; texts.len()].join(",");
    let mut counts = Vec::new();
    for (table, column) in TEXT_COLUMNS {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            params![table],
            |row| row.get(0),
        )?;
        if !exists {
            continue;
        }
        let count: i64 = conn.query_row(
            &format!("SELECT count(*) FROM {table} WHERE {column} IN ({marks})"),
            params_from_iter(texts),
            |row| row.get(0),
        )?;
        if count > 0 {
            counts.push((table.to_owned(), column, count));
        }
    }
    Ok(counts)
}
