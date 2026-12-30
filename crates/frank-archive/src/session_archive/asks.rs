//! The ask record: each message the user typed is labelled by the decision backend, and an ask row (see
//! `is_ask_message`) that repeats an earlier row of its label is merged into that row. One pass runs after each archive
//! pass and never fails the pass; a failure is the warning it returns. The pass also gives rows to the asks labelled
//! before `is_ask_message` took their label (`rowless`).

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use anyhow::{bail, ensure};
use frank_decision::tasks::{
    ANSWER_OPENING, answer_words, classify, is_harness_line, repeat, typed_text, typed_text_provenanced,
};
use frank_judge::Judge;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use frank_settings::decision::DecisionSettings;
use frank_settings::judge::JudgeSettings;

/// Whether the message text `text` is an ask round Frank started itself (`assets/texts/ask_round.md`). Rounds
/// written before they had a role of their own, `custom:ask-round`, are stored as `user` rows.
macro_rules! ask_round {
    ($text:literal) => {
        concat!(
            "(", $text, " glob 'Going on with: *' and instr(", $text,
            ", 'This chat carries one ask from the user until it is done') > 0)"
        )
    };
}
pub(super) use ask_round;

/// Whether the message text `text` is the failure classifier's prompt (`tools/failure-classify.py`, opening as in
/// `frank-session` `LEGACY_PROGRAM_PREFIXES_ANY_DATE`), bare or after a `<session-history>` recall block. Frank sends it
/// itself; the user typed none of it.
macro_rules! program_prompt {
    ($text:literal) => {
        concat!(
            "(", $text, " glob 'Classify why this coding lane ended without landing its work. Choose one label from this list:*' or (", $text,
            " glob '<session-history>*' and instr(", $text, ", '</session-history>' || char(10)) > 0 and ltrim(substr(", $text, ", instr(", $text,
            ", '</session-history>' || char(10)) + 19), char(10) || ' ' || char(9) || char(13)) glob 'Classify why this coding lane ended without landing its work. Choose one label from this list:*'))"
        )
    };
}

/// The terms of the live view of the user's messages after `role = 'user'`: a root transcript's messages
/// that are not system text, skill text, background output, mail pointers, ask rounds or the failure classifier's
/// prompt, nor `injected`: the archive's `provenance` for a row a parent wrote into a child file (restart, repeat and
/// `Root:` lines).
// The lane filter: 8292 lane user messages pass the other terms and are not asks.
pub(super) const TYPED: &str = concat!("instr(session_file,'/sessions/')>0 and (length(substr(session_file,instr(session_file,'/sessions/')+10)) - length(replace(substr(session_file,instr(session_file,'/sessions/')+10),'/','')))=1 and text not glob '<system*' and instr(text,'<system-notice>')=0 and text not glob '<skill*' and text not glob '<advisory*' and text not glob 'Background job*' and text not glob 'Your session was interrupted*' and text not glob 'The conversation history*' and text not like '%# Target%' and text not like '%<task-result%' and instr(text,'<mail-pointers>')=0 and coalesce(lane,'')='' and provenance is not 'injected' and not ", ask_round!("text"), " and not ", program_prompt!("text"));

