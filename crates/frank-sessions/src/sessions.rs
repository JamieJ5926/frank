//! `frank sessions search`, `query`, `show`, `prune` and `redact`: the archive database of saved
//! session transcripts and their usage rows, in `data/sessions.sqlite` (or `sessionSearch.archivePath`).
//! `search` and `query` read that database (`search --cold` also the registered cold files), `show`
//! prints one saved session's steps, `prune`
//! asks the running daemon to drop descriptors of unloaded sessions, and `redact` replaces one
//! archived message's text with a fixed marker.
//!
//! `search --transcripts` reads the session transcript files instead, through the disposable FTS5
//! index `frank_archive::session_search` keeps over them, one page at a time.
//!
//! Source: earlier Frank cd5a1377ec8: crates/frank-modes/src/sessions.rs, crates/frank-modes/src/session_search.rs

use std::collections::HashSet;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use frank_archive::index::{self, Store};
use frank_archive::session_archive::search::{Kind, Rank};
use frank_archive::session_archive::tag_query::{TaggedRequest, TaggedSearch, tagged_search};
use frank_archive::session_archive::{self, Hit};
use frank_archive::session_search::{self, Cursor, Request};
use frank_daemon_control::{daemon_out, session_ctl};
use frank_rpc::client::UnixClient;
use frank_rpc::commands::entries::Op;
use frank_rpc::daemon::FileLock;
use frank_rpc::protocol::{SESSIONS_PRUNE, ServerMsg};
use frank_runtime::runtime::setup::Setup;
use frank_session::session::SessionEntry;
use frank_session::session::SessionManager;
use frank_session::session::redact_message_text;
use frank_admin::share;
use frank_settings::session_search::SessionSearchSettings;
use frank_types::{AssistantContent, Message, UserContent, UserMessageContent};

/// The most rows one search may print.
const MAX_LIMIT: usize = 100;

/// `frank sessions search`; with `tags`, only the sessions that carry every one of them.
pub fn search(
    text: &str,
    tags: &[String],
    limit: usize,
    source: Option<&str>,
    cold: bool,
    json: bool,
    trust_override: Option<bool>,
) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    let path = archive_path(&setup)?;
    let settings = setup.loaded.settings.get::<SessionSearchSettings>();
    let limit = limit.clamp(1, MAX_LIMIT);
    let cold_dir =
        || session_archive::cold::cold_dir(&setup.agent_dir, settings.cold_dir.as_deref());
    // A missing archive has no rows to match, so it answers like a search with no matches.
    let mut hits = Vec::new();
    let mut not_searched = Vec::new();
    let mut no_session = None;
    if !tags.is_empty() {
        let found = if path.exists() {
            let db =
                session_archive::open_read_only_at(&path, settings.archive_read_busy_timeout_ms)
                    .with_context(|| format!("cannot open session archive {}", path.display()))?;
            let cold_dir = if cold { cold_dir()? } else { None };
            let request = TaggedRequest {
                text,
                tags,
                limit,
                source,
                cold,
                cold_dir: cold_dir.as_deref(),
            };
            tagged_search(&db, &request)?
        } else {
            TaggedSearch::empty()
        };
        hits = merge_tiers(found.hot, found.cold, limit);
        not_searched = found.not_searched;
        no_session = found.no_session;
    } else if path.exists() {
        let db = session_archive::open_read_only_at(&path, settings.archive_read_busy_timeout_ms)?;
        hits = session_archive::search(&db, text, limit, source)?;
        let mut cold_hits = Vec::new();
        if cold {
            let cold_dir = cold_dir()?;
            let found = session_archive::search::search_cold(
                &db,
                cold_dir.as_deref(),
                text,
                limit,
                source,
            )?;
            cold_hits = found.hits;
            not_searched = found.not_searched;
        }
        hits = merge_tiers(hits, cold_hits, limit);
        // Table rows take only the places the other hits left.
        let room = limit - hits.len();
        let rows = session_archive::search::search_table_rows(&db, text, room, source, &hits)?;
        hits.extend(rows);
        hits.sort_by_key(Hit::order);
    } else if cold {
        // The catalog lives in the archive, so without it no cold file is known.
        not_searched.push("cold rows not searched: no cold file is registered".to_owned());
    }

    let written = if json {
        let rows: Vec<serde_json::Value> = hits
            .iter()
            .map(|hit| {
                let mut row = json_row(hit);
                if cold {
                    row["tier"] = hit.tier.label().into();
                }
                if hit.is_gone() {
                    row["gone"] = true.into();
                }
                row
            })
            .collect();
        let mut output = serde_json::json!({"rows": rows});
        if cold {
            output["cold_not_searched"] = not_searched.into();
        }
        if let Some(why) = no_session {
            output["no_session"] = why.into();
        }
        daemon_out::line(output)
    } else {
        let mut lines: Vec<String> = hits.iter().map(Hit::text_row).collect();
        if let Some(why) = no_session {
            lines.push(why);
        } else if lines.is_empty() {
            let none = if not_searched.is_empty() {
                "no matches"
            } else {
                "no matches in the rows searched"
            };
            lines.push(none.to_owned());
        }
        lines.append(&mut not_searched);
        daemon_out::line(lines.join("\n"))
    };
    daemon_out::settle(written).context("write stdout")
}

