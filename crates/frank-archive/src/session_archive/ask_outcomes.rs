//! The ask outcomes: what the reply that answered a message did with each ask of it. One run happens
//! at the end of a root turn over that turn's session file, and never fails the turn: a failure is
//! the warning it returns. The ask record (`asks.rs`) is the only writer of ask rows; this module
//! only maps outcomes onto them.

use std::collections::BTreeSet;

use anyhow::Result;
use frank_decision::tasks::{ask_outcome, ask_state};
use frank_judge::Judge;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::asks::{Candidate, TYPED, label_message, msg_id_list};
use frank_settings::decision::DecisionSettings;
use frank_settings::judge::JudgeSettings;

/// The reply that answered a typed message, and that message.
struct Turn {
    reply_id: i64,
    reply_entry: String,
    reply_ms: i64,
    reply_text: String,
    prompt_id: i64,
    prompt_entry: String,
    prompt_text: String,
    prompt_nz: String,
    prompt_label: Option<String>,
    prompt_provenance: Option<String>,
    prompt_checked: bool,
}

/// The outcome to write on one ask row.
struct Settled {
    id: i64,
    outcome: &'static str,
    reason: Option<String>,
    status: &'static str,
}

/// Records the outcome of each open ask of the message the reply in `session_file` answered.
/// `None` is a turn with nothing to record; a warning is a pass that stopped early.
pub fn record(
    conn: &Connection,
    decision: &DecisionSettings,
    judge: &JudgeSettings,
    open_judge: &dyn Fn() -> anyhow::Result<Box<dyn frank_judge::Judge>>,
    session_file: &str,
) -> Option<String> {
    if !decision.enabled || decision.ask_per_pass == 0 {
        return None;
    }
    let backend = match open_judge() {
        Ok(backend) => backend,
        Err(error) => return Some(format!("ask outcomes: {error:#}")),
    };
    record_with_backend(conn, decision, judge, backend.as_ref(), session_file)
}

/// Records the outcomes of the turn in `session_file` with `backend`. The backend is called before
/// the one transaction that writes the outcomes opens, never inside it.
pub fn record_with_backend(
    conn: &Connection,
    decision: &DecisionSettings,
    judge: &JudgeSettings,
    backend: &dyn Judge,
    session_file: &str,
) -> Option<String> {
    match run(conn, decision, judge, backend, session_file) {
        Ok(warning) => warning,
        Err(error) => Some(format!("ask outcomes: {error:#}")),
    }
}

/// `backfill` with the backend `open` builds. `open` runs only when a reply is waiting.
pub(crate) fn backfill_with(
    conn: &Connection,
    decision: &DecisionSettings,
    judge: &JudgeSettings,
    open: impl FnOnce() -> Result<Box<dyn Judge>>,
) -> Option<String> {
    match run_backfill(conn, decision, judge, open) {
        Ok(warning) => warning,
        Err(error) => Some(format!("ask outcomes: {error:#}")),
    }
}