/// Takes the ask rounds and the failure classifier's prompts out of the ask rows. A row only rounds or prompts name is deleted. A row a typed message names
/// too keeps its other mentions, and its first and last times move to them; its text and outcome stay.
// The stored times carry the pass's UTC offset, so each moves by the minutes between the two messages.
pub(super) const REMOVE_ROUNDS: &str = concat!(
    "
CREATE TEMP TABLE round_ask AS
WITH mention AS (
  SELECT a.id AS ask, j.key AS place, j.value AS message, m.timestamp_ms / 60000 AS minute,
    coalesce(",
    ask_round!("m.text"),
    " or ",
    program_prompt!("m.text"),
    ", 0) AS is_round
  FROM user_asks a CROSS JOIN json_each('[' || a.msg_ids || ']') j
    LEFT JOIN session_messages m ON m.id = j.value)
SELECT ask, group_concat(message, ',' ORDER BY place) FILTER (WHERE NOT is_round) AS msg_ids,
  count(*) FILTER (WHERE NOT is_round) AS mentions,
  min(minute) FILTER (WHERE is_round) AS first_round, max(minute) FILTER (WHERE is_round) AS last_round,
  min(minute) FILTER (WHERE NOT is_round) AS first_kept, max(minute) FILTER (WHERE NOT is_round) AS last_kept
FROM mention GROUP BY ask HAVING max(is_round);
DELETE FROM user_asks WHERE id IN (SELECT ask FROM temp.round_ask WHERE mentions = 0);
UPDATE user_asks SET msg_ids = r.msg_ids, mentions = r.mentions,
  first_nz = CASE WHEN r.first_kept > r.first_round
    THEN strftime('%Y-%m-%d %H:%M', first_nz, (r.first_kept - r.first_round) || ' minutes') ELSE first_nz END,
  last_nz = CASE WHEN r.last_kept < r.last_round
    THEN strftime('%Y-%m-%d %H:%M', last_nz, (r.last_kept - r.last_round) || ' minutes') ELSE last_nz END
FROM temp.round_ask r WHERE user_asks.id = r.ask;
DROP TABLE temp.round_ask;"
);

/// A message that is only the recall block (`<session-history>` and nothing typed after it), which Frank wrote.
/// It is left out in SQL, so it never fills the `ask_per_pass` window. The terms match `is_harness_line`.
const RECALL_ONLY: &str = "substr(text, 1, 18) = '<session-history>' || char(10) AND instr(text, '</session-history>' || char(10)) > 0 AND trim(substr(text, instr(text, '</session-history>' || char(10)) + 19), ' ' || char(9) || char(10) || char(13) || char(12) || char(160)) = ''";

/// One unclassified typed message, with its time as a minute string.
pub(super) struct Candidate {
    pub(super) id: i64,
    pub(super) session_file: String,
    pub(super) entry_id: String,
    pub(super) text: String,
    pub(super) nz: String,
    /// The `pre-reply` entry the text's line was taken out under; None for a row archived before that.
    pub(super) provenance: Option<String>,
    /// Whether the archive settled the pre-reply look on this message; false on a row archived before the column.
    pub(super) pre_reply_checked: bool,
}

/// Runs one pass. `folder` is the main project's session folder, as `chat_asks` takes it: only its chats' labelled
/// asks are given the rows they miss. Returns the warning for a failed pass, or None.
pub(super) fn record(
    conn: &Connection,
    decision: &DecisionSettings,
    folder: &str,
    judge: &JudgeSettings,
    open_judge: &dyn Fn() -> anyhow::Result<Box<dyn frank_judge::Judge>>,
) -> Option<String> {
    if !decision.enabled || decision.ask_per_pass == 0 {
        return None;
    }
    let mut read = HashMap::new();
    let (candidates, rowless) = match candidates(conn, decision)
        .and_then(|candidates| Ok((candidates, rowless(conn, decision, folder, &mut read)?)))
    {
        Ok(found) => found,
        Err(error) => return Some(format!("ask record: {error:#}")),
    };
    let first = candidates
        .first()
        .or_else(|| rowless.first().map(|missed| &missed.candidate))?;
    let backend = match open_judge() {
        Ok(backend) => backend,
        Err(error) => {
            return Some(format!(
                "ask record: stopped at message {}: {error:#}",
                first.id
            ));
        }
    };
    let stopped = record_with_backend(
        conn,
        decision,
        backend.as_ref(),
        &candidates,
        judge.max_state_chars,
        &mut read,
    );
    if stopped.is_some() {
        return stopped;
    }
    for missed in &rowless {
        if let Err(error) = record_rowless(conn, decision, backend.as_ref(), judge.max_state_chars, missed) {
            return Some(format!(
                "ask record: stopped at message {}: {error:#}",
                missed.candidate.id
            ));
        }
    }
    None
}

/// `decision.askSince` as UTC milliseconds: the first message the ask record classifies.
fn since_ms(conn: &Connection, decision: &DecisionSettings) -> anyhow::Result<i64> {
    let since: Option<i64> = conn.query_row(
        "SELECT (CAST(strftime('%s', ?1) AS INTEGER) - ?2*3600)*1000",
        params![decision.ask_since, decision.ask_utc_offset_hours],
        |row| row.get(0),
    )?;
    let Some(since) = since else {
        bail!("decision.askSince is not a date");
    };
    Ok(since)
}

/// How many pending harness lines a pass reads past to reach its `decision.askPerPass` messages. They never get a
/// label, so they stay in front of the older messages.
const HARNESS_ALLOWANCE: u64 = 150;

/// The unclassified typed messages since `decision.askSince`, newest first, at most
/// `decision.askPerPass`.
pub(super) fn candidates(
    conn: &Connection,
    decision: &DecisionSettings,
) -> anyhow::Result<Vec<Candidate>> {
    let since = since_ms(conn, decision)?;
    let sql = format!(
        "SELECT id, text, strftime('%Y-%m-%d %H:%M', timestamp_ms/1000, 'unixepoch', ?2), session_file, entry_id, provenance, pre_reply_checked \
         FROM session_messages \
         WHERE role = 'user' AND decision_label IS NULL AND timestamp_ms >= ?1 AND {TYPED} AND NOT ({RECALL_ONLY}) \
         ORDER BY timestamp_ms DESC, id DESC LIMIT ?3"
    );
    let offset = format!("{:+} hours", decision.ask_utc_offset_hours);
    let limit = i64::try_from(decision.ask_per_pass.saturating_add(HARNESS_ALLOWANCE))?;
    let mut statement = conn.prepare(&sql)?;
    // The harness texts (repeat and wake notes) are Frank's words too; the recall-only rows are left out in SQL.
    let candidates = statement
        .query_map(params![since, offset, limit], candidate_row)?
        .filter(|row| !row.as_ref().is_ok_and(|candidate| is_harness_line(&candidate.text)))
        .take(usize::try_from(decision.ask_per_pass)?)
        .collect::<rusqlite::Result<_>>()?;
    Ok(candidates)
}

/// A labelled ask that no `user_asks` row names, with the fragments its rows are made from.
struct Rowless {
    candidate: Candidate,
    label: String,
    fragments: Vec<String>,
}

/// The asks since `decision.askSince` in the chats directly in `folder`, labelled question, decision or other, that no
/// `user_asks` row names, newest first, at most `decision.askPerPass`: `label` writes rows only with the label, so a
/// message labelled before `is_ask_message` took its label has none. One with no words of the user's own in it gets no
/// row and is left out.
fn rowless(
    conn: &Connection,
    decision: &DecisionSettings,
    folder: &str,
    read: &mut HashMap<String, ReadRows>,
) -> anyhow::Result<Vec<Rowless>> {
    let since = since_ms(conn, decision)?;
    let mut held = HashSet::new();
    let mut lists = conn.prepare("SELECT msg_ids FROM user_asks WHERE msg_ids IS NOT NULL")?;
    for list in lists.query_map([], |row| row.get::<_, String>(0))? {
        held.extend(msg_id_list(&list?)?);
    }
    // The folder's bounds on the index are those of `chat_asks`, and the index holds the path, so the lanes' rows are
    // dropped before the table is read.
    let sql = format!(
        "SELECT id, text, strftime('%Y-%m-%d %H:%M', timestamp_ms/1000, 'unixepoch', ?2), session_file, entry_id, provenance, pre_reply_checked, decision_label \
         FROM session_messages INDEXED BY session_messages_user_seq \
         WHERE role = 'user' AND session_file > ?3 || '/' AND session_file < ?3 || '0' \
         AND instr(substr(session_file, length(?3) + 2), '/') = 0 \
         AND decision_label IN ('question', 'decision', 'other') AND timestamp_ms >= ?1 \
         AND {TYPED} AND NOT ({RECALL_ONLY}) \
         ORDER BY timestamp_ms DESC, id DESC"
    );
    let offset = format!("{:+} hours", decision.ask_utc_offset_hours);
    let limit = usize::try_from(decision.ask_per_pass)?;
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params![since, offset, folder])?;
    let mut found = Vec::new();
    while found.len() < limit && let Some(row) = rows.next()? {
        let candidate = candidate_row(row)?;
        if held.contains(&candidate.id) {
            continue;
        }
        let label: String = row.get(7)?;
        let words = typed_words(&candidate.text, candidate.provenance.as_deref(), candidate.pre_reply_checked);
        if is_harness_line(&candidate.text) || !is_ask_message(&label, words) {
            continue;
        }
        let fragments = own_fragments(conn, read, &candidate, &typed_part(words), decision.ask_fragments)?;
        if !fragments.is_empty() {
            found.push(Rowless { candidate, label, fragments });
        }
    }
    Ok(found)
}