/// The hot and cold hits of one search, at most `limit`, in the search's order. Cold hits take the
/// places the hot ones left free; a root chat's cold message also takes the place of the oldest hot
/// lane message. `hot` holds at most `limit` hits, and both lists are in the search's order.
fn merge_tiers(mut hot: Vec<Hit>, mut cold: Vec<Hit>, limit: usize) -> Vec<Hit> {
    let roots = cold.iter().filter(|hit| hit.rank != Rank::Other).count();
    while limit - hot.len() < roots
        && let Some(at) = hot
            .iter()
            .rposition(|hit| hit.kind == Kind::Message && hit.rank == Rank::Other)
    {
        hot.remove(at);
    }
    cold.truncate(limit - hot.len());
    hot.extend(cold);
    hot.sort_by_key(Hit::order);
    hot
}

/// What one `frank sessions search --transcripts` asks for.
pub struct TranscriptQuery<'a> {
    pub text: &'a str,
    pub limit: usize,
    pub cursor: Option<&'a str>,
    pub session_dir: Option<&'a Path>,
    pub rebuild: bool,
    pub json: bool,
}

/// `frank sessions search --transcripts`: indexes the changed session files, then prints one page of
/// the transcript entries that hold the text.
pub fn search_transcripts(
    query: &TranscriptQuery<'_>,
    trust_override: Option<bool>,
) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    let settings = setup.loaded.settings.get::<SessionSearchSettings>();
    if !settings.enabled {
        let written = daemon_out::line(
            "The session search index is disabled (sessionSearch.enabled = false).",
        );
        return daemon_out::settle(written).context("write stdout");
    }
    let limit = query.limit.clamp(1, MAX_LIMIT);
    let after = query.cursor.map(Cursor::parse).transpose()?;
    let root = setup.sessions_root(query.session_dir)?;
    // A root the user named holds the session files itself, so the search stays inside it. The
    // default root holds one directory per project, and there the search covers all of them.
    let default_root = setup.agent_dir.join(&setup.app.sessions_dir_name);
    let dir = (root != default_root).then_some(root.as_path());
    let Store { conn, notes } = setup.index_location().open()?;
    for note in &notes {
        eprintln!("frank: {note}");
    }
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let caught_up = if query.rebuild {
        index::rebuild_search(&conn, &root, setup.index_parts(), now_ms)?
    } else {
        let budget = settings.backfill_bytes_per_pass;
        index::catch_up(&conn, &root, setup.index_parts(), now_ms, budget)?
    };
    eprintln!("frank: indexed {} session file(s)", caught_up.files_indexed);
    if caught_up.deferred {
        eprintln!(
            "frank: older session files are left to index, so matches in them may be missing; search again to index more"
        );
    }
    for warning in &caught_up.warnings {
        eprintln!("frank: skipping {warning}");
    }
    let page = session_search::search(
        &conn,
        &Request {
            text: query.text,
            dir,
            limit,
            after,
        },
        &caught_up.live,
    )?;

    let written = if query.json {
        let rows: Vec<serde_json::Value> = page.hits.iter().map(transcript_json_row).collect();
        let next = page.next.map(|cursor| cursor.token());
        daemon_out::line(serde_json::json!({"rows": rows, "next": next}))
    } else {
        daemon_out::line(page.text())
    };
    daemon_out::settle(written).context("write stdout")
}

