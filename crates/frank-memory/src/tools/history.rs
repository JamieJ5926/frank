//! The `history_search` tool: a search of the user messages in the session files of one session
//! directory, newest first. The query is matched as a case-insensitive phrase; when no message holds
//! it, messages holding every word of it are returned. The tool answers from the session archive
//! on a background thread. A session file changed since its archive checkpoint is read directly, so
//! a new message is found at once; the file scan of the session directory is the fallback.
//!
//! A row is a snippet unless the call asks for `full` or names an `entry`, which carry the message's
//! text up to [`FULL_MESSAGE_BYTES`] at a time. `all_dirs` adds every other session directory under
//! the sessions root, those gone from disk too, without their lane transcripts, whose first message is
//! a brief another agent wrote. It reads the files changed since their checkpoint, newest first, then
//! asks the archive once for all the directories, newest first and matching from the start of a word.
//! It stops at a deadline or on cancel, saying what it left out. Only the root run is offered it: a
//! lane stays in its own directory.
//! `all_roles` instead searches every transcript text of the session directory (user, assistant, tool
//! result and `!` output text) through the session index, newest match first, a page at a time.
//! Source: earlier Frank `crates/frank_chat/src/history_tool.rs` (the tool shape, the limit clamp,
//! the row shape and the `no matches` reply) and `crates/frank_session/src/history_index.rs` (the
//! newest-first ranking).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Result, anyhow, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, Message, Tool};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use frank_archive::index::{self, Parts};
use frank_archive::session_archive;
use frank_archive::session_search::{
    self, Cursor, Request, archived_matches, checkpoints_under, iso_millis, modified_ms, snippet,
};
use frank_session::session::store::{
    default_session_dir, jsonl_files, millis_from_iso8601, read_header, user_message_text,
};
use frank_session::session::store_caps::resolve_transcript;
use frank_session::session::{SessionEntry, SessionManager};
use crate::tools::SEARCH_MAX_LIMIT;
use frank_tool_api::api::HistoryScope;
use frank_tool_api::output::text_result;
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("history_search");

/// The most of one message a reply carries; the rest is read with `entry` and `offset`.
const FULL_MESSAGE_BYTES: usize = 8 * 1024;
/// The most message text one reply carries over all its rows.
const FULL_REPLY_BYTES: usize = 32 * 1024;
/// The seconds `all_dirs` searches the other directories when the call names none.
const ALL_DIRS_SECS: f64 = 5.0;
/// The most `deadline_secs` may name, the default of `tools.walkDeadlineSecs`.
const ALL_DIRS_MAX_SECS: f64 = 30.0;
/// Marks a row of a file the archive did not record as a lane's or not, and that can no longer say.
const UNKNOWN_ORIGIN: &str = "origin unknown (its session file is gone; may be a lane's brief) ";

use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};

pub fn entry<C, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card::NONE,
    }
}