/// Labels each candidate in order. The first failure stops the pass and is its warning.
fn record_with_backend(
    conn: &Connection,
    decision: &DecisionSettings,
    backend: &dyn Judge,
    candidates: &[Candidate],
    state_limit: usize,
    read: &mut HashMap<String, ReadRows>,
) -> Option<String> {
    for candidate in candidates {
        if let Err(error) = label(conn, decision, backend, state_limit, candidate, read) {
            return Some(format!(
                "ask record: stopped at message {}: {error:#}",
                candidate.id
            ));
        }
    }
    None
}

/// Labels one just-persisted user message, `message_id`, through the same `label` path the pass uses.
/// A message the pass would skip is a no-op: one not typed, a harness line, before `askSince`, or one
/// that already has a `decision_label`, so a second call writes nothing. The judge opens once, for this
/// message. A failure is the warning it returns.
pub fn record_one(
    conn: &Connection,
    decision: &DecisionSettings,
    judge: &JudgeSettings,
    open_judge: &dyn Fn() -> anyhow::Result<Box<dyn frank_judge::Judge>>,
    message_id: i64,
) -> Option<String> {
    if !decision.enabled || decision.ask_per_pass == 0 {
        return None;
    }
    let candidate = match one_candidate(conn, decision, message_id) {
        Ok(Some(candidate)) => candidate,
        Ok(None) => return None,
        Err(error) => return Some(format!("ask record: message {message_id}: {error:#}")),
    };
    let backend = match open_judge() {
        Ok(backend) => backend,
        Err(error) => {
            return Some(format!(
                "ask record: stopped at message {message_id}: {error:#}"
            ));
        }
    };
    record_with_backend(
        conn,
        decision,
        backend.as_ref(),
        std::slice::from_ref(&candidate),
        judge.max_state_chars,
        &mut HashMap::new(),
    )
}