fn transcript_json_row(hit: &session_search::Hit) -> serde_json::Value {
    serde_json::json!({
        "timestamp": hit.timestamp(),
        "session": hit.session_id,
        "entry": hit.entry_id,
        "role": hit.role,
        "path": hit.session_path.display().to_string(),
        "snippet": hit.snippet,
    })
}

/// Runs one read-only statement against the sessions archive, or with `metrics` against the metrics
/// index at the path `metrics.dbPath` resolves to. Both are opened read-only and never created.
pub fn query(
    sql: &str,
    json: bool,
    metrics: bool,
    trust_override: Option<bool>,
) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    let settings = setup.loaded.settings.get::<SessionSearchSettings>();
    let conn = if metrics {
        let path = frank_archive::index::Location::of(&setup.agent_dir, &setup.global_only.settings)
            .path()?;
        session_archive::open_read_only_at(&path, settings.archive_read_busy_timeout_ms)?
    } else {
        session_archive::open_read_only(
            &setup.agent_dir,
            settings.archive_path.as_deref(),
            settings.archive_read_busy_timeout_ms,
        )?
    };
    let session_archive::QueryOutput { columns, rows } =
        session_archive::query_readonly(&conn, sql)?;

    let written = if json {
        let keys = unique_keys(&columns);
        let objects: Vec<serde_json::Value> = rows
            .into_iter()
            .map(|row| serde_json::Value::Object(keys.iter().cloned().zip(row).collect()))
            .collect();
        daemon_out::line(serde_json::to_string(&objects)?)
    } else {
        write_table(&columns, &rows)
    };
    daemon_out::settle(written).map_err(|error| anyhow::anyhow!("write stdout: {error}"))
}

/// Asks the running daemon to remove the descriptors of unloaded sessions past
/// `daemon.sessionRetentionDays`, and prints `removed <N>`. A daemon that does not answer is an error.
/// When the session database was not shrunk for want of a fresh backup, stderr says why; the command
/// still succeeds.
pub fn prune(trust_override: Option<bool>) -> anyhow::Result<()> {
    let socket = session_ctl::daemon(trust_override)?.socket();
    // The CLI's async main owns a runtime, which cannot block on another one, so the call runs on
    // its own thread (as `update.rs` does for its probe).
    let (removed, refusal) =
        std::thread::spawn(move || -> anyhow::Result<(usize, Option<String>)> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(prune_call(&socket))
        })
        .join()
        .map_err(|_| anyhow::anyhow!("prune call thread panicked"))??;
    println!("removed {removed}");
    if let Some(line) = refusal {
        eprintln!("{line}");
    }
    Ok(())
}

/// One connection: hello, then `sessions_prune`. Any reply other than `sessions_pruned` is an error.
async fn prune_call(socket: &Path) -> anyhow::Result<(usize, Option<String>)> {
    let mut client = UnixClient::connect(socket)
        .await
        .map_err(|error| anyhow::anyhow!("no daemon answers on {}: {error}", socket.display()))?;
    let hello = client
        .hello()
        .await
        .map_err(|error| anyhow::anyhow!("no daemon answers on {}: {error}", socket.display()))?;
    if !hello.capabilities.has(SESSIONS_PRUNE) {
        anyhow::bail!(
            "this daemon speaks protocol minor {}, which cannot prune sessions; restart the daemon with this build",
            hello.minor
        );
    }
    let reply = client
        .call(Op::SessionsPrune(
            frank_rpc::commands::sessions::SessionsPrune {},
        ))
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    match reply {
        ServerMsg::SessionsPruned {
            removed,
            reclaim_refused,
            ..
        } => Ok((
            removed,
            reclaim_refused.map(|why| format!("frank: the session database was not shrunk: {why}")),
        )),
        other => Err(anyhow::anyhow!("unexpected reply {other:?}")),
    }
}

