//! What the user typed into the chats of one project, each message with its label and the ask rows that hold
//! it: the rows `frank status --asks` shows of a chat. Read-only, beside `issue_lanes`; `asks` writes the labels
//! and the ask rows.

use std::collections::HashMap;

use frank_decision::tasks::{answer_words, is_harness_line, typed_text};
use rusqlite::{Connection, params};

use super::asks::{TYPED, is_ask_message};

/// One message the user typed into a chat.
#[derive(Debug, Clone)]
pub struct ChatAsk {
    /// The chat's session file, as the archive names it.
    pub file: String,
    /// The user's words, without the recall block in front of them.
    pub text: String,
    pub asked_ms: i64,
    /// The message's label: `ask`, `complaint` or another `ClassifyMessage` label; empty while it has none.
    pub label: String,
    /// Whether the message is one of the user's asks (`asks::is_ask_message`), from its label and its typed text.
    pub ask: bool,
    /// The ids of the `user_asks` rows that hold the message, lowest first.
    pub asks: Vec<i64>,
    /// Whether the message is answered: every one of those rows is `done`, the message is the newest one of each, and
    /// the reply that closed the row came after it. False when no row holds the message.
    pub answered: bool,
}

/// Each ask row's message ids, a row per message, and whether the ask row says the message is answered: the ask is done,
/// the message is its newest, and the reply that closed it was not sent before the message. A reply to an older message
/// can close a row that holds a newer one. `msg_ids` is a comma-joined list of `session_messages.id`.
const HELD: &str = "SELECT m.id, a.id, a.status IS 'done' \
     AND m.timestamp_ms = max(m.timestamp_ms) OVER (PARTITION BY a.id) AND coalesce(a.outcome_ms >= m.timestamp_ms, 1) \
     FROM user_asks a CROSS JOIN json_each('[' || a.msg_ids || ']') j CROSS JOIN session_messages m ON m.id = j.value \
     ORDER BY a.id";

/// Every message the user typed since `since_ms` into a chat whose session file is directly in `folder`, newest
/// first. `folder` is the absolute path of the project's session folder, with no slash at the end; the lanes'
/// transcripts are in folders under it and are left out. Lines Frank wrote and notes another project's chat sent
/// are left out too.
pub fn chat_asks(conn: &Connection, folder: &str, since_ms: i64) -> anyhow::Result<Vec<ChatAsk>> {
    let mut held: HashMap<i64, (Vec<i64>, bool)> = HashMap::new();
    let mut links = conn.prepare(HELD)?;
    for link in links.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, bool>(2)?))
    })? {
        let (message, ask, by_ask) = link?;
        let (ids, answered) = held.entry(message).or_insert((Vec::new(), true));
        ids.push(ask);
        *answered &= by_ask;
    }
    // `0` is the character after `/`, so the two bounds are the folder's paths on `session_messages_user_seq`.
    // The next term reads the path from that index too, so a lane's row is dropped before the table is read.
    let mut typed = conn.prepare(&format!(
        "SELECT id, session_file, text, timestamp_ms, coalesce(decision_label, '') FROM session_messages \
         WHERE role = 'user' AND session_file > ?1 || '/' AND session_file < ?1 || '0' \
         AND instr(substr(session_file, length(?1) + 2), '/') = 0 AND timestamp_ms >= ?2 AND {TYPED} \
         ORDER BY timestamp_ms DESC, id DESC"
    ))?;
    let mut asks = Vec::new();
    for row in typed.query_map(params![folder, since_ms], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, String>(4)?,
        ))
    })? {
        let (id, file, message, asked_ms, label) = row?;
        let Some((typed, words)) = chat_words(&message) else {
            continue;
        };
        let ask = is_ask_message(&label, typed);
        // A typed picker answer is the reply to the question it answers, so it is answered even with no `user_asks` row.
        let (ids, answered) = held.remove(&id).unwrap_or_else(|| (Vec::new(), answer_words(typed).is_some()));
        asks.push(ChatAsk {
            file,
            text: words,
            asked_ms,
            label,
            ask,
            asks: ids,
            answered,
        });
    }
    Ok(asks)
}

/// The typed text of the stored chat message `message`, and the user's words in it: of an answer to a question, the
/// custom input. `None` for a line Frank wrote or a note another project's chat sent.
pub(super) fn chat_words(message: &str) -> Option<(&str, String)> {
    let typed = typed_text(message);
    // A message that is only the recall block is a harness line too.
    if is_harness_line(message) || is_project_note(typed) {
        return None;
    }
    Some((typed, answer_words(typed).unwrap_or_else(|| typed.to_owned())))
}

/// Whether `text` is a note another project's chat sent to this one (`assets/profiles/project/tell-main.sh`): it
/// opens `(From the <project> project chat, not typed by the user`.
fn is_project_note(text: &str) -> bool {
    text.strip_prefix("(From the ")
        .and_then(|rest| rest.split_once(" project chat, not typed by the user"))
        .is_some_and(|(project, _)| !project.contains('\n'))
}