/// `record_one` for the message the archive holds as `entry_id` in `session_file`, the path as the
/// archive keys it. A message the archive does not hold is a no-op.
pub fn record_entry(
    conn: &Connection,
    decision: &DecisionSettings,
    judge: &JudgeSettings,
    open_judge: &dyn Fn() -> anyhow::Result<Box<dyn frank_judge::Judge>>,
    session_file: &str,
    entry_id: &str,
) -> Option<String> {
    let id: Option<i64> = match conn
        .query_row(
            "SELECT id FROM session_messages WHERE session_file = ?1 AND entry_id = ?2",
            params![session_file, entry_id],
            |row| row.get(0),
        )
        .optional()
    {
        Ok(id) => id,
        Err(error) => return Some(format!("ask record: {error:#}")),
    };
    record_one(conn, decision, judge, open_judge, id?)
}

/// The message the archive holds as `entry_id` in `session_file` (its typed text and `timestamp_ms`), with
/// the distinct typed texts of the other messages of that file that share an ask row with it: what the
/// repeat check merged it with. `None` when the archive does not hold the message; a message in no row
/// has no others.
pub fn repeat_siblings(
    conn: &Connection,
    session_file: &str,
    entry_id: &str,
) -> anyhow::Result<Option<(String, i64, Vec<String>)>> {
    let message: Option<(i64, String, i64)> = conn
        .query_row(
            "SELECT id, text, provenance, pre_reply_checked, timestamp_ms FROM session_messages \
             WHERE session_file = ?1 AND entry_id = ?2",
            params![session_file, entry_id],
            |row| Ok((row.get(0)?, typed_column(row)?, row.get(4)?)),
        )
        .optional()?;
    let Some((id, typed, typed_ms)) = message else {
        return Ok(None);
    };
    // CROSS JOIN keeps the ask rows outermost: SQLite otherwise walks every message of the file first and
    // scans the ask rows for each one.
    let mut statement = conn.prepare(
        "SELECT DISTINCT m.id, m.text, m.provenance, m.pre_reply_checked \
         FROM user_asks a CROSS JOIN json_each('[' || a.msg_ids || ']') j \
         CROSS JOIN session_messages m ON m.id = j.value \
         WHERE instr(',' || a.msg_ids || ',', ',' || ?1 || ',') > 0 AND m.session_file = ?2 AND m.id <> ?1 \
         ORDER BY m.id",
    )?;
    let mut siblings: Vec<String> = Vec::new();
    for text in statement.query_map(params![id, session_file], typed_column)? {
        let text = text?;
        if !siblings.contains(&text) {
            siblings.push(text);
        }
    }
    Ok(Some((typed, typed_ms, siblings)))
}

/// The typed text of a row that selects id, text, provenance and pre_reply_checked, in that order.
fn typed_column(row: &rusqlite::Row<'_>) -> rusqlite::Result<String> {
    let (text, provenance): (String, Option<String>) = (row.get(1)?, row.get(2)?);
    Ok(typed_part(typed_words(&text, provenance.as_deref(), row.get(3)?)).into_owned())
}

/// The user's words in the archived message `text`: a recall block in front of them is not part of them.
/// A row the archive checked for a pre-reply line had it taken out at archive time, so only the recall block is
/// stripped; the heuristic in `typed_text` would also strip a line the user typed themselves. A legacy row keeps it.
fn typed_words<'a>(text: &'a str, provenance: Option<&str>, pre_reply_checked: bool) -> &'a str {
    if provenance.is_some() || pre_reply_checked {
        typed_text_provenanced(text)
    } else {
        typed_text(text)
    }
}

/// Of an answer to a question, the custom input is the user's words; an option pick stays whole. `words` is what
/// `typed_words` returns.
fn typed_part(words: &str) -> Cow<'_, str> {
    answer_words(words).map_or(Cow::Borrowed(words), Cow::Owned)
}

/// The row `message_id` as a candidate, when the pass would classify it; `None` when it would skip it.
fn one_candidate(
    conn: &Connection,
    decision: &DecisionSettings,
    message_id: i64,
) -> anyhow::Result<Option<Candidate>> {
    let since = since_ms(conn, decision)?;
    let sql = format!(
        "SELECT id, text, strftime('%Y-%m-%d %H:%M', timestamp_ms/1000, 'unixepoch', ?3), session_file, entry_id, provenance, pre_reply_checked \
         FROM session_messages \
         WHERE id = ?1 AND role = 'user' AND decision_label IS NULL AND timestamp_ms >= ?2 AND {TYPED} AND NOT ({RECALL_ONLY})"
    );
    let offset = format!("{:+} hours", decision.ask_utc_offset_hours);
    let candidate = conn
        .query_row(&sql, params![message_id, since, offset], candidate_row)
        .optional()?;
    Ok(candidate.filter(|candidate| !is_harness_line(&candidate.text)))
}

