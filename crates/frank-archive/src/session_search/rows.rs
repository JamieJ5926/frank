//! The searchable text of one session file, one row per entry.
//!
//! Thinking blocks are left out, as the transcript search always has, and an entry whose text is
//! blank yields no row.

use std::borrow::{Borrow, Cow};
use std::collections::HashMap;

use anyhow::Result;
use frank_decision::tasks::{PRE_REPLY_LEAD, SESSION_HISTORY_CLOSE, SESSION_HISTORY_OPEN};
use frank_types::{AssistantContent, Message, UserContent};
use serde_json::Value;

use frank_session::session::SessionManager;
use frank_session::session::entries::SessionEntry;
use frank_session::session::store::{millis_from_iso8601, user_message_text};

/// One searchable entry of one session file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub session_id: String,
    pub entry_id: String,
    /// Index of the entry in `manager.entries()`, which stays put as the file grows.
    pub seq: usize,
    pub ts_ms: i64,
    /// A typed user message is `user`; a Custom message is `custom:<customType>`.
    pub role: Cow<'static, str>,
    pub text: String,
    /// The model that wrote an assistant reply.
    pub model: Option<String>,
    /// The `pre-reply` entry whose line was taken out of `text`. Set only on a typed user message the
    /// pre-reply step wrote the line above, so `text` reads as the user's words.
    pub provenance: Option<String>,
    /// Whether the pre-reply step's line was looked for on this typed user message and the look settled:
    /// the parent chain reached an entry the batch holds, or it needed one outside the batch and the text holds no
    /// pre-reply line. False on every other row, and on a typed user message whose text holds a line and whose
    /// chain needed an entry outside the batch.
    pub pre_reply_checked: bool,
}

/// Every searchable entry of the file `manager` read, in file order.
pub fn session_rows(manager: &SessionManager) -> Result<Vec<Row>> {
    rows_from(
        &manager.header().id,
        manager.entries()?.as_slice(),
        0,
        manager.header().child_composition.is_some(),
    )
}

/// The rows of `entries`, which hold the file's entries from position `first_seq` on: each row's
/// `seq` is its index in the whole file, so a caller that parsed only the appended lines gets the
/// same numbers a full read gives. `child` is whether the file's header carries a `child_composition`:
/// a child file's typed-looking user rows are labelled `injected`, not `typed`. The entries are
/// taken to start a file or a turn, so the turn source before them is `unknown`.
pub fn rows_from<E: Borrow<SessionEntry>>(
    session_id: &str,
    entries: &[E],
    first_seq: usize,
    child: bool,
) -> Result<Vec<Row>> {
    Ok(rows_after_turn(session_id, entries, first_seq, child, "unknown")?.0)
}