fn build<C, H>(env: &ToolEnv<'_, C, H>) -> anyhow::Result<Option<ToolDefinition>> {
    let scope = env.host.history.clone();
    let session = env.host.handles.get::<SessionScope>();
    let default_limit = match (&scope, &session) {
        (Some(scope), _) => scope.default_limit,
        (None, Some(session)) => session.default_limit,
        (None, None) => return Ok(None),
    };
    // The sessions root `all_dirs` walks. A lane (depth above 0) gets none.
    let sessions_root = session
        .as_ref()
        .filter(|_| env.depth == 0)
        .map(|session| session.sessions_root.clone());
    Ok(Some(ToolDefinition {
        tool: Box::new(HistoryTool::new(
            scope,
            session,
            sessions_root,
            default_limit,
        )),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

pub const PROMPT_SNIPPET: &str = "Search the user messages of earlier sessions in this directory; `full` returns whole messages. Use proactively before answering anything about past sessions, prior asks, or what was already tried - when in doubt, search first. Never grep session files for this.";

/// Where the `all_roles` search reads: the session directory, the index and its views, and the row count
/// a call without `limit` returns.
#[derive(Debug, Clone)]
pub struct SessionScope {
    /// The session directory this session saves to, which is the workspace the search stays in.
    pub session_dir: PathBuf,
    /// The root the session directory sits under. The index catches up over all of it, so a fork
    /// whose parent lives in another project directory is still counted once.
    pub sessions_root: PathBuf,
    /// The session index, resolved per call so the wiring never fails on a bad path.
    pub index: index::Location,
    /// The views the catch-up keeps: `metrics.enabled`, and `sessionSearch.liveSecs`.
    pub parts: Parts,
    /// `sessionSearch.backfillBytesPerPass`: the session bytes one catch-up step of the index writer reads.
    pub backfill_bytes: u64,
    /// `sessionSearch.retrySecs`: the wait before a failed catch-up step is retried.
    pub retry_secs: u64,
    /// `sessionSearch.maxResults`.
    pub default_limit: usize,
}

impl SessionScope {
    /// The index this scope searches, opened, with the live files it may still be appending to. The
    /// index open and the live-file walk stat the session tree, so callers run this on a blocking thread.
    pub fn read(&self) -> Result<IndexRead> {
        let store = self.index.open()?;
        let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
        let status = index::request_catch_up(
            &store.conn,
            &self.sessions_root,
            self.parts,
            self.backfill_bytes,
            self.retry_secs,
        );
        let live = index::live_files(&self.sessions_root, self.parts, now_ms)?;
        Ok(IndexRead {
            store,
            live,
            behind: status.behind,
            unindexed: status.unindexed,
        })
    }
}

/// What a search reads: the index, the files it may still be appending to, whether the index is
/// still behind (session files left for a later catch-up step), and how many session files it could not index.
pub struct IndexRead {
    pub store: index::Store,
    pub live: Vec<PathBuf>,
    pub behind: bool,
    pub unindexed: usize,
}

/// Appended to an `all_roles` result while the index is behind.
const BEHIND_NOTE: &str = "\nResults may be incomplete while session files are still being indexed; ask again to get the full set.";

pub struct HistoryTool {
    /// Built once: the description carries the default row count.
    definition: Tool,
    /// The user-message search. `None` when the run has no history scope, and then only `all_roles` answers.
    scope: Option<HistoryScope>,
    /// The session index the `all_roles` search reads. `None` when `sessionSearch` is off.
    session: Option<Arc<SessionScope>>,
    /// `None` when this run may not search other directories.
    sessions_root: Option<PathBuf>,
}

struct Hit {
    timestamp: String,
    /// The snippet row.
    row: String,
    /// Bytes of the row before the snippet: the time, session id and entry id.
    head: usize,
    /// The message text a `full` or `entry` call returns.
    part: Option<Part>,
}

/// The bytes `from..from + body.len()` of a message of `total` bytes.
struct Part {
    session_id: String,
    entry_id: String,
    body: String,
    from: usize,
    total: usize,
}

impl Hit {
    fn new(
        needle: &Needle,
        mark: &str,
        text: &str,
        timestamp_ms: i64,
        session_id: &str,
        entry_id: &str,
        window: &str,
    ) -> Self {
        let timestamp = iso_millis(timestamp_ms);
        let mut row = format!("[{timestamp}] {session_id} {entry_id} {mark}user: ");
        let head = row.len();
        row.push_str(window);
        let part = needle.full.then(|| {
            let from = text.floor_char_boundary(needle.offset);
            let to = text.floor_char_boundary(from.saturating_add(FULL_MESSAGE_BYTES));
            Part {
                session_id: session_id.to_owned(),
                entry_id: entry_id.to_owned(),
                body: text[from..to].to_owned(),
                from,
                total: text.len(),
            }
        });
        Self {
            timestamp,
            row,
            head,
            part,
        }
    }
}

/// What a message is matched against: the whole query, and its words for when no message holds it.
struct Needle {
    /// Lowercase and single-spaced.
    phrase: String,
    /// The words of the phrase; empty for a one-word query.
    words: Vec<String>,
    /// The one entry to return, from an earlier row.
    entry: Option<String>,
    /// The session of that entry, when the call names it.
    session: Option<String>,
    /// Whether rows carry the message text.
    full: bool,
    /// The byte the text starts at.
    offset: usize,
}

impl Needle {
    fn new(phrase: String, args: &JsonObject) -> Self {
        let mut words: Vec<String> = phrase.split(' ').map(str::to_owned).collect();
        if words.len() < 2 {
            words.clear();
        }
        let text = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        let entry = text("entry");
        let session = text("session").filter(|_| entry.is_some());
        let full = entry.is_some() || args.get("full").and_then(Value::as_bool) == Some(true);
        let offset = match entry {
            Some(_) => number(args, "offset").map_or(0, |n| n as usize),
            None => 0,
        };
        Self {
            phrase,
            words,
            entry,
            session,
            full,
            offset,
        }
    }
}

/// The number `key` holds, also when the model sent it as a string.
fn number(args: &JsonObject, key: &str) -> Option<f64> {
    let value = args.get(key)?;
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
}

/// The hits of one search: messages holding the phrase, and until one does, messages holding every word.
#[derive(Default)]
struct Matches {
    phrase: Vec<Hit>,
    words: Vec<Hit>,
}

impl Matches {
    /// Files the message under the tier it matches and says whether it holds the phrase.
    /// The every-word list does not grow past `words_cap`; `mark` goes in the row before `user:`.
    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        needle: &Needle,
        mark: &str,
        text: &str,
        timestamp_ms: i64,
        session_id: &str,
        entry_id: &str,
        words_cap: usize,
    ) -> bool {
        if needle
            .entry
            .as_deref()
            .is_some_and(|entry| entry != entry_id)
            || needle
                .session
                .as_deref()
                .is_some_and(|session| session != session_id)
        {
            return false;
        }
        let hit = |window: &str| {
            Hit::new(
                needle,
                mark,
                text,
                timestamp_ms,
                session_id,
                entry_id,
                window,
            )
        };
        if let Some(window) = snippet(text, &needle.phrase) {
            self.words.clear();
            self.phrase.push(hit(&window));
            return true;
        }
        let Some((first, rest)) = needle.words.split_first() else {
            return false;
        };
        if self.phrase.is_empty()
            && self.words.len() < words_cap
            && rest.iter().all(|word| holds(text, word))
            && let Some(window) = snippet(text, first)
        {
            self.words.push(hit(&window));
        }
        false
    }

    /// Keeps the newest `limit` hits of each tier, one per session and entry id.
    fn trim(&mut self, limit: usize) {
        for hits in [&mut self.phrase, &mut self.words] {
            newest_first(hits);
            hits.dedup_by(|a, b| a.row[..a.head] == b.row[..b.head]);
            hits.truncate(limit);
        }
    }

    /// [`Matches::trim`] once a tier holds twice `limit`, so a common word does not hold every match.
    fn trim_over(&mut self, limit: usize) {
        if self.phrase.len().max(self.words.len()) >= limit.saturating_mul(2) {
            self.trim(limit);
        }
    }
}

/// Equal timestamps order by their row, so the archive and the scan keep the same rows when the limit cuts a tie.
fn newest_first(hits: &mut [Hit]) {
    hits.sort_by(|a, b| {
        b.timestamp
            .cmp(&a.timestamp)
            .then_with(|| a.row.cmp(&b.row))
    });
}

/// Whether `text` holds `word`, comparing ASCII case only as `snippet` does, without allocating.
fn holds(text: &str, word: &str) -> bool {
    text.as_bytes()
        .windows(word.len())
        .any(|window| window.eq_ignore_ascii_case(word.as_bytes()))
}

impl HistoryTool {
    pub fn new(
        scope: Option<HistoryScope>,
        session: Option<Arc<SessionScope>>,
        sessions_root: Option<PathBuf>,
        default_limit: usize,
    ) -> Self {
        Self {
            definition: definition(
                default_limit,
                session.as_ref().map(|session| session.default_limit),
                sessions_root.is_some(),
            ),
            scope,
            session,
            sessions_root,
        }
    }
}

fn search(
    scope: Option<&HistoryScope>,
    session: Option<&SessionScope>,
    sessions_root: Option<&Path>,
    args: &JsonObject,
    cancel: &CancellationToken,
) -> Result<AgentToolResult> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if query.is_empty() {
        bail!("history_search requires a non-empty `query`");
    }
    if args.get("all_roles").and_then(Value::as_bool) == Some(true) {
        let Some(session) = session else {
            bail!("history_search: `all_roles` is not available in this run");
        };
        return search_all_roles(session, &query, args);
    }
    let Some(scope) = scope else {
        bail!("history_search: user messages are not available in this run");
    };
    let needle = Needle::new(query.to_ascii_lowercase(), args);
    let all_dirs = args.get("all_dirs").and_then(Value::as_bool) == Some(true);
    if all_dirs && sessions_root.is_none() {
        bail!("history_search: `all_dirs` is not available in this run");
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_f64)
        .map_or(scope.default_limit, |n| n as usize)
        .clamp(1, SEARCH_MAX_LIMIT);

    let (mut matches, unread) = search_dir(scope, &scope.session_dir, &needle, limit, cancel)?;
    let mut missed = Vec::new();
    if unread > 0 {
        missed.push(format!("{unread} session files of this directory"));
    }
    let secs = number(args, "deadline_secs")
        .filter(|secs| !secs.is_nan())
        .unwrap_or(ALL_DIRS_SECS)
        .clamp(0.0, ALL_DIRS_MAX_SECS);
    let mut timed_out = false;
    if let Some(root) = sessions_root.filter(|_| all_dirs) {
        let stop = Stop {
            cancel: cancel.clone(),
            deadline: Duration::try_from_secs_f64(secs)
                .ok()
                .and_then(|wait| Instant::now().checked_add(wait)),
        };
        let other = search_other_dirs(scope, root, &needle, limit, &stop)?;
        matches.phrase.extend(other.found.phrase);
        matches.words.extend(other.found.words);
        missed.extend(other.missed);
        timed_out = other.stopped;
    }
    let note = (!missed.is_empty()).then(|| {
        let missed = missed.join("; ");
        if cancel.is_cancelled() {
            format!("[history_search was cancelled, so results are partial. Not searched: {missed}.]")
        } else if timed_out {
            let advice = if secs < ALL_DIRS_MAX_SECS {
                format!("Call history_search again with deadline_secs={ALL_DIRS_MAX_SECS} to search longer.")
            } else {
                "Call history_search again with a rarer word, or without all_dirs.".to_owned()
            };
            format!(
                "[all_dirs stopped at its {secs} s deadline, so results are partial. Not searched: {missed}. {advice}]"
            )
        } else {
            format!("[results are partial. Not searched: {missed}.]")
        }
    });
    let every_word = matches.phrase.is_empty();
    let mut hits = if every_word {
        matches.words
    } else {
        matches.phrase
    };
    newest_first(&mut hits);
    hits.truncate(limit);
    let noted = |text: String| {
        text_result(match &note {
            Some(note) => format!("{text}\n{note}"),
            None => text,
        })
    };
    if hits.is_empty() {
        return Ok(noted(
            if sessions_root.is_some() && !all_dirs {
                "no matches in this directory; other directories were not searched. Call history_search again with all_dirs=true to search them."
            } else {
                "no matches"
            }
            .to_owned(),
        ));
    }
    let rows = render(&hits, all_dirs.then_some(secs));
    Ok(noted(if every_word {
        format!("no message holds the whole phrase; these hold every word:\n{rows}")
    } else {
        rows
    }))
}

/// The `all_roles` search: every transcript text of the session directory through the session index,
/// newest match first, a page at a time. The reply names the `next:` token of a page that leaves more rows.
fn search_all_roles(
    session: &SessionScope,
    query: &str,
    args: &JsonObject,
) -> Result<AgentToolResult> {
    let limit = args
        .get("limit")
        .and_then(Value::as_f64)
        .map_or(session.default_limit, |n| n as usize)
        .clamp(1, SEARCH_MAX_LIMIT);
    let after = args
        .get("cursor")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(Cursor::parse)
        .transpose()?;

    let read = session.read()?;
    let page = session_search::search(
        &read.store.conn,
        &Request {
            text: query,
            dir: Some(&session.session_dir),
            limit,
            after,
        },
        &read.live,
    )?;

    let mut text = page.text();
    if read.behind {
        text.push_str(BEHIND_NOTE);
    }
    if read.unindexed > 0 {
        text.push_str(&format!(
            "\n{} session file(s) could not be indexed and are missing from these results.",
            read.unindexed
        ));
    }
    let mut result = text_result(text);
    result.details = Some(json!({
        "next": page.next.map(|cursor| cursor.token()),
        "catchingUp": read.behind,
        "unindexed": read.unindexed,
    }));
    Ok(result)
}

/// The rows of a reply. Message text fills [`FULL_REPLY_BYTES`] newest first; a row that no longer
/// fits stays a snippet. Every cut says how to read the rest; `all_dirs_secs` is the deadline of an
/// `all_dirs` call, which the follow-up call carries on.
fn render(hits: &[Hit], all_dirs_secs: Option<f64>) -> String {
    let again = all_dirs_secs.map_or_else(String::new, |secs| {
        format!(", all_dirs=true, deadline_secs={secs}")
    });
    let mut room = FULL_REPLY_BYTES;
    let rows: Vec<String> = hits
        .iter()
        .map(|hit| {
            let Some(part) = &hit.part else {
                return hit.row.clone();
            };
            let Part {
                session_id,
                entry_id,
                body,
                from,
                total,
            } = part;
            if *from > 0 && from == total {
                return format!(
                    "{}\n[no text at that offset: the message has only {total} bytes; call history_search with the same query, session=\"{session_id}\", entry=\"{entry_id}\" and a smaller offset{again}]",
                    hit.row
                );
            }
            if body.len() > room {
                return format!(
                    "{}\n[whole message of {total} bytes not shown, this reply is full; call history_search with the same query, session=\"{session_id}\", entry=\"{entry_id}\"{again}]",
                    hit.row
                );
            }
            room -= body.len();
            let mut row = format!("{}{body}", &hit.row[..hit.head]);
            let to = from + body.len();
            if to < *total {
                row.push_str(&format!(
                    "\n[cut: bytes {from}..{to} of {total}; for the rest call history_search with the same query, session=\"{session_id}\", entry=\"{entry_id}\", offset={to}{again}]"
                ));
            }
            row
        })
        .collect();
    rows.join("\n")
}

/// The matches of one session directory, and how many of its files a cancel left unread.
fn search_dir(
    scope: &HistoryScope,
    dir: &Path,
    needle: &Needle,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<(Matches, usize)> {
    let indexed = scope.archive.as_deref().and_then(|archive| {
        index_answer(archive, scope.archive_busy_timeout_ms, dir, needle, limit)
    });
    let (mut matches, files) = indexed.unwrap_or_else(|| (Matches::default(), jsonl_files_of(dir)));
    let mut unread = 0;
    for path in &files {
        if cancel.is_cancelled() {
            unread += 1;
            continue;
        }
        scan_file(path, needle, &mut matches)?;
    }
    Ok((matches, unread))
}

/// When `all_dirs` gives up: on cancel, or past its deadline.
#[derive(Clone)]
struct Stop {
    cancel: CancellationToken,
    deadline: Option<Instant>,
}

impl Stop {
    fn reached(&self) -> bool {
        self.cancel.is_cancelled()
            || self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// The same cancel, with half of the time that is left.
    fn halved(&self) -> Self {
        let now = Instant::now();
        Self {
            cancel: self.cancel.clone(),
            deadline: self
                .deadline
                .map(|deadline| now + deadline.saturating_duration_since(now) / 2),
        }
    }
}

/// What `all_dirs` found outside the present directory.
struct OtherDirs {
    found: Matches,
    /// What was left unsearched.
    missed: Vec<String>,
    /// Whether the deadline or a cancel left any of it.
    stopped: bool,
}

/// The session directories `all_dirs` searches: all those under `root` but the present one and the
/// lane worktrees', which are left out whole, stamped or not, as the session listing treats them.
struct OtherRoots {
    root: PathBuf,
    present: PathBuf,
    /// How the name of a lane worktree's session directory starts.
    lanes: Option<String>,
}

impl OtherRoots {
    fn new(root: &Path, present: &Path) -> Self {
        let canonical = |dir: &Path| fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let root = canonical(root);
        let lanes = root.parent().map(|agent_dir| {
            let dir = default_session_dir(&agent_dir.join("lanes").to_string_lossy(), &root);
            let name = dir.file_name().unwrap_or_default().to_string_lossy();
            format!("{}-lane-", name.trim_end_matches('-'))
        });
        Self {
            present: canonical(present),
            root,
            lanes,
        }
    }

    fn is_lane_worktree(&self, dir: &Path) -> bool {
        self.lanes.as_deref().is_some_and(|lanes| {
            dir.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(lanes))
        })
    }

    /// The directories on disk.
    fn on_disk(&self) -> Vec<PathBuf> {
        fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| !self.is_lane_worktree(path) && path.is_dir())
            .map(|path| fs::canonicalize(&path).unwrap_or(path))
            .filter(|path| *path != self.present)
            .collect()
    }

    /// Whether an archived transcript's directory `dir` is one to search, though it may be gone.
    fn holds(&self, dir: &Path) -> bool {
        dir.parent() == Some(self.root.as_path())
            && dir != self.present
            && !self.is_lane_worktree(dir)
    }
}

/// Reads the sessions of `files`, lane transcripts aside, until `stop`. Adds each file it read to
/// `read` and returns how many it left unread.
fn read_files(
    files: &[(SystemTime, PathBuf)],
    needle: &Needle,
    limit: usize,
    stop: &Stop,
    found: &mut Matches,
    read: &mut HashSet<String>,
) -> Result<usize> {
    for (done, (_, path)) in files.iter().enumerate() {
        if stop.reached() {
            return Ok(files.len() - done);
        }
        let Some(header) = read_header(path) else {
            continue;
        };
        read.insert(plain_name(&path.to_string_lossy()).to_owned());
        if !header.is_lane() {
            scan_file(path, needle, found)?;
            found.trim_over(limit);
        }
    }
    Ok(0)
}

/// The matches of every session directory under `root` but the present one, without lane
/// transcripts. The files changed since their checkpoint are read first, newest first, in at most
/// half of the time when the archive is asked too; then the archive is asked once for all
/// directories, newest archived first, so a deadline costs the messages archived first.
fn search_other_dirs(
    scope: &HistoryScope,
    root: &Path,
    needle: &Needle,
    limit: usize,
    stop: &Stop,
) -> Result<OtherDirs> {
    let roots = OtherRoots::new(root, &scope.session_dir);
    let dirs = roots.on_disk();
    let mut found = Matches::default();
    let mut missed = Vec::new();
    let mut stopped = false;
    let mut checkpoints = HashMap::new();
    let mut archive = None;
    let opened = scope
        .archive
        .as_deref()
        .map(|path| session_archive::open_read_only_at(path, scope.archive_busy_timeout_ms));
    match opened {
        Some(Ok(_)) if stop.reached() => {
            stopped = true;
            missed.push("archived messages of other directories".to_owned());
        }
        Some(Ok(conn)) => match checkpoints_under(&conn, &roots.root) {
            Ok(under) => {
                checkpoints = under;
                archive = Some(conn);
            }
            // Every file is read instead, so only the files gone from disk are lost.
            Err(error) => missed.push(format!(
                "archived messages of files gone from disk ({error:#})"
            )),
        },
        Some(Err(error)) => missed.push(format!(
            "archived messages of files gone from disk ({error:#})"
        )),
        None => {}
    }

    let files_stop = if archive.is_some() {
        stop.halved()
    } else {
        stop.clone()
    };
    let mut changed = Vec::new();
    let mut unchanged = Vec::new();
    let mut unlisted = 0_usize;
    for dir in &dirs {
        if files_stop.reached() {
            unlisted += 1;
            continue;
        }
        for (path, modified) in jsonl_files(dir) {
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let Ok(size) = i64::try_from(meta.len()) else {
                continue;
            };
            if archived_unchanged(
                &checkpoints,
                &path.to_string_lossy(),
                modified_ms(&meta),
                size,
            ) {
                unchanged.push((modified, path));
            } else {
                changed.push((modified, path));
            }
        }
    }
    // Newest first, so the deadline leaves the oldest unread.
    changed.sort_by(|a, b| b.cmp(a));
    let mut read = HashSet::new();
    let mut unread = read_files(&changed, needle, limit, &files_stop, &mut found, &mut read)?;

    if let Some(conn) = archive {
        if stop.reached() {
            stopped = true;
            missed.push("archived messages of other directories".to_owned());
        } else {
            let searched: HashSet<&Path> = dirs.iter().map(PathBuf::as_path).collect();
            // Whether a transcript the archive did not mark is a lane's; `None` when its file is gone.
            let mut unmarked: HashMap<String, Option<bool>> = HashMap::new();
            let interrupt = stop.clone();
            let answered = archived_matches(
                &conn,
                &needle.phrase,
                needle.entry.as_deref(),
                needle.session.as_deref(),
                move || interrupt.reached(),
                |row| {
                    if stop.reached() {
                        return false;
                    }
                    let file = Path::new(&row.session_file);
                    if !file
                        .parent()
                        .is_some_and(|dir| searched.contains(dir) || roots.holds(dir))
                        || read.contains(plain_name(&row.session_file))
                    {
                        return true;
                    }
                    let lane = row.lane.or_else(|| {
                        *unmarked.entry(row.session_file.clone()).or_insert_with(|| {
                            resolve_transcript(file)
                                .and_then(|path| read_header(&path))
                                .map(|header| header.is_lane())
                        })
                    });
                    let mark = match lane {
                        Some(true) => return true,
                        Some(false) => "",
                        None => UNKNOWN_ORIGIN,
                    };
                    found.add(
                        needle,
                        mark,
                        &row.text,
                        row.timestamp_ms,
                        &row.session_id,
                        &row.entry_id,
                        usize::MAX,
                    );
                    found.trim_over(limit);
                    true
                },
            );
            match answered {
                Ok(true) => {}
                Ok(false) => {
                    stopped = true;
                    missed.push("the messages archived first of other directories".to_owned());
                }
                Err(error) => {
                    missed.push(format!(
                        "archived messages of files gone from disk ({error:#})"
                    ));
                    // The archive did not answer for the unchanged files, so they are read too.
                    unchanged.sort_by(|a, b| b.cmp(a));
                    unread += read_files(&unchanged, needle, limit, stop, &mut found, &mut read)?;
                }
            }
        }
    }
    if unread > 0 {
        stopped = true;
        missed.push(format!(
            "{unread} changed or unarchived session files of other directories"
        ));
    }
    if unlisted > 0 {
        stopped = true;
        missed.push(format!("the session files of {unlisted} other directories"));
    }
    found.trim(limit);
    Ok(OtherDirs {
        found,
        missed,
        stopped,
    })
}

/// Answers from the archive with every row except those of files read directly (changed since their checkpoint),
/// so a session file gone from disk is still found. Returns those files too. None means the archive cannot
/// answer and the caller scans every file.
fn index_answer(
    archive: &Path,
    busy_timeout_ms: u32,
    session_dir: &Path,
    needle: &Needle,
    limit: usize,
) -> Option<(Matches, Vec<PathBuf>)> {
    let dir = fs::canonicalize(session_dir).ok()?;
    let conn = session_archive::open_read_only_at(archive, busy_timeout_ms).ok()?;
    let checkpoints = session_archive::checkpoints_in_dir(&conn, &dir).ok()?;
    let mut read_directly = HashSet::new();
    let mut stale = Vec::new();
    for (path, _) in jsonl_files(&dir) {
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let Ok(size) = i64::try_from(meta.len()) else {
            continue;
        };
        let key = path.to_string_lossy().into_owned();
        if !archived_unchanged(&checkpoints, &key, modified_ms(&meta), size) {
            read_directly.insert(plain_name(&key).to_owned());
            stale.push(path);
        }
    }
    let mut matches = Matches::default();
    // A transcript first archived compressed and archived again once rewritten plain has rows under both
    // names. They tie on the read's order, so they arrive next to each other.
    let (mut last_session, mut last_entry) = (String::new(), String::new());
    // Rows arrive newest first, so the first `limit` every-word rows are the ones to keep. The read
    // stops at `limit` phrase rows.
    session_archive::search::user_rows_in_dir(&conn, &dir, limit, |row| {
        if read_directly.contains(plain_name(&row.session_file))
            || (row.entry_id == last_entry && row.session_id == last_session)
        {
            return false;
        }
        last_session.clone_from(&row.session_id);
        last_entry.clone_from(&row.entry_id);
        matches.add(
            needle,
            "",
            &row.text,
            row.timestamp_ms,
            &row.session_id,
            &row.entry_id,
            limit,
        )
    })
    .ok()?;
    Some((matches, stale))
}

/// Whether the archive has `file` as it is now. The compressed copy of an archived transcript keeps
/// its mtime and is not archived again, so a `.zst` is unchanged too when the checkpoint of the plain
/// name has its mtime.
fn archived_unchanged(
    checkpoints: &HashMap<String, (i64, i64)>,
    file: &str,
    mtime_ms: i64,
    size: i64,
) -> bool {
    checkpoints.get(file) == Some(&(mtime_ms, size))
        || file
            .strip_suffix(".zst")
            .and_then(|plain| checkpoints.get(plain))
            .is_some_and(|&(archived, _)| archived == mtime_ms)
}

/// A transcript's name without the `.zst` of its compressed form.
fn plain_name(file: &str) -> &str {
    file.strip_suffix(".zst").unwrap_or(file)
}

/// Every session file of the dir, read directly (the stale files and the fallback).
fn scan_file(path: &Path, needle: &Needle, matches: &mut Matches) -> Result<()> {
    let Ok(manager) = SessionManager::open_read_only(path) else {
        return Ok(());
    };
    let id = manager.header().id.clone();
    for entry in manager.entries()?.iter().rev() {
        let SessionEntry::Message(message) = &**entry else {
            continue;
        };
        let Message::User(user) = &message.message else {
            continue;
        };
        let text = user_message_text(&user.content);
        // The archive's row time, so an entry sorts the same here and in the archive answer.
        let timestamp_ms = i64::try_from(millis_from_iso8601(&message.timestamp)).unwrap_or(0);
        // A file is not read newest first across files, so no cap: the sort picks the newest.
        matches.add(
            needle,
            "",
            &text,
            timestamp_ms,
            &id,
            &message.id,
            usize::MAX,
        );
    }
    Ok(())
}

/// The session files of `dir`, the same enumeration the index answer uses.
fn jsonl_files_of(dir: &Path) -> Vec<PathBuf> {
    let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    jsonl_files(&dir).into_iter().map(|(path, _)| path).collect()
}

impl AgentTool for HistoryTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        let scope = self.scope.clone();
        let session = self.session.clone();
        let sessions_root = self.sessions_root.clone();
        let args = args.clone();
        // The blocking thread outlives a dropped call, so it watches the token itself.
        let cancel = cancel.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                search(
                    scope.as_ref(),
                    session.as_deref(),
                    sessions_root.as_deref(),
                    &args,
                    &cancel,
                )
            })
            .await
            .map_err(|error| anyhow!("history_search failed: {error}"))?
        })
    }
}