/// A `candidate` row: id, text, minute string, session_file, entry_id, provenance, pre_reply_checked, in the order the queries select them.
fn candidate_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Candidate> {
    Ok(Candidate {
        id: row.get(0)?,
        text: row.get(1)?,
        nz: row.get(2)?,
        session_file: row.get(3)?,
        entry_id: row.get(4)?,
        provenance: row.get(5)?,
        pre_reply_checked: row.get(6)?,
    })
}

/// What one fragment of an ask or complaint does to the record, decided before any transaction.
enum Plan {
    Insert(String),
    Merge(i64),
}

/// Labels one message through the archive pass's path, for the reply path's prompt. It writes
/// nothing when `decision.ask_per_pass` is 0.
pub(super) fn label_message(
    conn: &Connection,
    decision: &DecisionSettings,
    backend: &dyn Judge,
    state_limit: usize,
    candidate: &Candidate,
) -> anyhow::Result<()> {
    if decision.ask_per_pass == 0 || is_harness_line(&candidate.text) {
        return Ok(());
    }
    label(conn, decision, backend, state_limit, candidate, &mut HashMap::new())
}

/// Whether a typed user message labelled `label` is one of the user's asks: the messages that get a `user_asks` row,
/// and the chat rows of `frank status --asks`. An ask and a complaint always are. A question, decision or other is one
/// unless its text is a picker answer that only picks options (`answer_words` is None; a typed custom input stays) or is a round Frank started
/// (the `ask_round!` rule).
/// An acknowledgement and an unlabelled message are not. `typed` is the typed text before `typed_part` takes out an
/// answer's wording.
pub(super) fn is_ask_message(label: &str, typed: &str) -> bool {
    match label {
        "ask" | "complaint" => true,
        "question" | "decision" | "other" => {
            !is_tool_output(typed)
                && !(typed.starts_with(ANSWER_OPENING) && answer_words(typed).is_none())
                && !(typed.starts_with("Going on with: ")
                    && typed.contains("This chat carries one ask from the user until it is done"))
        }
        _ => false,
    }
}

/// Whether typed text is a paste of tool output or a notice with no words of the user's in it: every non-blank line is
/// one `is_tool_line` takes. A request typed under a paste has a line that is not, so it stays an ask.
fn is_tool_output(typed: &str) -> bool {
    let lines: Vec<&str> = typed.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    !lines.is_empty() && lines.iter().all(|line| is_tool_line(line))
}

/// Whether one trimmed, non-blank line is tool output or a notice: a box-drawing table row, a `Compiling ` line, a
/// `[settings]` notice, a bare link or a bare `ok`.
fn is_tool_line(line: &str) -> bool {
    line.starts_with(['┌', '├', '└', '│', '─', '┬', '┴', '┼'])
        || line.starts_with("Compiling ")
        || line.starts_with("[settings]")
        || ((line.starts_with("http://") || line.starts_with("https://")) && !line.contains(char::is_whitespace))
        || line.trim_end_matches('.').eq_ignore_ascii_case("ok")
}

/// Classifies one message, decides each fragment of an ask or complaint, then writes the label and
/// the fragments' rows in one transaction. The backend is called before the transaction opens,
/// never inside it.
fn label(
    conn: &Connection,
    decision: &DecisionSettings,
    backend: &dyn Judge,
    state_limit: usize,
    candidate: &Candidate,
    read: &mut HashMap<String, ReadRows>,
) -> anyhow::Result<()> {
    // The classifier and the fragments see the typed text. The ask rule reads the words before typed_part takes an
    // answer's wording out, so a picker answer keeps its opening.
    let words = typed_words(&candidate.text, candidate.provenance.as_deref(), candidate.pre_reply_checked);
    let typed = typed_part(words);
    let input = cut(&collapse(&typed), state_limit);
    let label = classify(backend, &decision.classify_instructions, &input)?;
    let plans = if is_ask_message(label.label(), words) {
        let fragments = own_fragments(conn, read, candidate, &typed, decision.ask_fragments)?;
        plan(conn, decision, backend, state_limit, label.label(), &fragments)?
    } else {
        Vec::new()
    };
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // The row must still be the message that was judged: a rewind may have deleted it, and its id reused.
    let changed = tx.execute(
        "UPDATE session_messages SET decision_label = ?1 \
         WHERE id = ?2 AND decision_label IS NULL AND session_file = ?3 AND entry_id = ?4 AND text = ?5",
        params![
            label.label(),
            candidate.id,
            candidate.session_file,
            candidate.entry_id,
            candidate.text
        ],
    )?;
    // Zero rows: another pass labelled this message first, so this pass writes nothing for it.
    if changed == 1 {
        write_plans(&tx, plans, label.label(), candidate)?;
    }
    tx.commit()?;
    Ok(())
}