/// `rows_from` for entries that continue a turn begun before them: `turn` is that turn's source, the
/// label of its trigger row, which the caller keeps for the file (`archived_file.turn`). Returns the rows
/// and the turn source the entries end in: the label of their last trigger, or `turn` when they hold none.
pub fn rows_after_turn<E: Borrow<SessionEntry>>(
    session_id: &str,
    entries: &[E],
    first_seq: usize,
    child: bool,
    turn: &str,
) -> Result<(Vec<Row>, String)> {
    let by_id = entry_index(entries);
    let mut rows = Vec::new();
    // The turn source of the last trigger row; assistant/tool rows inherit it until the next
    // trigger, so a usage row on an assistant entry attributes to that trigger.
    let mut source = turn.to_owned();
    for (index, entry) in entries.iter().enumerate() {
        let seq = first_seq + index;
        let entry: &SessionEntry = entry.borrow();
        let (entry_id, timestamp, role, text) = match entry {
            SessionEntry::Message(message) => {
                let (role, text) = message_text(&message.message);
                (message.id.as_str(), message.timestamp.as_str(), role, text)
            }
            SessionEntry::BashExecution(bash) => (
                bash.id.as_str(),
                bash.timestamp.as_str(),
                Cow::Borrowed("bash"),
                format!("{}\n{}", bash.run.command, bash.run.output),
            ),
            SessionEntry::Compaction(compaction) => (
                compaction.id.as_str(),
                compaction.timestamp.as_str(),
                Cow::Borrowed("summary"),
                compaction.summary.clone(),
            ),
            SessionEntry::BranchSummary(summary) => (
                summary.id.as_str(),
                summary.timestamp.as_str(),
                Cow::Borrowed("summary"),
                summary.summary.clone(),
            ),
            _ => continue,
        };
        let (mut provenance, text, pre_reply_checked) = match entry {
            SessionEntry::Message(message) if matches!(message.message, Message::User(_)) => {
                split_pre_reply(&by_id, entry, text)
            }
            _ => (None, text, false),
        };
        // Label the trigger that starts this turn. A typed user row keeps its pre-reply entry id
        // in provenance (asks.rs reads `provenance.is_some()` as checked), so a plain typed row
        // is labelled `typed` only when no pre-reply id was found; mail text reads `mail`. In a
        // child file a user row was injected by the parent, so it reads `injected`.
        let trigger = match entry {
            SessionEntry::Message(m) => match &m.message {
                Message::Custom(c) => Some(trigger_label(Some(c.custom_type.as_str()), &text, child)),
                Message::User(_) => Some(trigger_label(None, &text, child)),
                _ => None,
            },
            _ => None,
        };
        if let Some(label) = trigger {
            source = label.to_owned();
            if provenance.is_none() {
                provenance = Some(source.clone());
            }
        } else if provenance.is_none() {
            provenance = Some(source.clone());
        }
        if text.trim().is_empty() {
            continue;
        }
        let model = match entry {
            SessionEntry::Message(message) => match &message.message {
                Message::Assistant(reply) => Some(reply.model.clone()),
                _ => None,
            },
            _ => None,
        };
        rows.push(Row {
            session_id: session_id.to_owned(),
            entry_id: entry_id.to_owned(),
            seq,
            ts_ms: i64::try_from(millis_from_iso8601(timestamp)).unwrap_or(0),
            role,
            text,
            model,
            provenance,
            pre_reply_checked,
        });
    }
    Ok((rows, source))
}

/// The turn label a trigger row starts: `mail` for text holding `<mail-pointers>`, else the custom type
/// of a Custom message, else `injected` in a child file and `typed` for any other user message. `text`
/// is the row's text as stored, with any pre-reply line already taken out.
pub fn trigger_label<'a>(custom_type: Option<&'a str>, text: &str, child: bool) -> &'a str {
    if text.contains("<mail-pointers>") {
        "mail"
    } else if let Some(custom_type) = custom_type {
        custom_type
    } else if child {
        "injected"
    } else {
        "typed"
    }
}

/// The role and searchable text of `message`. A Custom message gets its own role, so no reader
/// takes it for a typed message.
fn message_text(message: &Message) -> (Cow<'static, str>, String) {
    match message {
        Message::System(system) => (Cow::Borrowed("system"), system.content.clone()),
        Message::User(user) => (Cow::Borrowed("user"), user_message_text(&user.content)),
        Message::Custom(custom) => (
            Cow::Owned(format!("custom:{}", custom.custom_type)),
            user_message_text(&custom.content),
        ),
        Message::Assistant(reply) => (
            Cow::Borrowed("assistant"),
            blocks(reply.content.iter().filter_map(|block| match block {
                AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })),
        ),
        Message::ToolResult(result) => (
            Cow::Borrowed("tool"),
            blocks(result.content.iter().filter_map(|content| match content {
                UserContent::Text(text) => Some(text.text.as_str()),
                UserContent::Image(_) => None,
            })),
        ),
    }
}

fn blocks<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    parts.collect::<Vec<_>>().join("\n")
}

/// The customType of the entry the pre-reply step writes for each turn it picks for (`frank-runtime`
/// `chat/pre_reply.rs`, `PRE_REPLY_ENTRY`). Its content is `{"uris": [...]}`.
const PRE_REPLY_TYPE: &str = "pre-reply";

/// The line the pre-reply step put above a message, when `entry` is a recorded `pre-reply` entry:
/// `PRE_REPLY_LEAD`, its uris joined by `, `, and the newline that ends it.
fn pre_reply_line(entry: &SessionEntry) -> Option<String> {
    let SessionEntry::Unknown(custom) = entry else {
        return None;
    };
    if custom.kind != "custom" || custom.rest.get("customType")?.as_str()? != PRE_REPLY_TYPE {
        return None;
    }
    let content: Value = serde_json::from_str(custom.rest.get("content")?.as_str()?).ok()?;
    let uris = content
        .get("uris")?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    // The step records the entry even when it picks nothing, and then writes no line, so there is none to take out.
    (!uris.is_empty()).then(|| format!("{PRE_REPLY_LEAD}{}\n", uris.join(", ")))
}