fn run_backfill(
    conn: &Connection,
    decision: &DecisionSettings,
    judge: &JudgeSettings,
    open: impl FnOnce() -> Result<Box<dyn Judge>>,
) -> Result<Option<String>> {
    if !decision.enabled || decision.ask_per_pass == 0 {
        return Ok(None);
    }
    let prompts = open_prompts(conn)?;
    let mut targets = Vec::new();
    for &prompt in prompts.iter().rev() {
        if targets.len() as u64 >= decision.ask_per_pass {
            break;
        }
        let file: Option<String> = conn
            .query_row(
                "SELECT session_file FROM session_messages WHERE id = ?1",
                params![prompt],
                |row| row.get(0),
            )
            .optional()?;
        let Some(file) = file else {
            continue;
        };
        // The turn's last reply, the one `newest_reply` maps at the end of a turn: the newest
        // assistant row before the next row that is neither an assistant, a tool row nor an advisory
        // note (`turn` reads the prompt past an advisory note the same way).
        let reply_id: Option<i64> = conn.query_row(
            "SELECT MAX(id) FROM session_messages \
             WHERE session_file = ?1 AND role = 'assistant' AND id > ?2 AND id < \
             COALESCE((SELECT MIN(id) FROM session_messages WHERE session_file = ?1 AND id > ?2 \
             AND seq >= 0 AND role NOT IN ('assistant', 'tool') AND role NOT LIKE 'custom:%' AND text NOT GLOB '<advisory*'), \
             9223372036854775807)",
            params![file, prompt],
            |row| row.get(0),
        )?;
        let Some(reply_id) = reply_id else {
            continue;
        };
        let Some(turn) = turn(conn, decision, &file, reply_id)? else {
            continue;
        };
        // Waiting means an open ask of the message has no outcome, or one from an older reply.
        if turn.prompt_id == prompt
            && !open_asks(conn, prompt, &turn.reply_entry, turn.reply_ms)?.is_empty()
        {
            targets.push((file, reply_id));
        }
    }
    // The backend opens only when a reply is waiting, so an ask whose reply never came costs no call.
    if targets.is_empty() {
        return Ok(None);
    }
    let backend = open()?;
    // The first judge error ends the pass, so each pass starts at a random reply: one that always fails
    // cannot stay ahead of the others. Any order is safe, `open_asks` keeps a newer reply's verdict.
    let start: i64 = conn.query_row(
        "SELECT abs(random() % ?1)",
        params![i64::try_from(targets.len())?],
        |row| row.get(0),
    )?;
    targets.rotate_left(usize::try_from(start)?);
    for (file, reply_id) in &targets {
        let warning = map_reply(conn, decision, judge, backend.as_ref(), file, *reply_id)?;
        if warning.is_some() {
            return Ok(warning);
        }
    }
    Ok(None)
}

