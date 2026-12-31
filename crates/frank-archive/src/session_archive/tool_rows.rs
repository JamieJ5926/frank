use super::lane_run::parsed_ms;
use super::*;

/// The review row is fixed at 160 characters: the `command` of a tool-call row keeps this many, for
/// every call but `read`, whose arguments are kept whole.
const ARG_CHARS: usize = 160;

/// One tool call of a session, written as a `tool` message row: the call's tool and its command (see
/// `tool_command`), keyed by `tool:<call id>`.
pub(super) struct ToolRow {
    seq: i64,
    timestamp_ms: i64,
    entry_id: String,
    tool: String,
    command: String,
}

/// Writes one `tool` row per tool call of the lane. A row the archive already holds keeps its
/// `entry_id` and takes the lane, seat and command this pass computed, so a record that arrives
/// after the `session:` fallback does not leave the old identity in place. A transcript that is
/// not the archived copy (no `archived_file` row) is skipped, so search's join can see every row
/// this writes. Returns how many rows this pass inserted or corrected.
pub(super) fn insert_tool_rows(tx: &Transaction<'_>, run: &LaneRun) -> anyhow::Result<usize> {
    let held: i64 = tx.query_row(
        "SELECT COUNT(*) FROM archived_file WHERE path = ?1",
        params![&run.transcript],
        |row| row.get(0),
    )?;
    if held == 0 {
        return Ok(0);
    }
    write_tool_rows(
        tx,
        &run.transcript,
        &run.workspace,
        &run.source,
        Some(run.lane.as_str()),
        run.seat.as_deref(),
        &run.tool_rows,
    )
}

/// Writes one `tool` row per tool call of a transcript, each `INSERT` or, on `(session_file,
/// entry_id)`, an update of the row the archive already holds: it takes the lane, seat and command this
/// pass computed, so a later pass can fill an empty command. A root transcript passes no lane or seat.
/// Returns how many rows were inserted or corrected.
pub(super) fn write_tool_rows(
    tx: &Transaction<'_>,
    file: &str,
    workspace: &str,
    source: &str,
    lane: Option<&str>,
    seat: Option<&str>,
    rows: &[ToolRow],
) -> anyhow::Result<usize> {
    let floor = tool_prune::stored_floor(tx)?;
    let mut added = 0;
    for row in rows {
        // A row older than the last prune's cutoff is one the prune deleted: it is not written again, except
        // a call that changes a file, which the prune keeps (`keeps_path`).
        if row.timestamp_ms < floor && !keeps_path(&row.tool) {
            continue;
        }
        let text = format!("{}\n{}", row.tool, row.command);
        added += tx
            .prepare_cached(
                "INSERT INTO session_messages \
                 (workspace, session_file, seq, timestamp_ms, role, text, model, source, entry_id, \
                 lane, seat, tool, command) \
                 VALUES (?1, ?2, ?3, ?4, 'tool', ?5, NULL, ?6, ?7, ?8, ?9, ?10, ?11) \
                 ON CONFLICT(session_file, entry_id) DO UPDATE SET \
                 lane = excluded.lane, seat = excluded.seat, tool = excluded.tool, \
                 command = excluded.command, text = excluded.text, role = excluded.role \
                 WHERE session_messages.lane IS NOT excluded.lane \
                    OR session_messages.seat IS NOT excluded.seat \
                    OR session_messages.command IS NOT excluded.command",
            )?
            .execute(params![
                workspace,
                file,
                row.seq,
                row.timestamp_ms,
                &text,
                source,
                &row.entry_id,
                lane,
                seat,
                &row.tool,
                &row.command,
            ])?;
    }
    Ok(added)
}

/// The tool calls the assistant replies of `entries` make, by call id.
pub(super) fn calls_by_id<E: Borrow<SessionEntry>>(entries: &[E]) -> HashMap<&str, &ToolCall> {
    let mut calls = HashMap::new();
    for entry in entries {
        let entry: &SessionEntry = entry.borrow();
        let SessionEntry::Message(entry) = entry else {
            continue;
        };
        let Message::Assistant(reply) = &entry.message else {
            continue;
        };
        for block in &reply.content {
            if let AssistantContent::ToolCall(call) = block {
                calls.insert(call.id.as_str(), &**call);
            }
        }
    }
    calls
}

/// Whether a tool result of `entries` answers a call that is not among them.
pub(super) fn answers_unseen_call<E: Borrow<SessionEntry>>(entries: &[E]) -> bool {
    let calls = calls_by_id(entries);
    entries.iter().any(|entry| {
        let entry: &SessionEntry = entry.borrow();
        match entry {
            SessionEntry::Message(entry) => matches!(
                &entry.message,
                Message::ToolResult(result) if !calls.contains_key(result.tool_call_id.as_str())
            ),
            _ => false,
        }
    })
}

