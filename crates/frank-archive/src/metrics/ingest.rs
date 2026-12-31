//! Ingests the session journal into the metrics index: one `call` row per journaled attempt, the `tool_call` and `event` rows of each session,
//! and the `prompt_block` rows of each frozen system prompt. A session file that only grew is read from its checkpoint's byte offset:
//! `ingest_appended` parses the appended range and writes its rows. A tool result whose call came in an earlier range takes the call's
//! argument size from `pending_call`, which each pass keeps for the calls still awaiting a result. Any other change is read whole by
//! `ingest_session`, which also records the offset for the next pass.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::bail;
use frank_types::{AssistantContent, Message, ToolResultMessage, UserContent};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Serialize;

use crate::metrics::copies::{is_copied, write_call};
use crate::metrics::refusal::{is_aborted, is_refusal};
use crate::metrics::usage_turn::call_turns;
use crate::metrics::{rollup, schema};
use crate::session_archive::{self as archive, Checkpoint};
use crate::session_search::modified_ms;
use frank_session::session::SessionManager;
use frank_session::session::entries::{CallEntry, SessionEntry, SessionMessageEntry};
use frank_session::session::store::{millis_from_iso8601, read_header};

const CALL_UPSERT: &str = r#"
INSERT INTO call (
  session_id, entry_id, parent_id, ts_ms, lane, role, purpose, provider, api, account,
  model_requested, model_served, chain, hop, attempt,
  input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cache_write_1h_tokens,
  reasoning_tokens, total_tokens, cost_nano, cost_source, outcome, http_status, rate_limit,
  error_class, stop_reason, request_start_ms, first_token_ms, first_output_ms, done_ms,
  context_used, context_limit, prompt_fingerprint, copied, turn_id, machine, billed
) VALUES (
  ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
  ?11, ?12, ?13, ?14, ?15,
  ?16, ?17, ?18, ?19, ?20,
  ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28,
  ?29, ?30, ?31, ?32, ?33, ?34, ?35, ?36, ?37, ?38, ?39, ?40
)
ON CONFLICT(session_id, entry_id) DO UPDATE SET
  parent_id = excluded.parent_id, ts_ms = excluded.ts_ms,
  lane = CASE WHEN excluded.machine IS NULL AND call.machine IS NOT NULL THEN call.lane
    ELSE excluded.lane END,
  role = excluded.role,
  purpose = excluded.purpose, provider = excluded.provider, api = excluded.api,
  account = excluded.account, model_requested = excluded.model_requested,
  model_served = excluded.model_served, chain = excluded.chain, hop = excluded.hop,
  attempt = excluded.attempt, input_tokens = excluded.input_tokens,
  output_tokens = excluded.output_tokens, cache_read_tokens = excluded.cache_read_tokens,
  cache_write_tokens = excluded.cache_write_tokens,
  cache_write_1h_tokens = excluded.cache_write_1h_tokens,
  reasoning_tokens = excluded.reasoning_tokens, total_tokens = excluded.total_tokens,
  cost_nano = COALESCE(excluded.cost_nano, call.cost_nano),
  cost_source = CASE WHEN excluded.cost_nano IS NOT NULL THEN excluded.cost_source
                    WHEN call.cost_nano IS NOT NULL THEN call.cost_source
                    ELSE excluded.cost_source END,
  outcome = excluded.outcome, http_status = excluded.http_status,
  rate_limit = excluded.rate_limit,
  error_class = excluded.error_class, stop_reason = excluded.stop_reason,
  request_start_ms = excluded.request_start_ms, first_token_ms = excluded.first_token_ms,
  first_output_ms = excluded.first_output_ms,
  done_ms = excluded.done_ms, context_used = excluded.context_used,
  context_limit = excluded.context_limit, prompt_fingerprint = excluded.prompt_fingerprint,
  copied = excluded.copied, turn_id = excluded.turn_id,
  machine = COALESCE(excluded.machine, call.machine),
  billed = COALESCE(excluded.billed, call.billed)
"#;

const CHECKPOINT_UPSERT: &str = r#"
INSERT INTO ingest (
  session_id, file_size, last_entry_id, ingested_at_ms, schema_version, structure_revision,
  parsed_bytes, head_hash, tail_hash, user_turns
)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
ON CONFLICT(session_id) DO UPDATE SET
  file_size = excluded.file_size, last_entry_id = excluded.last_entry_id,
  ingested_at_ms = excluded.ingested_at_ms, schema_version = excluded.schema_version,
  structure_revision = excluded.structure_revision, parsed_bytes = excluded.parsed_bytes,
  head_hash = excluded.head_hash, tail_hash = excluded.tail_hash, user_turns = excluded.user_turns