/// The batch's entries by id, so a user message finds the pre-reply entry it descends from.
fn entry_index<'a, E: Borrow<SessionEntry>>(entries: &'a [E]) -> HashMap<&'a str, &'a SessionEntry> {
    entries
        .iter()
        .map(|entry| {
            let entry: &SessionEntry = entry.borrow();
            (entry.id(), entry)
        })
        .collect()
}

fn is_user_message(entry: &SessionEntry) -> bool {
    matches!(entry, SessionEntry::Message(message) if matches!(message.message, Message::User(_)))
}

/// How the parent chain of a user message ends.
enum Ancestry {
    /// The chain reached the `pre-reply` entry the message descends from, and that entry's line.
    Found(String, String),
    /// The chain ended without a `pre-reply` entry: at a root, or at an earlier user message's turn.
    Absent,
    /// The chain reached a parent id the batch does not hold, so its end lies outside the batch.
    Missing,
}

/// Whether a user message in `entries` has a parent chain that leaves the batch and whose text holds a pre-reply line,
/// which only an entry outside the batch can name: such a batch is read in full, since an ordinary append holds no line.
pub fn leaves_batch<E: Borrow<SessionEntry>>(entries: &[E]) -> bool {
    let by_id = entry_index(entries);
    entries.iter().any(|entry| {
        let entry: &SessionEntry = entry.borrow();
        is_user_message(entry)
            && matches!(pre_reply_ancestor(&by_id, entry), Ancestry::Missing)
            && holds_pre_reply_line(entry)
    })
}

/// Whether `entry` is a user message whose text holds the pre-reply lead, the only place its line can be.
fn holds_pre_reply_line(entry: &SessionEntry) -> bool {
    let SessionEntry::Message(message) = entry else {
        return false;
    };
    let Message::User(user) = &message.message else {
        return false;
    };
    user_message_text(&user.content).contains(PRE_REPLY_LEAD)
}

/// How the parent chain of the user message `entry` ends. Parent links are followed through `by_id` only.
fn pre_reply_ancestor(by_id: &HashMap<&str, &SessionEntry>, entry: &SessionEntry) -> Ancestry {
    let mut parent = entry.parent_id();
    // A parent link that loops must not hang the pass, so the walk takes at most one step per entry.
    for _ in 0..by_id.len() {
        let Some(id) = parent else {
            return Ancestry::Absent;
        };
        let Some(&found) = by_id.get(id) else {
            return Ancestry::Missing;
        };
        if let Some(line) = pre_reply_line(found) {
            return Ancestry::Found(found.id().to_owned(), line);
        }
        // An earlier user message starts an earlier turn, whose pre-reply entry is not this message's.
        if is_user_message(found) {
            return Ancestry::Absent;
        }
        parent = found.parent_id();
    }
    Ancestry::Absent
}

/// `text` of the user message `entry` with its pre-reply line taken out, the id of the entry the line
/// came from, and whether the walk settled: false only when it needed an entry the batch does not hold.
fn split_pre_reply(
    by_id: &HashMap<&str, &SessionEntry>,
    entry: &SessionEntry,
    text: String,
) -> (Option<String>, String, bool) {
    match pre_reply_ancestor(by_id, entry) {
        // With no line in the text there is nothing to take out, so the walk settles here as it does at a root.
        Ancestry::Missing => (None, text, !holds_pre_reply_line(entry)),
        Ancestry::Absent => (None, text, true),
        Ancestry::Found(pre_reply, line) => match cut_pre_reply(&text, &line) {
            Some(rest) => (Some(pre_reply), rest, true),
            None => (None, text, true),
        },
    }
}

/// `text` without `line`. The line sits at the start of the message, or right after the recall block
/// that opens it (`with_recall` in `frank-runtime` `chat.rs`), and the block stays. `None` when the
/// line is not there.
fn cut_pre_reply(text: &str, line: &str) -> Option<String> {
    let start = match text.strip_prefix(SESSION_HISTORY_OPEN) {
        None => 0,
        Some(rest) => {
            let after_block =
                SESSION_HISTORY_OPEN.len() + rest.find(SESSION_HISTORY_CLOSE)? + SESSION_HISTORY_CLOSE.len();
            let tail = &text[after_block..];
            after_block + (tail.len() - tail.trim_start().len())
        }
    };
    let rest = text[start..].strip_prefix(line)?;
    Some(format!("{}{rest}", &text[..start]))
}