fn definition(default_limit: usize, all_roles_limit: Option<usize>, offers_all_dirs: bool) -> Tool {
    let mut description = format!(
        "Search the user messages of earlier sessions in this session directory, newest first. Use proactively before answering anything about past sessions, prior asks, or what was already tried - when in doubt, search first, never grep session files. The query is matched as a case-insensitive phrase in each user message, so it can match inside a word; when no message holds it, messages holding every word are returned. Each row gives the timestamp, the session, the entry id and a snippet with the match in brackets; to read a message itself, set `full`, or name its row's entry id in `entry`. A long message is cut, and the reply says how to read the rest. Returns up to `limit` rows (default {default_limit}, at most {SEARCH_MAX_LIMIT})."
    );
    let mut parameters = json!({
        "type": "object",
        "properties": {
            "query": {
                "type": "string",
                "description": "Text to find in earlier user messages",
            },
            "limit": {
                "type": "number",
                "description": format!("Maximum number of rows to return (default: {default_limit}, at most {SEARCH_MAX_LIMIT})"),
            },
            "full": {
                "type": "boolean",
                "description": format!("Return each message's text, not a snippet: at most {FULL_MESSAGE_BYTES} bytes of one message and {FULL_REPLY_BYTES} bytes in a reply"),
            },
            "entry": {
                "type": "string",
                "description": "Return only the message with this entry id from an earlier row, with its text; `query` must still match it",
            },
            "session": {
                "type": "string",
                "description": "With `entry`: the session id of its row; the message is then found much faster",
            },
            "offset": {
                "type": "number",
                "description": "With `entry`: the byte to read on from, as a cut message names it",
            },
        },
        "required": ["query"],
    });
    if offers_all_dirs {
        description.push_str(" Only this directory is searched unless `all_dirs` is set; in other directories each word of the query is matched from the start of a word.");
        parameters["properties"]["all_dirs"] = json!({
            "type": "boolean",
            "description": "Search the sessions of every directory, not only the present one",
        });
        parameters["properties"]["deadline_secs"] = json!({
            "type": "number",
            "description": format!("With `all_dirs`: the seconds to search the other directories (default: {ALL_DIRS_SECS}, at most {ALL_DIRS_MAX_SECS}); the reply says what was not searched"),
        });
    }
    if let Some(all_roles_limit) = all_roles_limit {
        description.push_str(&format!(
            " With `all_roles`, the search covers every transcript text of this session directory (user, assistant, tool-result and `!` output text; thinking blocks are left out) through the session index, newest match first. It returns up to `limit` rows (default {all_roles_limit}, at most {SEARCH_MAX_LIMIT}), names the `next:` token of a page that leaves more rows, and takes that token as `cursor` for the next page. `full`, `entry`, `session`, `offset`, `all_dirs` and `deadline_secs` do not apply to it."
        ));
        parameters["properties"]["all_roles"] = json!({
            "type": "boolean",
            "description": "Search every transcript text of this session directory (user, assistant, tool-result and `!` output), not only user messages",
        });
        parameters["properties"]["cursor"] = json!({
            "type": "string",
            "description": "With `all_roles`: the `next:` token a previous page returned, to continue after it",
        });
    }
    Tool {
        name: NAME.as_str().to_owned(),
        description,
        parameters,
    }
}