/// One `ToolRow` per tool result of `entries`, which hold the file's entries from `first_seq` on, as
/// `rows_from` numbers them. A result takes the command of the call it answers when that call is among
/// `entries`.
pub(super) fn tool_call_rows<E: Borrow<SessionEntry>>(
    entries: &[E],
    first_seq: usize,
) -> anyhow::Result<Vec<ToolRow>> {
    tool_rows_answering(&calls_by_id(entries), entries, first_seq)
}

/// `tool_call_rows` with the calls given: a result takes the command of its call in `calls`.
pub(super) fn tool_rows_answering<E: Borrow<SessionEntry>>(
    calls: &HashMap<&str, &ToolCall>,
    entries: &[E],
    first_seq: usize,
) -> anyhow::Result<Vec<ToolRow>> {
    let mut rows = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let entry: &SessionEntry = entry.borrow();
        let SessionEntry::Message(entry) = entry else {
            continue;
        };
        let Message::ToolResult(result) = &entry.message else {
            continue;
        };
        let call = calls.get(result.tool_call_id.as_str()).copied();
        rows.push(ToolRow {
            seq: i64::try_from(first_seq + index)?,
            timestamp_ms: parsed_ms(&entry.timestamp).unwrap_or(0),
            entry_id: format!("tool:{}", result.tool_call_id),
            tool: result.tool_name.clone(),
            command: tool_command(call),
        });
    }
    Ok(rows)
}

/// Writes the tool rows of the root transcripts of `sources` archived before tool rows existed. Each
/// such file is parsed once in full, then marked `tool_indexed`, so a later pass reads nothing for it.
/// A lane transcript writes no row here (the lane walk owns its rows): it is marked without a parse.
/// Files are taken in path order while their archived sizes fit `backfill_bytes`; the first is always
/// taken. A file that cannot be read now stays at 0, is reported, and is tried again on a later pass.
pub(super) fn backfill_root_tool_rows(
    conn: &Connection,
    sources: &[&str],
    backfill_bytes: u64,
    report: &mut Report,
) -> anyhow::Result<()> {
    let marks = vec!["?"; sources.len()].join(",");
    conn.execute(
        &format!(
            "UPDATE archived_file SET tool_indexed = 1 WHERE tool_indexed = 0 \
             AND source IN ({marks}) \
             AND EXISTS (SELECT 1 FROM lane_runs l WHERE l.transcript = archived_file.path)"
        ),
        params_from_iter(sources),
    )?;
    // archived_file_pending_path (open() creates it) covers this selection in path order; without the
    // hint the planner prefers archived_file_tool_pending on the source equality and sorts into a temp B-tree.
    let mut statement = conn.prepare(&format!(
        "SELECT path, source, workspace, size FROM archived_file INDEXED BY archived_file_pending_path \
         WHERE tool_indexed = 0 AND source IN ({marks}) ORDER BY path"
    ))?;
    let pending: Vec<(String, String, String, i64)> = statement
        .query_map(params_from_iter(sources), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    drop(statement);
    let mut used = 0_u64;
    for (file, source, workspace, size) in pending {
        let size = u64::try_from(size)?;
        // Only a file that was read charges the budget, so an unreadable one cannot hold the
        // backlog back. The first file a pass reads is always taken, because nothing is charged yet.
        if used > 0 && used + size > backfill_bytes {
            break;
        }
        let path = PathBuf::from(&file);
        let parsed = SessionManager::open_read_only_lenient(&path).and_then(|manager| {
            if manager.header().is_lane() {
                return Ok(Vec::new());
            }
            let entries = manager.entries()?;
            tool_call_rows(&entries, 0)
        });
        let tools = match parsed {
            Ok(tools) => tools,
            Err(error) => {
                report.warnings.push(format!("{file}: {error:#}"));
                report.skipped.unreadable.note(&path);
                continue;
            }
        };
        report
            .parsed
            .record(fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0));
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        report.messages_added +=
            write_tool_rows(&tx, &file, &workspace, &source, None, None, &tools)?;
        tx.execute(
            "UPDATE archived_file SET tool_indexed = 1 WHERE path = ?1",
            params![&file],
        )?;
        tx.commit()?;
        used += size;
    }
    Ok(())
}