/// The message ids of every open ask and complaint. `open_asks` skips an ask whose mapped reply is the
/// newest one, so a mapped ask is judged again only when a newer reply exists.
fn open_prompts(conn: &Connection) -> Result<BTreeSet<i64>> {
    let mut statement = conn.prepare(
        "SELECT msg_ids FROM user_asks WHERE kind IN ('ask', 'complaint', 'question', 'decision', 'other') AND status = 'open'",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut ids = BTreeSet::new();
    for msg_ids in rows {
        ids.extend(msg_id_list(&msg_ids?)?);
    }
    Ok(ids)
}

fn run(
    conn: &Connection,
    decision: &DecisionSettings,
    judge: &JudgeSettings,
    backend: &dyn Judge,
    session_file: &str,
) -> Result<Option<String>> {
    if decision.ask_per_pass == 0 {
        return Ok(None);
    }
    let Some(reply_id) = newest_reply(conn, session_file)? else {
        return Ok(None);
    };
    map_reply(conn, decision, judge, backend, session_file, reply_id)
}

fn map_reply(
    conn: &Connection,
    decision: &DecisionSettings,
    judge: &JudgeSettings,
    backend: &dyn Judge,
    session_file: &str,
    reply_id: i64,
) -> Result<Option<String>> {
    let Some(turn) = turn(conn, decision, session_file, reply_id)? else {
        return Ok(None);
    };
    if turn.prompt_label.is_none() {
        let prompt = Candidate {
            id: turn.prompt_id,
            session_file: session_file.to_owned(),
            entry_id: turn.prompt_entry,
            text: turn.prompt_text,
            nz: turn.prompt_nz,
            provenance: turn.prompt_provenance,
            pre_reply_checked: turn.prompt_checked,
        };
        label_message(conn, decision, backend, judge.max_state_chars, &prompt)?;
    }
    // After the labelling, which can add an ask for this message.
    let open = open_asks(conn, turn.prompt_id, &turn.reply_entry, turn.reply_ms)?;
    if open.is_empty() {
        return Ok(None);
    }
    // The frame of the judged state, with no parts, is the overhead; the parts share the rest.
    let total = judge
        .max_state_chars
        .saturating_sub(ask_state("", "", "").chars().count());
    let reply = keep_ends(&turn.reply_text, total / 2);
    let tools = tool_lines(conn, session_file, turn.prompt_id, turn.reply_id)?;

    let mut settled = Vec::new();
    let mut warning = None;
    for (id, text) in &open {
        let ask = cut(text, total / 4);
        let budget = total.saturating_sub(ask.chars().count() + reply.chars().count());
        let joined = newest_lines(&tools, budget);
        let tool_args = if joined.is_empty() {
            Vec::new()
        } else {
            vec![joined]
        };
        match ask_outcome(
            backend,
            &decision.ask_outcome_instructions,
            &decision.ask_reason_instructions,
            ask,
            &reply,
            &tool_args,
            decision.ask_reason_options,
        ) {
            Ok(answer) => {
                // Only an ask the reply does the work for is closed; every other one stays open, so
                // the next turn sees it first.
                settled.push(Settled {
                    id: *id,
                    outcome: answer.outcome.label(),
                    reason: answer.reason,
                    status: if answer.outcome.is_done() {
                        "done"
                    } else {
                        "open"
                    },
                });
            }
            Err(error) => {
                // Nothing is written for this ask or the ones after it, so a later pass judges them.
                // One failed call ends the reply, and `run_backfill` ends its pass on the warning.
                warning = Some(format!("ask outcomes: stopped at ask {id}: {error:#}"));
                break;
            }
        }
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for row in &settled {
        // The row may have changed while the judge was working, so `open_asks`' condition on the
        // reply is checked again here: a later reply overwrites an earlier one, never the reverse,
        // and a reply writes its row once. It compares reply times, not what the pass read, so of two
        // passes the later reply wins whichever commits first.
        tx.execute(
            "UPDATE user_asks SET outcome = ?1, outcome_reason = ?2, outcome_reply = ?3, \
             outcome_ms = ?4, status = ?5 WHERE id = ?6 AND \
             (outcome_reply IS NULL OR (outcome_reply != ?3 AND outcome_ms <= ?4))",
            params![
                row.outcome,
                row.reason,
                turn.reply_entry,
                turn.reply_ms,
                row.status,
                row.id
            ],
        )?;
    }
    tx.commit()?;
    Ok(warning)
}

/// The id of the newest assistant row of `session_file`, the reply a turn ends on.
fn newest_reply(conn: &Connection, session_file: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM session_messages \
             WHERE session_file = ?1 AND role = 'assistant' ORDER BY id DESC LIMIT 1",
            params![session_file],
            |row| row.get(0),
        )
        .optional()?)
}