"#;

const PENDING_UPSERT: &str = r#"
INSERT INTO pending_call (session_id, tool_call_id, args_bytes, command_class)
VALUES (?1, ?2, ?3, ?4)
ON CONFLICT(session_id, tool_call_id) DO UPDATE SET
  args_bytes = excluded.args_bytes, command_class = excluded.command_class
"#;

const TOOL_CALL_INSERT: &str = r#"
INSERT INTO tool_call (
  session_id, entry_id, tool_call_id, name, started_ms, duration_ms, is_error, args_bytes,
  result_bytes, child_session_id, command_class, error_text, refused
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
"#;

const EVENT_INSERT: &str = r#"
INSERT INTO event (session_id, entry_id, kind, tokens_before, tokens_after, model)
VALUES (?1, ?2, ?3, ?4, ?5, ?6)
"#;

const PROMPT_BLOCK_INSERT: &str =
    "INSERT OR IGNORE INTO prompt_block (fingerprint, block, sha, bytes) VALUES (?1, ?2, ?3, ?4)";

/// Whether the index already holds the journal file of `session_id` at `file_size` bytes under the current structure revision, so a caller
/// that knows the file is unchanged can skip reading it. A file that grew is not current; `ingest_appended` reads only its appended range.
pub(crate) fn is_current(
    conn: &Connection,
    session_id: &str,
    file_size: i64,
) -> anyhow::Result<bool> {
    let recorded: Option<(Option<i64>, Option<i64>)> = conn
        .query_row(
            "SELECT file_size, structure_revision FROM ingest WHERE session_id = ?1",
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(recorded == Some((Some(file_size), Some(schema::STRUCTURE_REVISION))))
}

/// The bytes a read of `session_id`'s journal at `file_size` bytes consumes. A checkpoint at the current structure revision with an offset
/// reads only the range past the offset (`ingest_appended`); any other checkpoint, or none, reads the whole file. A budget charges this.
/// A checkpoint whose head or tail hash no longer matches is read whole too, but that needs the file's bytes to see, so it is charged
/// the range past the offset here (documented limit).
pub(crate) fn read_cost(conn: &Connection, session_id: &str, file_size: u64) -> anyhow::Result<u64> {
    let recorded: Option<(Option<i64>, Option<i64>)> = conn
        .query_row(
            "SELECT parsed_bytes, structure_revision FROM ingest WHERE session_id = ?1",
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match recorded {
        Some((Some(bytes), Some(revision)))
            if revision == schema::STRUCTURE_REVISION
                && u64::try_from(bytes).is_ok_and(|bytes| bytes <= file_size) =>
        {
            file_size - u64::try_from(bytes).unwrap_or_default()
        }
        _ => file_size,
    })
}

/// Writes one session file's rows by a whole parse, unless its size, last entry id and structure revision match its checkpoint. `path` is
/// the file `manager` read. `sessions` is every session under the walk's root, which names a fork's parent. Returns the call rows written,
/// or `None` when the checkpoint matched. A file that moved is read whole here; a file that only grew is read from its offset by
/// `ingest_appended`, which the caller tries first.
pub(crate) fn ingest_session(
    conn: &Connection,
    manager: &SessionManager,
    path: &Path,
    sessions: &BTreeMap<PathBuf, SessionRef>,
    file_size: i64,
    error_text_max_bytes: u64,
    parsed: &mut crate::index::ParseCount,
) -> anyhow::Result<Option<usize>> {
    let session_id = manager.header().id.clone();
    let last_entry_id = manager.entries()?.last().map(|entry| entry.id().to_owned());
    let checkpoint: Option<(Option<i64>, Option<String>, Option<i64>)> = conn
        .query_row(
            "SELECT file_size, last_entry_id, structure_revision FROM ingest WHERE session_id = ?1",
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let fresh = (Some(file_size), last_entry_id.clone(), Some(schema::STRUCTURE_REVISION));
    if checkpoint == Some(fresh) {
        return Ok(None);
    }
    let parent_entries = parent_entry_ids(sessions, manager.header().parent_session.as_deref(), parsed)?;
    if std::env::var_os("FRANK_METRICS_READ_COUNTER").is_some() {
        return record_entries(conn, &session_id, manager, parent_entries.as_ref()).map(Some);
    }
    write_session(conn, &session_id, manager, path, parent_entries.as_ref(), file_size, last_entry_id, error_text_max_bytes).map(Some)
}

/// The counted path of `ingest_session`: indexes each call through `record_call`, so each call reads only its own row. It writes no
/// checkpoint and no tool or event rows. A checkpoint here would mark a call-only index complete, and the next run would skip the file.
/// The next run without the counter env ingests the file whole. It must not call `write_session`: that advances the rollup over every
/// call row, so the counter would no longer be one read per row.
fn record_entries(
    conn: &Connection,
    session_id: &str,
    manager: &SessionManager,
    parent_entries: Option<&BTreeSet<String>>,
) -> anyhow::Result<usize> {
    let entries = manager.entries()?;
    let lane = manager.header().lane.as_deref();
    let role = manager.header().role();
    let mut count = 0;
    for call_entry in call_entries(&entries) {
        if is_inherited(parent_entries, &call_entry.id) {
            continue;
        }
        if record_call(conn, session_id, lane, role, call_entry)? {
            count += 1;
        }
    }
    Ok(count)
}

/// One session file under the walk's root: the id its `parent_session` pointers name and the path to read it from.
pub(crate) struct SessionRef {
    pub id: String,
    pub path: PathBuf,
}

fn parent_entry_ids(
    sessions: &BTreeMap<PathBuf, SessionRef>,
    parent: Option<&str>,
    parsed: &mut crate::index::ParseCount,
) -> anyhow::Result<Option<BTreeSet<String>>> {
    let Some(parent) = parent else {
        return Ok(None);
    };
    let Some(info) = sessions.values().find(|s| s.id == parent) else {
        return Ok(None);
    };
    let manager = SessionManager::open_read_only(Path::new(&info.path))?;
    parsed.record(fs::metadata(&info.path)?.len());
    let entries = manager.entries()?;
    let ids: BTreeSet<String> = entries.iter().map(|entry| entry.id().to_owned()).collect();
    Ok(Some(ids))
}

fn call_entries<'a>(entries: &'a [Cow<'a, SessionEntry>]) -> impl Iterator<Item = &'a CallEntry> {
    entries.iter().filter_map(|entry| match &**entry {
        SessionEntry::Call(call) => Some(call),
        _ => None,
    })
}

/// Rewrites one session file's rows in one `IMMEDIATE` transaction: it upserts the call rows and drops the ones the file no longer holds,
/// replaces the `tool_call` and `event` rows, writes the checkpoint with the offset the parse ended at, and advances the rollup, so the
/// rollup snapshot and its advance see the same rows. Returns the call rows written.
fn write_session(
    conn: &Connection,
    session_id: &str,
    manager: &SessionManager,
    path: &Path,
    parent_entries: Option<&BTreeSet<String>>,
    file_size: i64,
    last_entry_id: Option<String>,
    error_text_max_bytes: u64,
) -> anyhow::Result<usize> {
    let entries = manager.entries()?;
    let mtime_ms = modified_ms(&fs::metadata(path)?);
    let (parsed_bytes, head_hash, tail_hash) =
        archive::checkpoint_position(path, mtime_ms, file_size)?
            .map_or((None, None, None), |(end, head, tail)| {
                (Some(end), Some(head), Some(tail))
            });
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let lane = manager.header().lane.as_deref();
    let role = manager.header().role();
    let mut kept = Vec::new();
    let cutoff = rollup::stored_cutoff(conn)?;
    let rollup_before = rollup::snapshot(&tx, session_id)?;
    let mut turns = 0_i64;
    for (call_entry, turn) in call_turns(&entries, &mut turns) {
        if parent_entries.is_some_and(|ids| ids.contains(&call_entry.id)) { continue; }
        // A prune's cutoff survives a rebuild. A journal line older than it is not written back.
        let ts_ms = i64::try_from(millis_from_iso8601(&call_entry.timestamp))?;
        if cutoff > 0 && ts_ms < cutoff {
            continue;
        }
        if write_call(&tx, session_id, lane, role, None, call_entry, turn)? {
            kept.push(call_entry.id.as_str());
        }
    }
    stamp_trigger(&tx, session_id, manager.header().trigger.map(|trigger| trigger.as_str()))?;
    tx.execute(
        "DELETE FROM call WHERE session_id = ?1 AND entry_id NOT IN (SELECT value FROM json_each(?2))",
        params![session_id, serde_json::to_string(&kept)?],
    )?;
    tx.execute("DELETE FROM tool_call WHERE session_id = ?1", params![session_id])?;
    write_tool_calls(
        &tx,
        session_id,
        &entries,
        parent_entries,
        &owned_args(&entries)?,
        cutoff,
        error_text_max_bytes,
    )?;
    tx.execute("DELETE FROM event WHERE session_id = ?1", params![session_id])?;
    let session_survives = session_survives_cutoff(&tx, session_id, cutoff)?;
    if session_survives {
        write_events(&tx, session_id, &entries, parent_entries)?;
    }
    write_prompt_blocks(&tx, &entries, parent_entries, cutoff)?;
    if session_survives {
        pending_write(&tx, session_id, &entries, true)?;
    } else {
        tx.execute("DELETE FROM pending_call WHERE session_id = ?1", params![session_id])?;
    }
    let ingested_at_ms = i64::try_from(frank_types::now_ms())?;
    tx.execute(
        CHECKPOINT_UPSERT,
        params![
            session_id,
            file_size,
            last_entry_id,
            ingested_at_ms,
            schema::SCHEMA_VERSION,
            schema::STRUCTURE_REVISION,
            parsed_bytes,
            head_hash,
            tail_hash,
            turns,
        ],
    )?;
    rollup::advance(&tx, session_id, &rollup_before)?;
    tx.commit()?;
    Ok(kept.len())
}

/// Gives a session's own calls the trigger its header names. Copied rows are left out: that header
/// names the copying session's trigger, not the child's. `CALL_UPSERT` does not name the column, so
/// the live sink's upsert keeps a stamped value, and a live row is stamped at the next catch-up,
/// which `frank usage` always runs.
fn stamp_trigger(tx: &Connection, session_id: &str, trigger: Option<&str>) -> anyhow::Result<()> {
    let Some(trigger) = trigger else { return Ok(()); };
    tx.prepare_cached(
        "UPDATE call SET \"trigger\" = ?1 WHERE session_id = ?2 AND copied = 0 AND \"trigger\" IS NULL",
    )?
    .execute(params![trigger, session_id])?;
    Ok(())
}

/// An `ingest` row as `ingest_appended` reads it: the offset, its two hashes, the structure revision and the last entry id.
type CheckpointRow = (
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<i64>,
);

/// The session's `ingest` row, `None` when the index has none.
fn checkpoint_row(conn: &Connection, session_id: &str) -> anyhow::Result<Option<CheckpointRow>> {
    Ok(conn
        .query_row(
            "SELECT parsed_bytes, head_hash, tail_hash, structure_revision, last_entry_id, user_turns \
             FROM ingest WHERE session_id = ?1",
            params![session_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?)
}

/// Writes the rows of the bytes a session file gained past its checkpoint offset, without reading the rest of the file. Returns the call
/// rows written, or `None` when the whole file must be parsed instead, and nothing is written then. That is when the checkpoint has no
/// offset, its structure revision is stale, the head or tail of the file no longer matches the offset, or an appended tool result's call
/// is in neither the appended entries nor `pending_call` (the index never saw it). Fork parents: no parent entries are passed. A fork's
/// copied lines are written when the fork is created, the fork's first whole parse already excludes them, and an appended entry is the
/// fork's own, so it is always counted.
pub(crate) fn ingest_appended(
    conn: &Connection,
    path: &Path,
    session_id: &str,
    file_size: i64,
    error_text_max_bytes: u64,
    parsed: &mut crate::index::ParseCount,
) -> anyhow::Result<Option<usize>> {
    loop {
        let row = checkpoint_row(conn, session_id)?;
        let Some((Some(parsed_bytes), Some(head_hash), Some(tail_hash), Some(revision), last_entry_id, Some(user_turns))) = row.clone() else { return Ok(None); };
        if revision != schema::STRUCTURE_REVISION { return Ok(None); }
        // `appended_entries_shared` reads only the offset and the two hashes of its checkpoint.
        let checkpoint = Checkpoint {
            workspace: String::new(),
            session_id: session_id.to_owned(),
            name: String::new(),
            seq: 0,
            parsed_bytes,
            head_hash,
            tail_hash,
            roles: String::new(),
            turn: "unknown".to_owned(),
        };
        let Ok((mut file, decoded_len)) = archive::open_transcript(path) else {
            return Ok(None);
        };
        let Some((appended, reused)) =
            archive::appended_entries_shared(&mut *file, path, &checkpoint, decoded_len)?
        else {
            return Ok(None);
        };
        let entries: Vec<Cow<'_, SessionEntry>> = appended.entries.iter().map(Cow::Borrowed).collect();
        let mut args_by_call = owned_args(&entries)?;
        let Some(header) = read_header(path) else { return Ok(None); };
        let lane = header.lane.as_deref();
        let role = header.role();
        let new_parsed = checkpoint.parsed_bytes + i64::try_from(appended.consumed)?;
        let (head, tail) = archive::position_hashes(&mut file, u64::try_from(new_parsed)?)?;
        let last_entry_id = entries
            .last()
            .map(|entry| entry.id().to_owned())
            .or(last_entry_id);
        // The file is parsed before the write lock is taken, so other writers do not wait for the parse.
        // Rows are written only if the checkpoint under the lock is the one the parse started from, so a
        // second pass over one file appends nothing twice.
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        // Another pass stored a new checkpoint during the parse: parse again from its offset.
        if checkpoint_row(&tx, session_id)? != row {
            continue;
        }
        // A file that shrank while it was read holds other bytes than the ones parsed.
        if fs::metadata(path)?.len() < u64::try_from(file_size)? {
            return Ok(None);
        }
        for result_id in result_ids(&entries) {
            if args_by_call.contains_key(result_id) {
                continue;
            }
            let pending: Option<(i64, Option<String>)> = tx
                .query_row(
                    "SELECT args_bytes, command_class FROM pending_call \
                     WHERE session_id = ?1 AND tool_call_id = ?2",
                    params![session_id, result_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((bytes, command_class)) = pending else { return Ok(None); };
            args_by_call.insert(result_id.to_owned(), CallArgs { bytes, command_class });
        }
        let rollup_before = rollup::snapshot(&tx, session_id)?;
        let cutoff = rollup::stored_cutoff(conn)?;
        let mut calls = 0;
        let mut turns = user_turns;
        for (call_entry, turn) in call_turns(&entries, &mut turns) {
            let ts_ms = i64::try_from(millis_from_iso8601(&call_entry.timestamp))?;
            if cutoff > 0 && ts_ms < cutoff {
                continue;
            }
            if write_call(&tx, session_id, lane, role, None, call_entry, turn)? {
                calls += 1;
            }
        }
        stamp_trigger(&tx, session_id, header.trigger.map(|trigger| trigger.as_str()))?;
        write_tool_calls(
            &tx,
            session_id,
            &entries,
            None,
            &args_by_call,
            cutoff,
            error_text_max_bytes,
        )?;
        let session_survives = session_survives_cutoff(&tx, session_id, cutoff)?;
        if session_survives { write_events(&tx, session_id, &entries, None)?; }
        write_prompt_blocks(&tx, &entries, None, cutoff)?;
        if session_survives { pending_write(&tx, session_id, &entries, false)?; }
        let ingested_at_ms = i64::try_from(frank_types::now_ms())?;
        tx.execute(
            CHECKPOINT_UPSERT,
            params![
                session_id,
                file_size,
                last_entry_id,
                ingested_at_ms,
                schema::SCHEMA_VERSION,
                schema::STRUCTURE_REVISION,
                new_parsed,
                head,
                tail,
                turns,
            ],
        )?;
        rollup::advance(&tx, session_id, &rollup_before)?;
        tx.commit()?;
        if !reused {
            parsed.bytes += appended.consumed;
        }
        return Ok(Some(calls));
    }
}

/// What a tool call's entry says about its result: the argument size, and the command class of a bash
/// call.
#[derive(Clone, Debug)]
struct CallArgs {
    bytes: i64,
    command_class: Option<String>,
}

/// The argument size and command class of every tool call in `entries`, by call id.
fn owned_args(entries: &[Cow<'_, SessionEntry>]) -> anyhow::Result<BTreeMap<String, CallArgs>> {
    Ok(tool_call_args_bytes(entries)?
        .into_iter()
        .map(|(id, args)| (id.to_owned(), args))
        .collect())
}

/// The call ids of the tool results in `entries`.
fn result_ids<'a>(entries: &'a [Cow<'a, SessionEntry>]) -> impl Iterator<Item = &'a str> {
    message_entries(entries).filter_map(|message| match &message.message {
        Message::ToolResult(result) => Some(result.tool_call_id.as_str()),
        _ => None,
    })
}

/// Keeps `pending_call` in step with `entries`: every call in them that has no result there gets its
/// argument size, and the rows of the results in them are dropped. `replace` clears the session's rows
/// first, for a whole parse that rewrites every row.
fn pending_write(
    conn: &Connection,
    session_id: &str,
    entries: &[Cow<'_, SessionEntry>],
    replace: bool,
) -> anyhow::Result<()> {
    if replace {
        conn.execute("DELETE FROM pending_call WHERE session_id = ?1", params![session_id])?;
    }
    let results: BTreeSet<&str> = result_ids(entries).collect();
    let mut upsert = conn.prepare_cached(PENDING_UPSERT)?;
    for (call_id, args) in tool_call_args_bytes(entries)? {
        if !results.contains(call_id) {
            upsert.execute(params![session_id, call_id, args.bytes, args.command_class])?;
        }
    }
    let mut delete = conn
        .prepare_cached("DELETE FROM pending_call WHERE session_id = ?1 AND tool_call_id = ?2")?;
    for call_id in results {
        delete.execute(params![session_id, call_id])?;
    }
    Ok(())
}

/// A fork copies its parent's lines, so an entry the parent already holds is counted there.
fn is_inherited(parent_entries: Option<&BTreeSet<String>>, entry_id: &str) -> bool {
    parent_entries.is_some_and(|ids| ids.contains(entry_id))
}

fn message_entries<'a>(
    entries: &'a [Cow<'a, SessionEntry>],
) -> impl Iterator<Item = &'a SessionMessageEntry> {
    entries.iter().filter_map(|entry| match &**entry {
        SessionEntry::Message(message) => Some(message),
        _ => None,
    })
}

/// Counts the bytes a value serializes to, and keeps none of them.
struct ArgsCounter(usize);

impl std::io::Write for ArgsCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The byte length and command class of each tool call's arguments, keyed by the call's id.
fn tool_call_args_bytes<'a>(
    entries: &'a [Cow<'a, SessionEntry>],
) -> anyhow::Result<BTreeMap<&'a str, CallArgs>> {
    let mut args_by_call = BTreeMap::new();
    for message in message_entries(entries) {
        let Message::Assistant(reply) = &message.message else {
            continue;
        };
        for block in &reply.content {
            if let AssistantContent::ToolCall(call) = block {
                let mut counter = ArgsCounter(0);
                serde_json::to_writer(&mut counter, &call.arguments)?;
                let bytes = i64::try_from(counter.0)?;
                let command_class = archive::tool_rows::command_class(call).map(str::to_owned);
                args_by_call.insert(call.id.as_str(), CallArgs { bytes, command_class });
            }
        }
    }
    Ok(args_by_call)
}

/// The child a `task` result names, when the result holds exactly one child.
fn child_session_id(session_id: &str, result: &ToolResultMessage) -> Option<String> {
    if result.tool_name != frank_tool_api::names::TASK.as_str() {
        return None;
    }
    let results = result.details.as_ref()?.get("results")?.as_array()?;
    let [child] = results.as_slice() else {
        return None;
    };
    let label = child
        .get("id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            child
                .get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|name| !name.is_empty())
        })
        .or_else(|| child.get("agent").and_then(serde_json::Value::as_str))?;
    Some(format!("{session_id}#{label}"))
}

fn write_tool_calls(
    conn: &Connection,
    session_id: &str,
    entries: &[Cow<'_, SessionEntry>],
    parent_entries: Option<&BTreeSet<String>>,
    args_by_call: &BTreeMap<String, CallArgs>,
    cutoff: i64,
    error_text_max_bytes: u64,
) -> anyhow::Result<()> {
    let mut insert = conn.prepare_cached(TOOL_CALL_INSERT)?;
    for message in message_entries(entries) {
        let Message::ToolResult(result) = &message.message else {
            continue;
        };
        if is_inherited(parent_entries, &message.id) {
            continue;
        }
        // A result is stamped when its tool finished, so its start is that minus the duration.
        // With no duration, the finish time is the only age the row has; a null start never matches
        // a time predicate.
        let started_ms = int(match result.duration_ms {
            Some(duration) => result.timestamp.checked_sub(duration),
            None => Some(result.timestamp),
        })?;
        if cutoff > 0 && started_ms.is_some_and(|started| started < cutoff) {
            continue;
        }
        let args = args_by_call.get(result.tool_call_id.as_str());
        // A call whose name matches no registered tool is recorded as `(unregistered)`: it never ran bash.
        let command_class = args
            .and_then(|args| args.command_class.as_deref())
            .filter(|_| result.tool_name == "bash");
        // A result with no text has nothing to classify, so both columns stay NULL. The line is
        // classified as the tool wrote it, fence included, so outside text never matches an internal
        // abort or refusal line; only the stored line drops the fence.
        let (raw_line, mut error_line) = if result.is_error {
            let (raw, stored) = error_lines(&result.content);
            (raw, Some(stored).filter(|line| !line.is_empty()))
        } else {
            (String::new(), None)
        };
        // Classified before the cut, so a small bound cannot turn an abort or a refusal into a
        // failure. An aborted call neither succeeded nor failed: `is_error` and `refused` stay NULL.
        let aborted = error_line.is_some() && is_aborted(&raw_line);
        let is_error = (!aborted).then_some(i64::from(result.is_error));
        let refused = (error_line.is_some() && !aborted).then(|| {
            is_refusal(
                &result.tool_name,
                &raw_line,
                result.duration_ms.is_some(),
                result.details.as_ref(),
            )
        });
        if let Some(line) = &mut error_line {
            truncate_on_char(line, error_text_max_bytes);
        }
        insert.execute(params![
            session_id,
            message.id,
            result.tool_call_id,
            result.tool_name,
            started_ms,
            int(result.duration_ms)?,
            is_error,
            args.map(|args| args.bytes),
            i64::try_from(serde_json::to_vec(&result.content)?.len())?,
            child_session_id(session_id, result),
            command_class,
            error_line,
            refused,
        ])?;
    }
    Ok(())
}

/// A failed tool result's first text line twice: as the tool wrote it, and as stored. Only text
/// blocks count. An outside result's untrusted-content tags are dropped for the stored line only, so
/// it is the error itself and not the opening tag.
fn error_lines(content: &[UserContent]) -> (String, String) {
    let text = content
        .iter()
        .filter_map(|block| match block {
            UserContent::Text(text) => Some(text.text.as_str()),
            UserContent::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let raw = first_line(&text).to_owned();
    let stored = match frank_tool_api::card::without_untrusted_tags(&text) {
        Some(untagged) => first_line(&untagged).to_owned(),
        None => raw.clone(),
    };
    (raw, stored)
}

/// The first line of `text`, with a carriage return that ends it dropped.
fn first_line(text: &str) -> &str {
    let line = text.split('\n').next().unwrap_or_default();
    line.strip_suffix('\r').unwrap_or(line)
}

/// Cuts `line` to at most `max_bytes` on a character boundary.
fn truncate_on_char(line: &mut String, max_bytes: u64) {
    let mut end = line
        .len()
        .min(usize::try_from(max_bytes).unwrap_or(usize::MAX));
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    line.truncate(end);
}

/// Whether any call row for `session_id` survives `cutoff`, read from the actual `call` table:
/// a copied call writes no row, so it must not count. With no cutoff every session survives.
fn session_survives_cutoff(
    conn: &Connection,
    session_id: &str,
    cutoff: i64,
) -> anyhow::Result<bool> {
    if cutoff == 0 {
        return Ok(true);
    }
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM call WHERE session_id = ?1 AND ts_ms >= ?2)",
        params![session_id, cutoff],
        |row| row.get(0),
    )?)
}

/// Writes the blocks of each system prompt a session froze, under its fingerprint. A block already
/// written under that fingerprint is kept: the same fingerprint always holds the same blocks.
fn write_prompt_blocks(
    conn: &Connection,
    entries: &[Cow<'_, SessionEntry>],
    parent_entries: Option<&BTreeSet<String>>,
    cutoff: i64,
) -> anyhow::Result<()> {
    let mut insert = conn.prepare_cached(PROMPT_BLOCK_INSERT)?;
    for entry in entries {
        if is_inherited(parent_entries, entry.id()) {
            continue;
        }
        let SessionEntry::SystemPrompt(prompt) = &**entry else {
            continue;
        };
        if cutoff > 0 {
            let kept: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM call WHERE prompt_fingerprint = ?1 AND ts_ms >= ?2)",
                params![prompt.fingerprint, cutoff],
                |row| row.get(0),
            )?;
            if !kept {
                continue;
            }
        }
        for block in &prompt.blocks {
            insert.execute(params![
                prompt.fingerprint,
                block.name,
                block.sha,
                i64::try_from(block.bytes)?,
            ])?;
        }
    }
    Ok(())
}

fn write_events(
    conn: &Connection,
    session_id: &str,
    entries: &[Cow<'_, SessionEntry>],
    parent_entries: Option<&BTreeSet<String>>,
) -> anyhow::Result<()> {
    let mut insert = conn.prepare_cached(EVENT_INSERT)?;
    for entry in entries {
        if is_inherited(parent_entries, entry.id()) {
            continue;
        }
        let (kind, tokens_before, tokens_after, model) = match &**entry {
            SessionEntry::Compaction(compaction) => (
                "compaction",
                Some(i64::try_from(compaction.tokens_before)?),
                int(compaction.tokens_after)?,
                None,
            ),
            SessionEntry::ModelChange(change) => ("model_change", None, None, Some(change.model_id.as_str())),
            SessionEntry::ThinkingLevelChange(_) => ("thinking_level", None, None, None),
            SessionEntry::Message(_)
            | SessionEntry::Call(_)
            | SessionEntry::SessionInfo(_)
            | SessionEntry::Label(_)
            | SessionEntry::RequestEnvelope(_)
            | SessionEntry::BashExecution(_)
            | SessionEntry::BranchSummary(_)
            | SessionEntry::Goal(_)
            | SessionEntry::Asks(_)
            | SessionEntry::BriefAmend(_)
            | SessionEntry::FixedContextNote(_)
            | SessionEntry::SystemPrompt(_)
            | SessionEntry::Unknown(_) => {
                continue;
            }
        };
        insert.execute(params![
            session_id,
            entry.id(),
            kind,
            tokens_before,
            tokens_after,
            model,
        ])?;
    }
    Ok(())
}
/// Indexes a journaled call and updates the rollup in the same transaction. Returns whether the row
/// was written: a copy whose origin is already indexed is not. The caller owns `conn`; this function
/// does not open or close a connection.
pub fn record_call(
    conn: &Connection,
    session_id: &str,
    lane: Option<&str>,
    role: Option<&str>,
    entry: &CallEntry,
) -> anyhow::Result<bool> {
    record_call_from(conn, session_id, lane, role, None, entry)
}

/// `record_call` for a call a peer machine made through this machine's relay. `machine` names that
/// peer and is `None` for a call this machine made itself.
pub fn record_call_from(
    conn: &Connection,
    session_id: &str,
    lane: Option<&str>,
    role: Option<&str>,
    machine: Option<&str>,
    entry: &CallEntry,
) -> anyhow::Result<bool> {
    rollup::ensure_generation(conn)?;
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let before = rollup::snapshot_entry(&tx, session_id, &entry.id)?;
    let written = write_call(&tx, session_id, lane, role, machine, entry, None)?;
    rollup::advance_entry(&tx, session_id, &entry.id, &before)?;
    tx.commit()?;
    Ok(written)
}

/// Writes one call row. `lane` and `role` are the lane the session runs in and the seat it runs as,
/// which its own entries never carry. `role` is NULL when the session names no seat. `copied` is
/// whether the entry is a copy of another session's call. `turn` is the call's turn, NULL when the walk
/// that wrote it had no chain of messages (the counter path). `billed` is the row's billing basis
/// (`call.billed` or a paired relay row's), NULL when neither knows it.
pub(super) fn upsert_call(
    conn: &Connection,
    session_id: &str,
    lane: Option<&str>,
    role: Option<&str>,
    machine: Option<&str>,
    entry: &CallEntry,
    turn: Option<i64>,
    billed: Option<i64>,
) -> anyhow::Result<()> {
    let call = &entry.call;
    let usage = &call.usage;
    let timing = &call.timing;
    let context = &call.context;
    let ts_ms = i64::try_from(millis_from_iso8601(&entry.timestamp))?;
    conn.prepare_cached(CALL_UPSERT)?.execute(params![
        session_id,
        entry.id,
        entry.parent_id,
        ts_ms,
        lane,
        role,
        name_of(&call.purpose)?,
        call.provider,
        call.api,
        known_label(call.account.as_deref()),
        call.model_requested,
        known_label(call.model_served.as_deref()),
        call.chain,
        call.hop.map(i64::from),
        i64::from(call.attempt),
        int(usage.input)?,
        int(usage.output)?,
        int(usage.cache_read)?,
        int(usage.cache_write)?,
        int(usage.cache_write_1h)?,
        int(usage.reasoning)?,
        int(usage.total_tokens)?,
        call.cost.map(|cost| cost.0),
        name_of(&call.cost_source)?,
        name_of(&call.outcome)?,
        call.http_status.map(i64::from),
        call.rate_limit.as_deref(),
        call.error_class.as_ref().map(name_of).transpose()?,
        call.stop_reason.as_ref().map(name_of).transpose()?,
        int(timing.request_start_ms)?,
        int(timing.first_token_ms)?,
        int(timing.first_output_ms)?,
        int(timing.done_ms)?,
        int(context.used)?,
        context.limit.map(i64::from),
        call.prompt_fingerprint.as_deref(),
        is_copied(entry),
        turn,
        machine,
        billed,
    ])?;
    Ok(())
}

/// An empty label is unknown, so the call row holds NULL for it, as the rollup's stored `''` reads back.
fn known_label(label: Option<&str>) -> Option<&str> {
    label.filter(|label| !label.is_empty())
}

fn int(value: Option<u64>) -> anyhow::Result<Option<i64>> {
    Ok(value.map(i64::try_from).transpose()?)
}

/// The serde wire name of a journal enum, so the index cannot drift from the journal's names.
fn name_of<T: Serialize>(value: &T) -> anyhow::Result<String> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(name) => Ok(name),
        other => bail!("expected a string wire name, got {other}"),
    }
}