/// Writes the ask rows of a message that already has its label, in one transaction. The label is not asked for again.
fn record_rowless(
    conn: &Connection,
    decision: &DecisionSettings,
    backend: &dyn Judge,
    state_limit: usize,
    missed: &Rowless,
) -> anyhow::Result<()> {
    let Rowless { candidate, label, fragments } = missed;
    let plans = plan(conn, decision, backend, state_limit, label, fragments)?;
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // The row must still be the message that was read, as in `label`, and no ask row may name it by now.
    let still_rowless: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM session_messages \
           WHERE id = ?1 AND decision_label = ?2 AND session_file = ?3 AND entry_id = ?4 AND text = ?5) \
         AND NOT EXISTS (SELECT 1 FROM user_asks WHERE instr(',' || msg_ids || ',', ',' || ?1 || ',') > 0)",
        params![
            candidate.id,
            label,
            candidate.session_file,
            candidate.entry_id,
            candidate.text
        ],
        |row| row.get(0),
    )?;
    if still_rowless {
        write_plans(&tx, plans, label, candidate)?;
    }
    tx.commit()?;
    Ok(())
}

/// Writes what `plan` decided for the candidate's fragments: new rows of `kind`, or mentions in the rows they repeat.
fn write_plans(tx: &Transaction, plans: Vec<Plan>, kind: &str, candidate: &Candidate) -> anyhow::Result<()> {
    for plan in plans {
        match plan {
            Plan::Merge(target) => merge(tx, target, candidate)?,
            Plan::Insert(text) => {
                tx.execute(
                    "INSERT INTO user_asks (kind, text, mentions, first_nz, last_nz, raw_ids, msg_ids, status) \
                     VALUES (?1, ?2, 1, ?3, ?3, NULL, ?4, 'open')",
                    params![kind, text, candidate.nz, candidate.id.to_string()],
                )?;
            }
        }
    }
    Ok(())
}

/// Decides each of `fragments` against the rows of `kind`: a repeat of one merges into it,
/// any other fragment is a new row. Reads only; nothing is written here.
fn plan(
    conn: &Connection,
    decision: &DecisionSettings,
    backend: &dyn Judge,
    state_limit: usize,
    kind: &str,
    fragments: &[String],
) -> anyhow::Result<Vec<Plan>> {
    let mut plans = Vec::new();
    for fragment in fragments {
        let message = cut(fragment, state_limit);
        let open = candidate_asks(conn, kind, &message)?;
        let picked = fitting(&message, &open, state_limit);
        let texts: Vec<&str> = picked.iter().map(|(_, text)| *text).collect();
        plans.push(
            match repeat(backend, &decision.repeat_instructions, &message, &texts)? {
                Some(index) => Plan::Merge(picked[index].0),
                None => Plan::Insert(cut(fragment, decision.ask_text_chars)),
            },
        );
    }
    Ok(plans)
}

/// The ids a `user_asks.msg_ids` list names, in its order. An empty list names none: a row whose
/// last message was forgotten keeps an empty string, which is a valid state, not a bad id.
pub(super) fn msg_id_list(list: &str) -> anyhow::Result<Vec<i64>> {
    let mut ids = Vec::new();
    for part in list.split(',').map(str::trim).filter(|part| !part.is_empty()) {
        ids.push(part.parse()?);
    }
    Ok(ids)
}

