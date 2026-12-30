//! Which relayed messages quote words a typed message before them had, found when the archive takes them in, so
//! `frank status --asks` reads a small table and not the text of every message sent to a lane. A relayed message
//! (`provenance` injected) is one sent to a lane after its file's first user message, which is the kickoff.
//! `issue_lanes::word_lanes` reads the table and joins the rows to `session_messages` for their current text, file
//! and time. The table holds no message text: only the ids of the relayed row and the typed rows it repeats, so a
//! redaction of either row leaves no copy of the words here.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Instant;

use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use super::asks::TYPED;
use super::chat_asks::chat_words;
use super::commit_then_leave_gap;
use super::issue_lanes::{WORD_LINK_MIN, quoted_spans};

/// One row per relayed message and typed message it repeats. `relay_entry` and `typed_entry` are the
/// `session_messages.entry_id` of those rows, so an id the archive later reuses for another message is not the row
/// that was linked. `relay_word_fill.done` is the highest `relay_id` the fill has looked at. The names are new: an
/// older build writes its own tables under the old names, which nothing here reads.
pub(super) const RELAY_LINK_DDL: &str = "CREATE TABLE IF NOT EXISTS relay_word_link (
  relay_id INTEGER NOT NULL, relay_entry TEXT NOT NULL, typed_id INTEGER NOT NULL, typed_entry TEXT NOT NULL,
  PRIMARY KEY (relay_id, typed_id));
CREATE INDEX IF NOT EXISTS relay_word_link_typed ON relay_word_link(typed_id);
CREATE TABLE IF NOT EXISTS relay_word_fill (
  id INTEGER PRIMARY KEY CHECK (id = 1), done INTEGER NOT NULL);";

/// The most quoting relays one write transaction covers; the first fill of an old archive takes several.
const RELAYS_PER_WRITE: usize = 10_000;

/// The bytes of a quote that find the places it can start in a typed message. A quote has `WORD_LINK_MIN` characters
/// or more, so at least as many bytes.
type Head = [u8; WORD_LINK_MIN];

/// One relayed message with a quote long enough to link.
struct Relay {
    id: i64,
    entry: String,
    sent_ms: i64,
    text: String,
}

/// One message the user typed into a chat, as `chat_asks` words it.
struct Typed {
    id: i64,
    entry: String,
    asked_ms: i64,
    words: String,
}

/// Drops the tables earlier builds wrote (the quotes themselves, or typed-ask ids filled before the program prompts
/// were left out). Nothing reads them now. An older build still running may create them again; the next pass drops
/// them again. Only the archive pass calls this, under its judge lock, so no shared open waits on the drop.
fn drop_old_tables(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("DROP TABLE IF EXISTS relay_link; DROP TABLE IF EXISTS relay_fill;")
}

/// Fills `relay_word_link` for every message the archive took in since the last fill. A message sent at or after
/// `started_ms`, when this archive pass began, waits for the next pass: the pass may have read its chat before the
/// message it quotes was typed. Every message in the archive counts, not only those since `decision.askSince`:
/// `frank status --asks` lists chat asks from the milestone's own start date, which can be earlier. Reads run
/// outside any transaction and each write is short.
pub(super) fn fill(conn: &Connection, started_ms: i64) -> anyhow::Result<()> {
    drop_old_tables(conn)?;
    let mut done: i64 = conn.query_row(
        "SELECT coalesce((SELECT done FROM relay_word_fill WHERE id = 1), 0)",
        [],
        |row| row.get(0),
    )?;
    let top: i64 = conn.query_row(
        "SELECT coalesce((SELECT min(+id) - 1 FROM session_messages WHERE timestamp_ms >= ?1),
         (SELECT max(id) FROM session_messages), 0)",
        params![started_ms],
        |row| row.get(0),
    )?;
    let mut typed: Option<Vec<Typed>> = None;
    while done < top {
        let batch = relays(conn, done, top)?;
        let upto = match batch.last() {
            Some(last) if batch.len() == RELAYS_PER_WRITE => last.id,
            _ => top,
        };
        let found = if batch.is_empty() {
            Vec::new()
        } else {
            if typed.is_none() {
                typed = Some(typed_messages(conn)?);
            }
            links(&batch, typed.as_deref().unwrap_or_default())?
        };
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let locked = Instant::now();
        {
            let mut insert = tx.prepare(
                "INSERT OR IGNORE INTO relay_word_link (relay_id, relay_entry, typed_id, typed_entry)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (relay, sources) in found {
                for source in sources {
                    insert.execute(params![relay.id, relay.entry, source.id, source.entry])?;
                }
            }
        }
        tx.execute(
            "INSERT INTO relay_word_fill (id, done) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET done = excluded.done",
            params![upto],
        )?;
        commit_then_leave_gap(tx, locked)?;
        done = upto;
    }
    Ok(())
}

