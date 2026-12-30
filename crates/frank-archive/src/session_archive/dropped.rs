//! What happens to the rows of entries a transcript no longer holds. An archive row is never destroyed
//! because a transcript got shorter or changed: it moves to `session_messages_dropped`, which no search
//! reads.

use std::collections::HashSet;

use rusqlite::{Transaction, params};

use crate::session_search::rows;

/// Every `session_messages` column, under the old row's id as `message_id`. `ask_ids` is a comma list of
/// the `user_asks` rows that named the message, NULL when none did.
const DDL: &str = "CREATE TABLE IF NOT EXISTS session_messages_dropped (
  id INTEGER PRIMARY KEY, message_id INTEGER NOT NULL, workspace TEXT NOT NULL, session_file TEXT NOT NULL,
  seq INTEGER NOT NULL, timestamp_ms INTEGER NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL, model TEXT,
  source TEXT NOT NULL, entry_id TEXT NOT NULL, lane TEXT, seat TEXT, tool TEXT, command TEXT,
  decision_label TEXT, provenance TEXT, pre_reply_checked INTEGER NOT NULL,
  dropped_at_ms INTEGER NOT NULL, ask_ids TEXT);";

/// Moves the message rows of `file` whose entry is not in `found`, the file's whole read, to
/// `session_messages_dropped`. A rewind by a Frank from before `/rewind undo` rewrote the file without the turns it dropped, and their rows
/// would otherwise answer a search for a message the user took back. Tool rows (`tool:` entry ids) belong
/// to the tool walk and stay.
pub(super) fn drop_rows_not_in(
    tx: &Transaction<'_>,
    file: &str,
    found: &[rows::Row],
    now_ms: i64,
) -> rusqlite::Result<()> {
    let kept: HashSet<&str> = found.iter().map(|row| row.entry_id.as_str()).collect();
    let held: Vec<(i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, entry_id FROM session_messages WHERE session_file = ?1 AND entry_id NOT LIKE 'tool:%'",
        )?;
        let matched = stmt.query_map(params![file], |row| Ok((row.get(0)?, row.get(1)?)))?;
        matched.collect::<rusqlite::Result<_>>()?
    };
    let gone: Vec<i64> = held
        .into_iter()
        .filter(|(_, entry_id)| !kept.contains(entry_id.as_str()))
        .map(|(id, _)| id)
        .collect();
    if gone.is_empty() {
        return Ok(());
    }
    tx.execute_batch(DDL)?;
    for id in gone {
        // The copy reads `ask_ids` before `forget_message_id` strips the id from the asks.
        tx.execute(
            "INSERT INTO session_messages_dropped \
             (message_id, workspace, session_file, seq, timestamp_ms, role, text, model, source, entry_id, \
             lane, seat, tool, command, decision_label, provenance, pre_reply_checked, dropped_at_ms, ask_ids) \
             SELECT id, workspace, session_file, seq, timestamp_ms, role, text, model, source, entry_id, \
             lane, seat, tool, command, decision_label, provenance, pre_reply_checked, ?2, \
             (SELECT group_concat(id) FROM user_asks WHERE instr(',' || msg_ids || ',', ',' || ?1 || ',') > 0) \
             FROM session_messages WHERE id = ?1",
            params![id, now_ms],
        )?;
        tx.execute("DELETE FROM session_messages WHERE id = ?1", params![id])?;
        forget_message_id(tx, id)?;
    }
    Ok(())
}

/// Removes the message `id`, gone from `session_messages`, from every ask that names it. The id is free
/// for the archive to reuse, so a left-behind pointer would later name an unrelated message. `msg_ids` is
/// a bracketless comma list.
fn forget_message_id(tx: &Transaction<'_>, id: i64) -> rusqlite::Result<()> {
    let holders: Vec<(i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, msg_ids FROM user_asks WHERE instr(',' || msg_ids || ',', ',' || ?1 || ',') > 0",
        )?;
        let matched = stmt.query_map(params![id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        matched.collect::<rusqlite::Result<_>>()?
    };
    let id = id.to_string();
    for (ask, msg_ids) in holders {
        let remaining: Vec<&str> = msg_ids.split(',').filter(|part| *part != id).collect();
        tx.execute(
            "UPDATE user_asks SET msg_ids = ?1, mentions = ?2 WHERE id = ?3",
            params![remaining.join(","), remaining.len() as i64, ask],
        )?;
    }
    Ok(())
}