/// `ids` as a `msg_ids` list: comma-joined, bracketless.
fn join_ids(ids: &[i64]) -> String {
    ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

/// Names `twin` in each ask that names `alias`, in place of it, so the alias row can be deleted
/// without the ask losing its link. A list that already names `twin` keeps it once. Runs in the
/// caller's transaction, so the transfer commits together with the alias row's deletion.
pub fn move_links(tx: &Transaction, alias: i64, twin: i64) -> anyhow::Result<()> {
    let holders: Vec<(i64, String)> = tx
        .prepare("SELECT id, msg_ids FROM user_asks WHERE instr(',' || msg_ids || ',', ',' || ?1 || ',') > 0")?
        .query_map(params![alias], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (ask, msg_ids) in holders {
        let mut ids: Vec<i64> = msg_id_list(&msg_ids)?
            .into_iter()
            .map(|id| if id == alias { twin } else { id })
            .collect();
        ids.sort_unstable();
        ids.dedup();
        tx.execute(
            "UPDATE user_asks SET msg_ids = ?1, mentions = ?2 WHERE id = ?3",
            params![join_ids(&ids), ids.len() as i64, ask],
        )?;
    }
    Ok(())
}

/// Adds the candidate's message to the row `target`, and widens its time range to include it. A
/// message newer than every one the row holds reopens a row that is not open: the earlier outcome
/// goes, so the judge looks at the ask again. An older one, or a re-read one, changes no status.
fn merge(tx: &Transaction, target: i64, candidate: &Candidate) -> anyhow::Result<()> {
    let (msg_ids, first, last): (String, String, String) = tx.query_row(
        "SELECT msg_ids, first_nz, last_nz FROM user_asks WHERE id = ?1",
        params![target],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let mut ids = msg_id_list(&msg_ids)?;
    ids.push(candidate.id);
    ids.sort_unstable();
    ids.dedup();
    let joined = join_ids(&ids);
    if candidate.nz > last {
        // An empty `outcome_reply` keeps the backfill, which takes only NULL, from judging the ask by
        // an earlier message's reply again; `outcome_ms` lets only a reply after this message count.
        tx.execute(
            "UPDATE user_asks SET status = 'open', outcome = NULL, outcome_reason = NULL, outcome_reply = '', \
             outcome_ms = (SELECT timestamp_ms FROM session_messages WHERE id = ?2) \
             WHERE id = ?1 AND status IS NOT 'open'",
            params![target, candidate.id],
        )?;
    }
    let changed = tx.execute(
        "UPDATE user_asks SET msg_ids = ?1, mentions = ?2, first_nz = ?3, last_nz = ?4 \
         WHERE id = ?5",
        params![
            joined,
            i64::try_from(ids.len())?,
            Ord::min(first, candidate.nz.clone()),
            Ord::max(last, candidate.nz.clone()),
            target
        ],
    )?;
    ensure!(changed == 1, "ask row {target} is missing");
    Ok(())
}

/// The most candidates one repeat question may offer. A `/decisions` endpoint refuses a question
/// whose `choices` array holds more than 255 items, and `repeat` adds its own `none` option, so the
/// list is capped one below the endpoint's limit. The rows kept are the ones that share the most
/// words with the message, then the latest; a message that repeats none of them is still recorded,
/// as a new ask.
const MAX_REPEAT_CANDIDATES: usize = 254;

/// Every row of `kind` as (id, text): the rows sharing the most words with `message` first, then
/// the latest `last_nz` first, at most `MAX_REPEAT_CANDIDATES` of them. Any status is a candidate,
/// so a repeat of a closed ask joins its row, and `merge` reopens it.
fn candidate_asks(
    conn: &Connection,
    kind: &str,
    message: &str,
) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut statement =
        conn.prepare("SELECT id, text FROM user_asks WHERE kind = ?1 ORDER BY last_nz DESC")?;
    let mut rows: Vec<(i64, String)> = statement
        .query_map(params![kind], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let wanted = word_set(message);
    // Cached: each row's word set is built once, not on every comparison; the sort stays stable.
    rows.sort_by_cached_key(|(_, text)| Reverse(words_in_common(&wanted, text)));
    rows.truncate(MAX_REPEAT_CANDIDATES);
    Ok(rows)
}

/// The distinct words of four or more letters and digits in `text`, lower-cased.
fn word_set(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= 4)
        .map(str::to_lowercase)
        .collect()
}

fn words_in_common(words: &HashSet<String>, text: &str) -> usize {
    word_set(text).intersection(words).count()
}

/// The longest prefix of `open` whose repeat question stays within `limit` characters.
fn fitting<'a>(message: &str, open: &'a [(i64, String)], limit: usize) -> Vec<(i64, &'a str)> {
    let mut picked: Vec<(i64, &str)> = Vec::new();
    for (id, text) in open {
        picked.push((*id, text.as_str()));
        let texts: Vec<&str> = picked.iter().map(|(_, text)| *text).collect();
        if repeat_state_chars(message, &texts) > limit {
            picked.pop();
            break;
        }
    }
    picked
}

/// The size in characters of the repeat question for `message` and `texts`.
fn repeat_state_chars(message: &str, texts: &[&str]) -> usize {
    let mut state = format!("Message:\n{message}");
    for (index, text) in texts.iter().enumerate() {
        state.push_str(&format!("\n[{}] {text}", index + 1));
    }
    state.chars().count()
}

/// The text with each run of whitespace as one space and no ends.
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first `chars` characters of `text`.
fn cut(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// The shortest fragment, in characters, looked for in the rows before its message: a shorter one is a common phrase.
const PASTED_MIN: usize = 16;

/// The words of one session file's rows, in id order. A pass keeps them, so it reads each row of a long chat once
/// however many of the chat's messages it looks at.
#[derive(Default)]
struct ReadRows {
    /// The `spaced_words` of each row, a row a line, so no fragment matches across two rows.
    words: String,
    /// Each row's id, where its line starts in `words`, and whether the user wrote it.
    rows: Vec<(i64, usize, bool)>,
    /// The rows with an id below this one are read.
    below: i64,
}

impl ReadRows {
    /// Reads the rows of the candidate's session file before the candidate that are not read yet.
    fn read_to(&mut self, conn: &Connection, candidate: &Candidate) -> anyhow::Result<()> {
        if self.below >= candidate.id {
            return Ok(());
        }
        // The list of ids comes sorted, so no text is copied into a sort.
        let mut statement = conn.prepare(
            "SELECT id, role = 'user', text FROM session_messages \
             WHERE id IN (SELECT id FROM session_messages WHERE session_file = ?1 AND id >= ?2 AND id < ?3) ORDER BY id",
        )?;
        let mut rows = statement.query(params![candidate.session_file, self.below, candidate.id])?;
        while let Some(row) = rows.next()? {
            self.rows.push((row.get(0)?, self.words.len(), row.get(1)?));
            self.words.push_str(&spaced_words(row.get_ref(2)?.as_str()?));
            self.words.push('\n');
        }
        self.below = candidate.id;
        Ok(())
    }

    /// Whether the first row before the message `id` that holds `fragment` is one the user did not write.
    fn pasted(&self, id: i64, fragment: &str) -> bool {
        let before = self.rows.partition_point(|(row, ..)| *row < id);
        let end = self.rows.get(before).map_or(self.words.len(), |(_, start, _)| *start);
        self.words[..end].find(&spaced_words(fragment)).is_some_and(|at| {
            let (.., by_user) = self.rows[self.rows.partition_point(|(_, start, _)| *start <= at) - 1];
            !by_user
        })
    }
}

/// The first `max` fragments of `typed`, the candidate's typed text, that are the user's own words. A fragment the
/// session held before the message, first in a row the user did not write, is chat text pasted back and is left out.
/// One the user wrote first stays, though a summary or a reply quotes it later. A sentence over several lines that is
/// not pasted as a whole is split at its line breaks, so a pasted line goes and the words typed under it stay. Pieces
/// shorter than 4 bytes or without a letter or digit are dropped, and duplicates ignored. `read` holds the rows read so
/// far, by session file.
fn own_fragments(
    conn: &Connection,
    read: &mut HashMap<String, ReadRows>,
    candidate: &Candidate,
    typed: &str,
    max: usize,
) -> anyhow::Result<Vec<String>> {
    let long = |text: &str| text.chars().count() >= PASTED_MIN;
    let sentences = ask_sentences(typed);
    let held = read.entry(candidate.session_file.clone()).or_default();
    if sentences.iter().any(|sentence| long(sentence)) {
        held.read_to(conn, candidate)?;
    }
    let pasted = |text: &str| long(text) && held.pasted(candidate.id, text);
    let mut fragments: Vec<String> = Vec::new();
    for sentence in &sentences {
        // The whole sentence first: a line of a pasted one can be too short to be looked for by itself.
        if sentence.contains('\n') && pasted(sentence) {
            continue;
        }
        for line in sentence.lines().map(str::trim) {
            if fragments.len() == max {
                return Ok(fragments);
            }
            if is_tool_line(line) || line.len() < 4 || !line.chars().any(char::is_alphanumeric) {
                continue;
            }
            if fragments.iter().any(|kept| kept.eq_ignore_ascii_case(line)) || pasted(line) {
                continue;
            }
            fragments.push(line.to_owned());
        }
    }
    Ok(fragments)
}

/// The words of `text`, each between two spaces. The chat shows a text without the marks it is stored with (bold,
/// code, list dashes), so text copied from the chat matches its source by its words only.
fn spaced_words(text: &str) -> String {
    let mut words = String::with_capacity(text.len() + 2);
    words.push(' ');
    for word in text.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()) {
        words.push_str(word);
        words.push(' ');
    }
    words
}

/// The sentences of one message: a break at `;`, at `.`, `!` or `?` followed by whitespace or the end,
/// and before a joining phrase. A sentence over several lines keeps its line breaks.
fn ask_sentences(text: &str) -> Vec<String> {
    let lines: Vec<String> = text.lines().map(collapse).filter(|line| !line.is_empty()).collect();
    let collapsed = lines.join("\n");
    let mut pieces = Vec::new();
    let mut start = 0;
    for (at, c) in collapsed.char_indices() {
        let ends = match c {
            ';' => true,
            '.' | '!' | '?' => collapsed[at + 1..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace),
            _ => false,
        };
        if ends {
            pieces.push(&collapsed[start..at]);
            start = at + c.len_utf8();
        }
    }
    pieces.push(&collapsed[start..]);
    pieces
        .into_iter()
        .flat_map(split_joiners)
        .map(|sentence| sentence.trim().to_owned())
        .collect()
}

/// The phrases that start a new ask inside one message.
const JOINERS: [&str; 4] = [" and also ", " and then ", " also ", " plus "];

/// `text` split at each joining phrase, in order.
fn split_joiners(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some((at, joiner)) = JOINERS
        .iter()
        .filter_map(|joiner| rest.find(joiner).map(|at| (at, *joiner)))
        .min_by_key(|(at, _)| *at)
    {
        parts.push(&rest[..at]);
        rest = &rest[at + joiner.len()..];
    }
    parts.push(rest);
    parts
}