/// The relayed messages after `done` up to `top` that have a quote, lowest id first, at most `RELAYS_PER_WRITE`.
/// `NOT INDEXED` keeps the walk on the row ids, so it reads only what is new.
fn relays(conn: &Connection, done: i64, top: i64) -> anyhow::Result<Vec<Relay>> {
    let mut statement = conn.prepare(
        r#"SELECT sm.id, sm.entry_id, sm.timestamp_ms, sm.text FROM session_messages sm NOT INDEXED
        WHERE sm.id > ?1 AND sm.id <= ?2 AND sm.role = 'user' AND sm.provenance = 'injected' AND sm.lane IS NOT NULL
        AND (instr(sm.text, '"') > 0 OR instr(sm.text, '`') > 0 OR instr(sm.text, char(8220)) > 0)
        AND sm.seq > (SELECT MIN(p.seq) FROM session_messages p
          WHERE p.session_file = sm.session_file AND p.role = 'user')
        ORDER BY sm.id LIMIT ?3"#,
    )?;
    let limit = i64::try_from(RELAYS_PER_WRITE)?;
    let rows = statement.query_map(params![done, top, limit], |row| {
        Ok(Relay {
            id: row.get(0)?,
            entry: row.get(1)?,
            sent_ms: row.get(2)?,
            text: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Every message the user typed into a chat.
fn typed_messages(conn: &Connection) -> anyhow::Result<Vec<Typed>> {
    let mut statement = conn.prepare(&format!(
        "SELECT id, text, entry_id, timestamp_ms FROM session_messages WHERE role = 'user' AND {TYPED}"
    ))?;
    let mut typed = Vec::new();
    for row in statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })? {
        let (id, message, entry, asked_ms) = row?;
        if let Some((_, words)) = chat_words(&message) {
            typed.push(Typed { id, entry, asked_ms, words });
        }
    }
    Ok(typed)
}

/// The places in `texts` that contain each of `spans`, lowest first; a span no text contains has no entry. Each span
/// has `WORD_LINK_MIN` characters or more. One walk over the texts finds them all: at each byte only the spans that
/// start with the bytes there are compared.
pub(super) fn holders<'a, 'b>(
    spans: impl Iterator<Item = &'a str>,
    texts: impl Iterator<Item = &'b str>,
) -> HashMap<&'a str, Vec<usize>> {
    let mut heads: HashMap<Head, Vec<&str>> = HashMap::new();
    let mut seen = HashSet::new();
    for span in spans {
        if seen.insert(span)
            && let Some(head) = span.as_bytes().first_chunk::<WORD_LINK_MIN>()
        {
            heads.entry(*head).or_default().push(span);
        }
    }
    let mut holders: HashMap<&str, Vec<usize>> = HashMap::new();
    if heads.is_empty() {
        return holders;
    }
    for (at, text) in texts.enumerate() {
        let mut rest = text.as_bytes();
        while let Some(head) = rest.first_chunk::<WORD_LINK_MIN>() {
            for &span in heads.get(head).into_iter().flatten() {
                if rest.starts_with(span.as_bytes()) {
                    let held = holders.entry(span).or_default();
                    if held.last() != Some(&at) {
                        held.push(at);
                    }
                }
            }
            rest = &rest[1..];
        }
    }
    holders
}

/// For each relay, the typed messages that had one of the relay's quotes before it was sent. A relay with none is
/// left out.
fn links<'a>(relays: &'a [Relay], typed: &'a [Typed]) -> anyhow::Result<Vec<(&'a Relay, Vec<&'a Typed>)>> {
    let spans: Vec<BTreeSet<&str>> = relays
        .iter()
        .map(|relay| {
            quoted_spans(&relay.text).into_iter().filter(|span| span.chars().count() >= WORD_LINK_MIN).collect()
        })
        .collect();
    let held = holders(spans.iter().flatten().copied(), typed.iter().map(|message| message.words.as_str()));
    let mut links: Vec<(&Relay, Vec<&Typed>)> = Vec::new();
    for (relay, spans) in relays.iter().zip(&spans) {
        let mut sources: Vec<&Typed> = Vec::new();
        for span in spans {
            let Some(places) = held.get(span) else {
                continue;
            };
            for &at in places {
                if typed[at].asked_ms < relay.sent_ms && !sources.iter().any(|source| source.id == typed[at].id) {
                    sources.push(&typed[at]);
                }
            }
        }
        if !sources.is_empty() {
            links.push((relay, sources));
        }
    }
    Ok(links)
}