/// The reply `reply_id` and the message before it that is not an assistant or tool row. `None`
/// unless that message is one the user typed.
fn turn(
    conn: &Connection,
    decision: &DecisionSettings,
    session_file: &str,
    reply_id: i64,
) -> Result<Option<Turn>> {
    let reply: Option<(String, i64)> = conn
        .query_row(
            "SELECT entry_id, timestamp_ms FROM session_messages WHERE id = ?1",
            params![reply_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((reply_entry, reply_ms)) = reply else {
        return Ok(None);
    };
    let offset = format!("{:+} hours", decision.ask_utc_offset_hours);
    let prompt: Option<(i64, String, String, String, Option<String>, Option<String>, bool)> = conn
        .query_row(
            "SELECT id, text, strftime('%Y-%m-%d %H:%M', timestamp_ms/1000, 'unixepoch', ?3), \
             entry_id, decision_label, provenance, pre_reply_checked FROM session_messages \
             WHERE session_file = ?1 AND id < ?2 AND role NOT IN ('assistant', 'tool') AND role NOT LIKE 'custom:%' \
             AND text NOT GLOB '<advisory*' AND seq >= 0 \
             ORDER BY id DESC LIMIT 1",
            params![session_file, reply_id, offset],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((
        prompt_id,
        prompt_text,
        prompt_nz,
        prompt_entry,
        prompt_label,
        prompt_provenance,
        prompt_checked,
    )) = prompt
    else {
        return Ok(None);
    };
    let typed: bool = conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM session_messages WHERE id = ?1 AND role = 'user' AND {TYPED})"
        ),
        params![prompt_id],
        |row| row.get(0),
    )?;
    if !typed {
        return Ok(None);
    }
    // Every assistant row from the prompt to the reply: the window has no other message between them.
    let mut texts = conn.prepare(
        "SELECT text FROM session_messages WHERE session_file = ?1 AND role = 'assistant' \
         AND id > ?2 AND id <= ?3 ORDER BY id",
    )?;
    let reply_text = texts
        .query_map(params![session_file, prompt_id, reply_id], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .join("\n\n");
    Ok(Some(Turn {
        reply_id,
        reply_entry,
        reply_ms,
        reply_text,
        prompt_id,
        prompt_entry,
        prompt_text,
        prompt_nz,
        prompt_label,
        prompt_provenance,
        prompt_checked,
    }))
}

/// The open asks and complaints that name the message `prompt_id` and that neither the reply
/// `reply_entry` nor one newer than `reply_ms` has mapped, the earliest first.
fn open_asks(
    conn: &Connection,
    prompt_id: i64,
    reply_entry: &str,
    reply_ms: i64,
) -> Result<Vec<(i64, String)>> {
    let mut statement = conn.prepare(
        "SELECT id, text FROM user_asks WHERE kind IN ('ask', 'complaint', 'question', 'decision', 'other') AND status = 'open' AND \
         instr(',' || replace(msg_ids, ' ', '') || ',', ',' || ?1 || ',') > 0 AND \
         (outcome_reply IS NULL OR (outcome_reply != ?2 AND outcome_ms <= ?3)) ORDER BY id",
    )?;
    let rows = statement.query_map(
        params![prompt_id.to_string(), reply_entry, reply_ms],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The tool calls the turn made, one line each, in the order the model made them: the file position
/// (`seq`) of each row, not its id. A batch writes its tool rows after every message row of the batch,
/// so an id bound would drop the calls of a turn ingested with its reply. `seq` repeats after a
/// rewind, so the rows are also bounded by id: only rows written after the message they follow count.
fn tool_lines(
    conn: &Connection,
    session_file: &str,
    after_id: i64,
    before_id: i64,
) -> Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT tool, command FROM session_messages \
         WHERE session_file = ?1 AND role = 'tool' AND tool IS NOT NULL AND id > ?2 \
         AND seq > (SELECT seq FROM session_messages WHERE id = ?2) \
         AND seq < (SELECT seq FROM session_messages WHERE id = ?3) ORDER BY seq, id",
    )?;
    let rows = statement.query_map(params![session_file, after_id, before_id], |row| {
        let tool: Option<String> = row.get(0)?;
        let command: Option<String> = row.get(1)?;
        Ok(format!(
            "{}: {}",
            tool.unwrap_or_default(),
            command.unwrap_or_default()
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The newest of `lines`, joined by newlines, as many as fit in `budget` characters. The oldest
/// lines go first.
fn newest_lines(lines: &[String], budget: usize) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0;
    for line in lines.iter().rev() {
        let added = line.chars().count() + usize::from(!kept.is_empty());
        if used + added > budget {
            // The newest call alone is longer than the budget: its end is kept, so the judge still
            // sees that a call was made.
            if kept.is_empty() && budget > 0 {
                let chars = line.chars().count();
                return line.chars().skip(chars.saturating_sub(budget)).collect();
            }
            break;
        }
        used += added;
        kept.push(line);
    }
    kept.reverse();
    kept.join("\n")
}

/// `text` cut to `max_chars` characters, keeping its first and its last characters, so the first reply
/// and the newest text both reach the judge.
fn keep_ends(text: &str, max_chars: usize) -> String {
    let chars = text.chars().count();
    if chars <= max_chars {
        return text.to_owned();
    }
    let head = max_chars / 2;
    let tail = max_chars - head;
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(chars - tail).collect();
    format!("{start}\n...\n{end}")
}

/// The first `max_chars` characters of `text`.
fn cut(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

