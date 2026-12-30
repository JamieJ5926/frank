//! Re-keys the rows a symlinked alias of the agent directory wrote. A walk that ran through the
//! alias keyed its rows by the alias path, so the same file reads as two sessions. Each run finds
//! the alias roots by canonicalizing the ancestors of the stored paths, and moves those rows to the
//! canonical path (`hit`, `archived_file` and `session_messages` rows). A row whose canonical twin already exists is merged into that twin instead.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use crate::session_archive::asks;

/// How many rows one call moved to the canonical path and how many it merged into a twin.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rekey {
    pub moved: usize,
    pub merged: usize,
}

/// The run's note for one re-key, so the moved and merged counts print with the run's other notes.
pub fn note(what: &str, rekey: &Rekey) -> String {
    format!(
        "{what}: re-keyed {} row(s) from an alias of the agent dir; merged {} into a canonical row",
        rekey.moved, rekey.merged
    )
}

/// The canonical agent directory, or `None` when it does not exist, so there is nothing to compare.
fn canonical_agent(agent_dir: &Path) -> Option<PathBuf> {
    agent_dir.canonicalize().ok()
}

/// The distinct alias roots among `paths`: each ancestor that is not the canonical directory itself
/// but resolves to it.
fn alias_roots(paths: &[String], canonical: &Path) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut roots = Vec::new();
    for path in paths {
        for ancestor in Path::new(path).ancestors().skip(1) {
            if ancestor == canonical || !seen.insert(ancestor.to_path_buf()) {
                continue;
            }
            if ancestor.canonicalize().ok().as_deref() == Some(canonical) {
                roots.push(ancestor.to_string_lossy().into_owned());
            }
        }
    }
    roots
}

fn distinct(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<String>> {
    conn.prepare(sql)?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect()
}

/// Re-keys the `hit` rows under each alias root. The FTS companion is keyed by the row id, which a
/// move keeps, so only the rows merged away lose their FTS row.
pub fn rekey_hit(conn: &Connection, agent_dir: &Path) -> rusqlite::Result<Rekey> {
    let Some(canonical) = canonical_agent(agent_dir) else {
        return Ok(Rekey::default());
    };
    let dirs = distinct(conn, "SELECT DISTINCT session_dir FROM hit")?;
    let new = canonical.to_string_lossy().into_owned();
    let mut total = Rekey::default();
    for old in alias_roots(&dirs, &canonical) {
        // A row under the alias whose (session_id, entry_id) a row outside it already holds.
        const UNDER: &str = "substr(h.session_path, 1, length(?1) + 1) = ?1 || '/'";
        const TWIN: &str = "EXISTS (SELECT 1 FROM hit c WHERE c.session_id = h.session_id \
             AND c.entry_id = h.entry_id AND NOT (substr(c.session_path, 1, length(?1) + 1) = ?1 || '/'))";
        let merge = format!("{UNDER} AND {TWIN}");
        // One transaction per alias root: a kill between the two deletes would leave a `hit` row with
        // no index entry, and a later delete of it would corrupt the external content index.
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let merged: usize = tx.query_row(
            &format!("SELECT count(*) FROM hit h WHERE {merge}"),
            params![old],
            |row| row.get::<_, i64>(0),
        )? as usize;
        tx.execute(
            &format!("DELETE FROM hit_fts WHERE rowid IN (SELECT h.id FROM hit h WHERE {merge})"),
            params![old],
        )?;
        tx.execute(
            &format!("DELETE FROM hit WHERE id IN (SELECT h.id FROM hit h WHERE {merge})"),
            params![old],
        )?;
        let moved = tx.execute(
            &format!(
                "UPDATE hit SET session_path = ?2 || substr(session_path, length(?1) + 1), \
                 session_dir = CASE WHEN session_dir = ?1 OR substr(session_dir, 1, length(?1) + 1) = ?1 || '/' \
                 THEN ?2 || substr(session_dir, length(?1) + 1) ELSE session_dir END \
                 WHERE substr(session_path, 1, length(?1) + 1) = ?1 || '/'"
            ),
            params![old, new],
        )?;
        tx.commit()?;
        total.merged += merged;
        total.moved += moved;
    }
    Ok(total)
}

/// Re-keys the `archived_file` rows under each alias root. A row whose canonical path is already
/// archived is deleted, since the canonical row holds the file.
pub fn rekey_archived(conn: &Connection, agent_dir: &Path) -> rusqlite::Result<Rekey> {
    let Some(canonical) = canonical_agent(agent_dir) else {
        return Ok(Rekey::default());
    };
    let paths = distinct(conn, "SELECT path FROM archived_file")?;
    let new = canonical.to_string_lossy().into_owned();
    let mut total = Rekey::default();
    for old in alias_roots(&paths, &canonical) {
        const UNDER: &str = "substr(archived_file.path, 1, length(?1) + 1) = ?1 || '/'";
        const TWIN: &str = "EXISTS (SELECT 1 FROM archived_file c WHERE c.path = ?2 || \
             substr(archived_file.path, length(?1) + 1))";
        let merged = conn.execute(
            &format!("DELETE FROM archived_file WHERE {UNDER} AND {TWIN}"),
            params![old, new],
        )?;
        let moved = conn.execute(
            &format!(
                "UPDATE archived_file SET path = ?2 || substr(path, length(?1) + 1) WHERE {UNDER}"
            ),
            params![old, new],
        )?;
        total.merged += merged;
        total.moved += moved;
    }
    Ok(total)
}

/// Re-keys the `session_messages` rows under each alias root. A row whose canonical twin (same
/// `session_file` suffix and `entry_id`) exists is deleted, after its asks name the twin instead; the
/// FTS triggers keep the index in step.
pub fn rekey_messages(conn: &Connection, agent_dir: &Path) -> anyhow::Result<Rekey> {
    let Some(canonical) = canonical_agent(agent_dir) else {
        return Ok(Rekey::default());
    };
    let files = distinct(conn, "SELECT DISTINCT session_file FROM session_messages")?;
    let new = canonical.to_string_lossy().into_owned();
    let mut total = Rekey::default();
    for old in alias_roots(&files, &canonical) {
        // One transaction per alias root. A label that commits before it is seen by the twin scan and
        // its ask moves; one that waits for it fails its identity guard once the alias row is gone.
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        const UNDER: &str = "substr(session_messages.session_file, 1, length(?1) + 1) = ?1 || '/'";
        const TWIN: &str = "EXISTS (SELECT 1 FROM session_messages c WHERE c.session_file = ?2 || \
             substr(session_messages.session_file, length(?1) + 1) \
             AND c.entry_id = session_messages.entry_id)";
        let twins: Vec<(i64, i64)> = tx
            .prepare(&format!(
                "SELECT session_messages.id, (SELECT MIN(c.id) FROM session_messages c WHERE c.session_file = ?2 || \
                 substr(session_messages.session_file, length(?1) + 1) AND c.entry_id = session_messages.entry_id) \
                 FROM session_messages WHERE {UNDER} AND {TWIN}"
            ))?
            .query_map(params![old, new], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (alias, twin) in twins {
            asks::move_links(&tx, alias, twin)?;
        }
        let merged = tx.execute(
            &format!("DELETE FROM session_messages WHERE {UNDER} AND {TWIN}"),
            params![old, new],
        )?;
        let moved = tx.execute(
            &format!(
                "UPDATE session_messages SET session_file = ?2 || substr(session_file, length(?1) + 1) \
                 WHERE {UNDER}"
            ),
            params![old, new],
        )?;
        tx.commit()?;
        total.merged += merged;
        total.moved += moved;
    }
    Ok(total)
}