/// `frank sessions redact --id N ...`: replaces each archived message's text with the redaction
/// marker, in its archive row and in its line of the session file. The archive also records a
/// tombstone, which hides the copies held in cold files. A row that fails is reported on stderr and
/// the rest still run; the command then fails with how many rows were not redacted. Other tables
/// that held the rewritten text are reported by count only.
pub fn redact(ids: &[i64], trust_override: Option<bool>) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    let archive = archive_path(&setup)?;
    let settings = setup.loaded.settings.get::<SessionSearchSettings>();
    let conn = session_archive::open(&archive, settings.archive_busy_timeout_ms)?;
    let lock = FileLock::exclusive(&session_archive::pass_lock_path(&archive))?;
    let mut rewritten: Vec<(i64, String)> = Vec::new();
    let mut failed = 0usize;
    for &id in ids {
        let outcome = (|| -> anyhow::Result<(String, String)> {
            let row = session_archive::redact::message_row(&conn, id)?
                .ok_or_else(|| anyhow::anyhow!("no session_messages row {id}"))?;
            if row.entry_id.starts_with("tool:") {
                anyhow::bail!("row {id} is a tool-call row; no message line holds its text");
            }
            redact_message_text(
                Path::new(&row.session_file),
                &row.entry_id,
                session_archive::redact::MARKER,
            )?;
            session_archive::redact::redact_row(&conn, id)?;
            Ok((row.session_file, row.text))
        })();
        match outcome {
            Ok((session_file, old_text)) => {
                println!("{id} {session_file} redacted");
                rewritten.push((id, old_text));
            }
            Err(error) => {
                eprintln!("frank sessions redact: {id}: {error}");
                failed += 1;
            }
        }
    }
    drop(lock);
    let texts: Vec<&str> = rewritten.iter().map(|(_, text)| text.as_str()).collect();
    let counts = session_archive::redact::same_text_counts(&conn, &texts)?;
    for (text, table, count) in counts.iter().filter(|(_, _, count)| *count > 0) {
        for (id, _) in rewritten.iter().filter(|(_, old)| old == text) {
            println!("{id} same text in {table}: {count}");
        }
    }
    if failed > 0 {
        anyhow::bail!("{failed} of {} rows not redacted", ids.len());
    }
    Ok(())
}

/// The table as text: a header line, then one line per row. Each line goes through `daemon_out`, so
/// a reader that closed the pipe ends the output without a panic.
fn write_table(columns: &[String], rows: &[Vec<serde_json::Value>]) -> io::Result<()> {
    daemon_out::line(columns.join("\t"))?;
    for row in rows {
        let cells: Vec<String> = row.iter().map(cell_text).collect();
        daemon_out::line(cells.join("\t"))?;
    }
    Ok(())
}

/// One JSON key per column. A name that repeats within the row gets `_2`, `_3`, ... on its second and
/// later occurrences, skipping any name the query already uses, so every cell keeps its own key.
fn unique_keys(columns: &[String]) -> Vec<String> {
    let taken: HashSet<&str> = columns.iter().map(String::as_str).collect();
    let mut emitted: HashSet<String> = HashSet::new();
    let mut keys = Vec::with_capacity(columns.len());
    for name in columns {
        let key = if emitted.insert(name.clone()) {
            name.clone()
        } else {
            (2..)
                .map(|n| format!("{name}_{n}"))
                .find(|candidate| {
                    !taken.contains(candidate.as_str()) && emitted.insert(candidate.clone())
                })
                .expect("an unbounded range of candidates always yields one")
        };
        keys.push(key);
    }
    keys
}

fn cell_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

pub(crate) fn archive_path(setup: &Setup) -> anyhow::Result<PathBuf> {
    let settings = setup.loaded.settings.get::<SessionSearchSettings>();
    session_archive::archive_path(&setup.agent_dir, settings.archive_path.as_deref())
}

fn json_row(hit: &Hit) -> serde_json::Value {
    serde_json::json!({
        "timestamp": hit.timestamp(),
        "role": hit.role,
        "session": hit.session,
        "workspace": hit.workspace,
        "file": hit.session_file,
        "seq": hit.seq,
        "kind": hit.kind.label(),
        "model": hit.model,
        "source": hit.source,
        "quote": hit.quote,
    })
}