/// Checkpointed lane transcripts that have no tool-call row yet. The path must be an
/// `archived_file` row, so a passed-over copy is not parsed.
/// The lane id and seat already stored for `transcript`, preferring a real lane id over the
/// `session:` fallback when both rows exist.
pub(super) fn stored_lane(
    conn: &Connection,
    transcript: &str,
) -> rusqlite::Result<Option<(String, Option<String>)>> {
    conn.query_row(
        "SELECT lane, seat FROM lane_runs WHERE transcript = ?1 \
         ORDER BY CASE WHEN lane LIKE 'session:%' THEN 1 ELSE 0 END LIMIT 1",
        params![transcript],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

pub(super) fn mark_tool_indexed(tx: &Transaction<'_>, transcript: &str) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE lane_runs SET tool_indexed = 1 WHERE transcript = ?1",
        params![transcript],
    )?;
    Ok(())
}

type LaneTranscript = (String, String, String, Option<i64>);

/// The archived lane transcripts with no lane row of their session, with the source, workspace and lane flag their
/// checkpoint holds. A root (flag 0) is never returned; a row with no flag is returned once, so the caller reads
/// its header and sets the flag. A session that has a row under any transcript is left out, so an older copy of it
/// cannot take the row.
pub(super) fn transcripts_without_lane_run(conn: &Connection) -> rusqlite::Result<Vec<LaneTranscript>> {
    let mut statement = conn.prepare(
        "SELECT f.path, f.source, f.workspace, f.lane FROM archived_file f \
         WHERE (f.lane IS NULL OR f.lane = 1) \
           AND NOT EXISTS (SELECT 1 FROM lane_runs l WHERE l.session_id = f.session_id)",
    )?;
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
        .collect()
}

pub(super) fn transcripts_without_tool_rows(
    conn: &Connection,
) -> rusqlite::Result<Vec<(String, String, String)>> {
    let mut statement = conn.prepare(
        "SELECT transcript, source, workspace FROM lane_runs l \
         WHERE l.tool_indexed = 0 \
           AND EXISTS (SELECT 1 FROM archived_file f WHERE f.path = l.transcript) \
           AND NOT EXISTS (SELECT 1 FROM session_messages m \
             WHERE m.session_file = l.transcript AND m.entry_id LIKE 'tool:%')",
    )?;
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect()
}

/// The `lane_runs` rows whose `lane` is the `session:` fallback, with the transcript, source and
/// workspace they already carry.
pub(super) fn keyed_by_session(
    conn: &Connection,
) -> rusqlite::Result<Vec<(String, String, String)>> {
    let mut statement = conn.prepare(
        "SELECT transcript, source, workspace FROM lane_runs WHERE lane LIKE 'session:%'",
    )?;
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect()
}

/// Whether a tool changes the file its `path` argument names. Such a call's command is that path, whole, and its
/// row is exempt from the tool-row prune and from its floor, so an edited file stays findable. The arguments JSON
/// sorts `path` after `edits` or `content`, so the cut at `ARG_CHARS` would lose it.
fn keeps_path(tool: &str) -> bool {
    [
        frank_tool_api::names::EDIT,
        frank_tool_api::names::WRITE,
        frank_tool_api::names::AST_REWRITE,
    ]
    .into_iter()
    .any(|name| name.as_str() == tool)
}

/// The `command` of a tool row: the call's `command` argument, else its arguments as compact JSON,
/// the first `ARG_CHARS` characters. A `read` call is not cut: its `path` names every file it opened,
/// and a path the row lost cannot be counted as read. An `edit`, `write` or `ast_rewrite` call's command is
/// the `path` it changed, whole. Empty when the call is missing.
fn tool_command(call: Option<&ToolCall>) -> String {
    let Some(call) = call else {
        return String::new();
    };
    if keeps_path(&call.name) {
        if let Some(path) = call.arguments.get("path").and_then(serde_json::Value::as_str) {
            return path.to_owned();
        }
    }
    let command = match call
        .arguments
        .get("command")
        .and_then(serde_json::Value::as_str)
    {
        Some(command) => command.to_owned(),
        None => serde_json::Value::Object(call.arguments.clone()).to_string(),
    };
    if call.name == frank_tool_api::names::READ.as_str() {
        return command;
    }
    command.chars().take(ARG_CHARS).collect()
}

/// The booking kind a waited child's seat counts under: the five report seats keep their name and
/// every other seat (diagnose, bug-fixer, feature-builder, refactorer, evaluator, lead, Frank unit, task,
/// unknown) books as `other-child`.
const REPORT_SEAT_KINDS: [&str; 5] = ["implementer", "reviewer", "verifier", "planner", "explorer"];

fn seat_kind(seat: &str) -> String {
    if REPORT_SEAT_KINDS.contains(&seat) {
        seat.to_owned()
    } else {
        "other-child".to_owned()
    }
}

/// The kind of a bash command, gated on this call's resolver: `root-land.sh` books as
/// `landing-lock`, the `land-branch.sh` gate as `gate`, ahead of the command-class rule. `None` when
/// the call is not a bash call; a bash call with no command text books as `bash`.
fn bash_tool_kind(call: Option<&ToolCall>) -> String {
    let Some(call) = call else {
        return "bash".to_owned();
    };
    let Some(command) = call
        .arguments
        .get("command")
        .and_then(serde_json::Value::as_str)
    else {
        return "bash".to_owned();
    };
    if command.contains("root-land.sh") {
        return "landing-lock".to_owned();
    }
    if command.contains("land-branch.sh") && command.contains("--gate") {
        return "gate".to_owned();
    }
    command_class(call).unwrap_or("bash").to_owned()
}

/// The keys a tool result's duration books under: one key per equal share, so a `task` wait over
/// several children books one key per waited child and the caller splits the duration across the
/// returned keys. `resolve_seat` reads the seat of a waited child id from the lane's child ledger;
/// an id it does not know books as `other-child`. Every key that is not a report bucket (`read`, the
/// bash subkinds, `message`, the five seat kinds and `other-child`) is the residual `other:<toolname>`
/// of its tool: `other:task` for a spawn, `other:jobs`, `other:hub`, and `other:<name>` for any other
/// tool name.
///
/// A `task` call with a `wait` array books each waited child under that child's normalized seat
/// kind; a `task` spawn (`tasks[]`, no wait) books `other:task`, so a seat kind means waiting only.
pub(super) fn tool_kinds(
    name: &str,
    call: Option<&ToolCall>,
    resolve_seat: &mut dyn FnMut(&str) -> Option<String>,
) -> Vec<String> {
    match name {
        n if n == frank_tool_api::names::READ.as_str() => vec!["read".to_owned()],
        n if n == frank_tool_api::names::TASK.as_str() => {
            let waited: Vec<String> = call
                .and_then(|call| call.arguments.get("wait"))
                .and_then(serde_json::Value::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if waited.is_empty() {
                vec!["other:task".to_owned()]
            } else {
                waited
                    .iter()
                    .map(|id| {
                        resolve_seat(id)
                            .map(|seat| seat_kind(&seat))
                            .unwrap_or_else(|| "other-child".to_owned())
                    })
                    .collect()
            }
        }
        n if n == frank_tool_api::names::JOBS.as_str() => vec!["other:jobs".to_owned()],
        n if n == frank_tool_api::names::HUB.as_str() => {
            let op_wait = call
                .and_then(|call| call.arguments.get("op"))
                .and_then(serde_json::Value::as_str)
                == Some("wait");
            vec![if op_wait {
                "message".to_owned()
            } else {
                "other:hub".to_owned()
            }]
        }
        n if n == frank_tool_api::names::ASK.as_str()
            || n == frank_tool_api::names::YIELD.as_str()
            || n == frank_tool_api::names::WAIT.as_str() => vec!["message".to_owned()],
        n if n == frank_tool_api::names::BASH.as_str() => vec![bash_tool_kind(call)],
        _ => vec![format!("other:{name}")],
    }
}

/// The command class of a bash call, which its `tool_call` row records. `None` for any other tool and
/// for a bash call with no command text.
pub(crate) fn command_class(call: &ToolCall) -> Option<&'static str> {
    if call.name != "bash" {
        return None;
    }
    call.arguments
        .get("command")
        .and_then(serde_json::Value::as_str)
        .map(bash_kind)
}

/// The text after any leading `cd <dir> &&` prefixes. Each prefix's `&&` sits on its `cd` line, and the
/// command may follow on the next line or after a `\` continuation.
fn skip_cd_prefix(command: &str) -> &str {
    let mut text = command.trim_start();
    while let Some(rest) = text.strip_prefix("cd ") {
        let line_end = rest.find('\n').unwrap_or(rest.len());
        let Some(amp) = rest[..line_end].find("&&") else {
            break;
        };
        text = rest[amp + 2..].trim_start_matches(|c: char| c.is_whitespace() || c == '\\');
    }
    text
}

/// The kind of a bash command, from the command text and its first non-empty line after any leading
/// `cd <dir> &&` prefix, so `cd <dir> && cargo ...` is a cargo command. A `root-land.sh` command books
/// as `landing-lock` and a `land-branch.sh --gate` command as `gate`; `tool_kinds` books the same two
/// ahead of this rule, so the `command_class` a `tool_call` row records agrees with the booked kind.
fn bash_kind(command: &str) -> &'static str {
    if command.contains("root-land.sh") {
        return "landing-lock";
    }
    if command.contains("land-branch.sh") && command.contains("--gate") {
        return "gate";
    }
    if command.contains("build-slot.sh") {
        return "build-slot";
    }
    let line = frank_fmt::text::first_nonblank_line(skip_cd_prefix(command)).unwrap_or("");
    if line.starts_with("cargo") {
        "cargo"
    } else if line.starts_with("git") {
        "git"
    } else {
        "bash"
    }
}