/// The longest text one step line prints before it is cut with `…`. Presentation only.
const STEP_PREVIEW_CHARS: usize = 160;

/// `frank sessions show ID --steps`: the session's messages in file order, one block per step, each block a `step N` line then one line per message. `full` prints each message whole instead of cut. Read-only: the file is opened with `open_read_only_lenient_in_memory`, which never writes.
pub fn show(target: &str, full: bool, trust_override: Option<bool>) -> anyhow::Result<()> {
    let path = share::resolve(target, None, trust_override)?;
    let session = SessionManager::open_read_only_lenient_in_memory(&path)?;
    let entries = session.entries()?;
    let messages: Vec<&Message> = entries
        .iter()
        .filter_map(|entry| match &**entry {
            SessionEntry::Message(entry) => Some(&entry.message),
            _ => None,
        })
        .collect();
    // A long session prints millions of lines, so they share one buffer, flushed once at the end.
    let mut out = BufWriter::new(io::stdout().lock());
    let written = steps(&messages)
        .iter()
        .enumerate()
        .try_for_each(|(index, step)| {
            writeln!(out, "step {}", index + 1)?;
            step.iter()
                .try_for_each(|message| writeln!(out, "  {}", step_line(message, full)))?;
            writeln!(out)
        })
        .and_then(|()| out.flush());
    daemon_out::settle(written).map_err(|error| anyhow::anyhow!("write stdout: {error}"))
}

/// Groups messages into steps: a message that is not a tool result opens a step; a tool result joins the open step, or opens one when none is open.
fn steps<'a>(messages: &[&'a Message]) -> Vec<Vec<&'a Message>> {
    let mut steps: Vec<Vec<&'a Message>> = Vec::new();
    for &message in messages {
        match steps.last_mut() {
            Some(open) if matches!(message, Message::ToolResult(_)) => open.push(message),
            _ => steps.push(vec![message]),
        }
    }
    steps
}

/// One message as a line: its role, then its text with whitespace collapsed. Unless `full`, the text is cut to `STEP_PREVIEW_CHARS` characters (`…` when cut). A tool call prints as `[tool NAME]`, a thinking part as `[thinking]`, an image as `[image]`.
fn step_line(message: &Message, full: bool) -> String {
    let (role, text) = match message {
        Message::System(system) => ("system".to_string(), system.content.clone()),
        Message::User(user) => ("user".to_string(), user_text(&user.content)),
        Message::Custom(custom) => (
            format!("custom {}", custom.custom_type),
            custom
                .advisor_body()
                .map_or_else(|| user_text(&custom.content), str::to_owned),
        ),
        Message::ToolResult(result) => (
            format!("tool {}", result.tool_name),
            parts_text(&result.content),
        ),
        Message::Assistant(reply) => (
            "assistant".to_string(),
            reply
                .content
                .iter()
                .map(assistant_part)
                .collect::<Vec<_>>()
                .join(" "),
        ),
    };
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if full {
        return format!("{role}: {collapsed}");
    }
    let cut: String = collapsed.chars().take(STEP_PREVIEW_CHARS).collect();
    let more = if collapsed.chars().count() > STEP_PREVIEW_CHARS {
        "…"
    } else {
        ""
    };
    format!("{role}: {cut}{more}")
}

fn user_text(content: &UserMessageContent) -> String {
    match content {
        UserMessageContent::Text(text) => text.clone(),
        UserMessageContent::Blocks(parts) => parts_text(parts),
    }
}

fn parts_text(parts: &[UserContent]) -> String {
    parts
        .iter()
        .map(|part| match part {
            UserContent::Text(text) => text.text.clone(),
            UserContent::Image(_) => "[image]".to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn assistant_part(part: &AssistantContent) -> String {
    match part {
        AssistantContent::Text(text) => text.text.clone(),
        AssistantContent::Thinking(_) => "[thinking]".to_string(),
        AssistantContent::ToolCall(call) => format!("[tool {}]", call.name),
    }
}
