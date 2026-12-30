//! Cross-session search over the transcript text: the messages the archive holds in `sessions.sqlite`
//! (`session_messages` and its FTS5 table), plus the text of the session files the archive has not read
//! yet (`unread`).
//!
//! A word matches a whole word of the text, and each term matches the words that start with it, so
//! `brows` finds `browser` and `rowser` finds nothing. A quoted run is a phrase of whole words. The
//! session files stay the source of truth: the archive pass writes a message after it reads its file, and
//! `unread` reads what a file gained past its checkpoint, so a search finds a message before that pass.

pub mod picker;
pub mod rows;
pub mod unread;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use chrono::{DateTime, SecondsFormat};
use rusqlite::types::Value;
use rusqlite::{Connection, ErrorCode, params_from_iter};

use frank_session::session::is_session_file_name;
use picker::Query;
pub use rows::Row;
use unread::Unread;

/// The fewest characters a picker term matches the transcript text with. A shorter term matches the
/// session's name, id, project or first message only.
pub const MIN_INDEXED_CHARS: usize = 3;

/// Words kept on each side of the match in a hit's snippet.
const WINDOW_WORDS: usize = 6;

/// What one query asks for. `dir` narrows the search to one session directory, which is how the
/// model tool stays on the workspace it runs in.
#[derive(Debug, Clone)]
pub struct Request<'a> {
    pub text: &'a str,
    pub dir: Option<&'a Path>,
    pub limit: usize,
    pub after: Option<Cursor>,
}

/// Where a page stopped, so the next call continues after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub ts_ms: i64,
    pub session_id: String,
    pub entry_id: String,
}

impl Cursor {
    pub fn token(&self) -> String {
        format!("{}:{}:{}", self.ts_ms, self.session_id, self.entry_id)
    }

    pub fn parse(token: &str) -> anyhow::Result<Self> {
        let parts: Vec<&str> = token.split(':').collect();
        let [ts_ms, session_id, entry_id] = parts.as_slice() else {
            bail!("cursor must be <millis>:<session id>:<entry id>, got {token}");
        };
        let ts_ms = ts_ms
            .parse()
            .with_context(|| format!("cursor timestamp is not a number: {token}"))?;
        Ok(Self {
            ts_ms,
            session_id: (*session_id).to_owned(),
            entry_id: (*entry_id).to_owned(),
        })
    }
}

/// One matching transcript entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub ts_ms: i64,
    pub session_id: String,
    pub entry_id: String,
    pub session_path: PathBuf,
    pub role: String,
    pub snippet: String,
}

impl Hit {
    pub fn cursor(&self) -> Cursor {
        Cursor {
            ts_ms: self.ts_ms,
            session_id: self.session_id.clone(),
            entry_id: self.entry_id.clone(),
        }
    }

    /// The entry's UTC timestamp to the millisecond, or the raw millis when they are out of range.
    pub fn timestamp(&self) -> String {
        iso_millis(self.ts_ms)
    }

    /// The row text: timestamp, session id, entry id, role and the snippet.
    pub fn text_row(&self) -> String {
        format!(
            "{} {} {} {}: {}",
            self.timestamp(),
            self.session_id,
            self.entry_id,
            self.role,
            self.snippet
        )
    }
}

/// `ms` as a UTC timestamp to the millisecond, or the raw millis when they are out of range.
pub fn iso_millis(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_else(|| ms.to_string())
}

/// One page of hits, newest first, and where the next page starts.
#[derive(Debug, Default)]
pub struct Page {
    pub hits: Vec<Hit>,
    pub next: Option<Cursor>,
}

impl Page {
    /// The page as `frank sessions search --transcripts` and `history_search` with `all_roles: true` print
    /// it: one `Hit::text_row` per line, then `next: <cursor>` when more rows follow, or `no matches` for an
    /// empty page.
    pub fn text(&self) -> String {
        if self.hits.is_empty() {
            return "no matches".to_owned();
        }
        let mut lines: Vec<String> = self.hits.iter().map(Hit::text_row).collect();
        if let Some(cursor) = &self.next {
            lines.push(format!("next: {}", cursor.token()));
        }
        lines.join("\n")
    }
}

/// Where the transcript search reads: the archive, the session root whose files the unread pass reads past
/// their checkpoints, the byte budget that pass may read, and the roles the archive writes.
#[derive(Debug, Clone)]
pub struct Scope {
    /// The directory `sessionSearch.archivePath` resolves under.
    pub agent_dir: PathBuf,
    /// `sessionSearch.archivePath`, as configured.
    pub archive_setting: Option<String>,
    pub busy_timeout_ms: u32,
    pub root: PathBuf,
    /// `sessionSearch.backfillBytesPerPass`: the session bytes one search may read.
    pub backfill_bytes: u64,
    /// `sessionSearch.archiveRoles` with the roles the archive adds itself.
    pub roles: Vec<String>,
}

/// One search's page, and how many session files the byte budget left unread.
#[derive(Debug)]
pub struct Found {
    pub page: Page,
    pub left_out: usize,
}

impl Scope {
    /// The archive, opened read-only. Before the first archive pass there is no archive file: then the search
    /// reads the session files alone, through an empty in-memory archive of the same schema, and creates nothing.
    /// A path that does not resolve or a file that does not open is an error.
    pub fn open(&self) -> anyhow::Result<Connection> {
        let archive =
            crate::session_archive::archive_path(&self.agent_dir, self.archive_setting.as_deref())?;
        if !archive.try_exists()? {
            return crate::session_archive::open(std::path::Path::new(":memory:"), u64::from(self.busy_timeout_ms));
        }
        crate::session_archive::open_read_only_at(&archive, self.busy_timeout_ms)
            .with_context(|| format!("cannot open session archive {}", archive.display()))
    }

    /// The transcript text under `root` that `archive` has not read yet, within the byte budget.
    pub fn unread(&self, archive: &Connection) -> anyhow::Result<Unread> {
        unread::read(archive, &self.root, self.backfill_bytes, &self.roles)
    }

    /// The page of `request`: the archive's messages and the unread ones, newest first.
    pub fn search(&self, request: &Request<'_>) -> anyhow::Result<Found> {
        let archive = self.open()?;
        let unread = self.unread(&archive)?;
        let page = page(&archive, &unread, request)?;
        Ok(Found {
            page,
            left_out: unread.left_out,
        })
    }
}

/// The `(mtime_ms, size)` checkpoint of every archived transcript under `root` whose last pass wrote
/// user messages, as `session_archive::checkpoints_in_dir` reads one directory. The range is an index
/// seek on the path.
pub fn checkpoints_under(
    conn: &Connection,
    root: &Path,
) -> anyhow::Result<HashMap<String, (i64, i64)>> {
    // '0' is the byte after '/', so the range is the paths under `root`.
    let checkpoints = conn
        .prepare(
            "SELECT path, mtime_ms, size FROM archived_file WHERE path > ?1 || '/' AND path < ?1 || '0' \
             AND (',' || roles || ',') LIKE '%,user,%'",
        )?
        .query_map([path_text(root)], |row| {
            Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(checkpoints)
}

/// One archived user message whose words match, of any directory.
#[derive(Debug)]
pub struct ArchivedMatch {
    pub timestamp_ms: i64,
    pub session_id: String,
    pub entry_id: String,
    pub session_file: String,
    pub text: String,
    /// Whether the transcript is a lane's; `None` when the archive did not record it.
    pub lane: Option<bool>,
}

// The text index drives the read in descending rowid, which FTS5 streams with no sort, and each
// message is sought by its rowid. Rows come newest archived first, so a caller that stops early loses
// the rows archived first. That is nearly the oldest, not exactly: a transcript archived later (a
// backfill) gives old messages high rowids.
const MATCHES: &str = "
SELECT m.timestamp_ms, f.session_id, m.entry_id, m.session_file, m.text, f.lane
FROM session_messages_fts
CROSS JOIN session_messages m ON m.id = session_messages_fts.rowid
CROSS JOIN archived_file f ON f.path = m.session_file
WHERE session_messages_fts MATCH ?1
  AND m.role = 'user'
ORDER BY session_messages_fts.rowid DESC";

// One entry is sought by its id in each file, so finding it does not walk the other matches.
const ENTRY_MATCHES: &str = "
SELECT m.timestamp_ms, f.session_id, m.entry_id, m.session_file, m.text, f.lane
FROM archived_file f
CROSS JOIN session_messages m ON m.session_file = f.path AND m.entry_id = ?2
WHERE m.role = 'user'
  AND EXISTS (SELECT 1 FROM session_messages_fts WHERE session_messages_fts MATCH ?1 AND rowid = m.id)";

// With its session the entry is one seek: the session id to its paths, then each path and the entry
// id through the unique index. The text index is not asked, since a common word costs far more there
// than the seek; the caller matches the text it is handed.
const SESSION_ENTRY_MATCHES: &str = "
SELECT m.timestamp_ms, f.session_id, m.entry_id, m.session_file, m.text, f.lane
FROM archived_file f
CROSS JOIN session_messages m ON m.session_file = f.path AND m.entry_id = ?2
WHERE f.session_id = ?3
  AND m.role = 'user'";

/// Hands `each` the archived user messages of every directory that hold every word of `text`, matched
/// from the start of a word, newest archived first, until it returns `false`; with `entry`, only the
/// messages of that entry id, and with `session` too, that session's message whatever its words.
/// `stop` ends the query also while a step of it is running. Says whether every row was handed over.
pub fn archived_matches(
    conn: &Connection,
    text: &str,
    entry: Option<&str>,
    session: Option<&str>,
    stop: impl FnMut() -> bool + Send + 'static,
    each: impl FnMut(ArchivedMatch) -> bool,
) -> anyhow::Result<bool> {
    let query = crate::session_archive::search::fts_query(text)?;
    conn.progress_handler(1000, Some(stop))?;
    let walked = walk_matches(conn, &query, entry, session, each);
    conn.progress_handler(0, None::<fn() -> bool>)?;
    match walked {
        Err(error) if error.sqlite_error_code() == Some(ErrorCode::OperationInterrupted) => {
            Ok(false)
        }
        walked => Ok(walked?),
    }
}

fn walk_matches(
    conn: &Connection,
    query: &str,
    entry: Option<&str>,
    session: Option<&str>,
    mut each: impl FnMut(ArchivedMatch) -> bool,
) -> rusqlite::Result<bool> {
    let (sql, params) = match (entry, session) {
        (None, _) => (MATCHES, [Some(query), None, None]),
        (Some(_), None) => (ENTRY_MATCHES, [Some(query), entry, None]),
        // `?1` is the query, which this one does not read.
        (Some(_), Some(_)) => (SESSION_ENTRY_MATCHES, [Some(query), entry, session]),
    };
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query(params_from_iter(params.into_iter().flatten()))?;
    while let Some(row) = rows.next()? {
        let found = ArchivedMatch {
            timestamp_ms: row.get(0)?,
            session_id: row.get(1)?,
            entry_id: row.get(2)?,
            session_file: row.get(3)?,
            text: row.get(4)?,
            lane: row.get(5)?,
        };
        if !each(found) {
            return Ok(false);
        }
    }
    Ok(true)
}

// The archive's messages that hold the query, newest first, each with its session and entry id. The
// inner query walks the messages newest first and keeps one only when its id matches, so it stops at
// the limit (the shape of `search.rs` SEARCH_LANES). `?2` is the folder's path or NULL for every folder,
// `?3`..`?5` the cursor's time, session and entry or NULL, and `?6` the limit. The folder is its own
// files only: a lane or child transcript sits in a subfolder, and its text is another agent's.
const ARCHIVE_HITS: &str = "
WITH hits AS MATERIALIZED (
  SELECT m.id, m.timestamp_ms, f.session_id, m.entry_id, m.session_file, m.role
  FROM archived_file f
  CROSS JOIN session_messages m ON m.session_file = f.path
  WHERE +m.id IN (SELECT rowid FROM session_messages_fts WHERE session_messages_fts MATCH ?1)
    AND (?2 IS NULL OR (f.path > ?2 || '/' AND f.path < ?2 || '0' AND instr(substr(f.path, length(?2) + 2), '/') = 0))
    AND (?3 IS NULL OR (m.timestamp_ms, f.session_id, m.entry_id) < (?3, ?4, ?5))
  ORDER BY m.timestamp_ms DESC, f.session_id DESC, m.entry_id DESC
  LIMIT ?6)
SELECT h.timestamp_ms, h.session_id, h.entry_id, h.session_file, h.role,
  snippet(session_messages_fts, 0, '[', ']', '...', 16)
FROM session_messages_fts
CROSS JOIN hits h ON h.id = session_messages_fts.rowid
WHERE session_messages_fts MATCH ?1
ORDER BY h.timestamp_ms DESC, h.session_id DESC, h.entry_id DESC";

/// The `MATCH` expression of one picker term: a quoted run is a phrase of whole words, and any other
/// term is a prefix of a word. Quotes inside a term are doubled, so FTS5 reads them as text.
pub(crate) fn match_term(term: &str) -> String {
    let quoted = term.replace('"', "\"\"");
    if term.contains(' ') {
        format!("\"{quoted}\"")
    } else {
        format!("\"{quoted}\"*")
    }
}

/// The `MATCH` expression of a search text: each term `Query::parse` splits out that has a letter or a
/// digit, and-ed together.
fn expression(text: &str) -> anyhow::Result<String> {
    let terms: Vec<String> = Query::parse(text)
        .terms
        .iter()
        .filter(|term| term.chars().any(char::is_alphanumeric))
        .map(|term| match_term(term))
        .collect();
    if terms.is_empty() {
        bail!("search text must not be empty");
    }
    Ok(terms.join(" AND "))
}

/// The page of `request` over the archive's messages and the unread ones, newest first. An entry both
/// hold is returned once, at its first place.
fn page(archive: &Connection, unread: &Unread, request: &Request<'_>) -> anyhow::Result<Page> {
    let query = expression(request.text)?;
    let limit = request.limit.max(1);
    let fetch = limit + 1;
    let mut hits = archive_hits(archive, &query, request, fetch)?;
    hits.extend(unread_hits(&unread.conn, &query, request, fetch)?);
    hits.sort_by(|a, b| key(b).cmp(&key(a)));
    let mut seen = HashSet::new();
    hits.retain(|hit| seen.insert((hit.session_id.clone(), hit.entry_id.clone())));
    let next = if hits.len() > limit {
        hits.truncate(limit);
        hits.last().map(Hit::cursor)
    } else {
        None
    };
    Ok(Page { hits, next })
}

/// The order of a search: newest first, then session id and entry id, the order a cursor compares.
fn key(hit: &Hit) -> (i64, &str, &str) {
    (hit.ts_ms, hit.session_id.as_str(), hit.entry_id.as_str())
}

/// The bound values of `ARCHIVE_HITS` and `unread::HITS`: the query, the folder or NULL, the cursor's
/// time, session and entry or NULL, and the limit.
fn bound(query: &str, request: &Request<'_>, limit: usize) -> anyhow::Result<Vec<Value>> {
    let (ts_ms, session_id, entry_id) = match &request.after {
        Some(after) => (
            Value::Integer(after.ts_ms),
            Value::Text(after.session_id.clone()),
            Value::Text(after.entry_id.clone()),
        ),
        None => (Value::Null, Value::Null, Value::Null),
    };
    let folder = request
        .dir
        .map_or(Value::Null, |dir| Value::Text(path_text(dir)));
    Ok(vec![
        Value::Text(query.to_owned()),
        folder,
        ts_ms,
        session_id,
        entry_id,
        Value::Integer(i64::try_from(limit)?),
    ])
}

fn archive_hits(
    conn: &Connection,
    query: &str,
    request: &Request<'_>,
    limit: usize,
) -> anyhow::Result<Vec<Hit>> {
    let mut statement = conn.prepare_cached(ARCHIVE_HITS)?;
    let hits = statement
        .query_map(params_from_iter(bound(query, request, limit)?), hit_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(hits)
}

fn unread_hits(
    conn: &Connection,
    query: &str,
    request: &Request<'_>,
    limit: usize,
) -> anyhow::Result<Vec<Hit>> {
    let mut statement = conn.prepare_cached(unread::HITS)?;
    let hits = statement
        .query_map(params_from_iter(bound(query, request, limit)?), hit_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(hits)
}

/// One hit from a row of `ARCHIVE_HITS` or `unread::HITS`: time, session id, entry id, file, role and snippet.
fn hit_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Hit> {
    Ok(Hit {
        ts_ms: row.get(0)?,
        session_id: row.get(1)?,
        entry_id: row.get(2)?,
        session_path: PathBuf::from(row.get::<_, String>(3)?),
        role: row.get(4)?,
        snippet: row.get(5)?,
    })
}

/// `text` with the words around the first case-insensitive match of `needle`, the match in
/// brackets and `...` where the window cuts the text. `needle` is lowercase and single-spaced;
/// `None` when `text` does not hold it. A match inside a word keeps that word whole, so a bracketed
/// fragment is never pulled apart from the rest of its word.
pub fn snippet(text: &str, needle: &str) -> Option<String> {
    let (at, end) = match_span(text, needle)?;
    let head: Vec<&str> = text[..at].split_whitespace().collect();
    let tail: Vec<&str> = text[end..].split_whitespace().collect();

    let mut out = String::new();
    if head.len() > WINDOW_WORDS {
        out.push_str("... ");
    }
    let lead = &head[head.len().saturating_sub(WINDOW_WORDS)..];
    if !lead.is_empty() {
        out.push_str(&lead.join(" "));
        if text[..at].ends_with(char::is_whitespace) || at == 0 {
            out.push(' ');
        }
    }
    out.push('[');
    out.push_str(&text[at..end]);
    out.push(']');
    let trail = &tail[..tail.len().min(WINDOW_WORDS)];
    if !trail.is_empty() {
        if text[end..].starts_with(char::is_whitespace) {
            out.push(' ');
        }
        out.push_str(&trail.join(" "));
    }
    if tail.len() > WINDOW_WORDS {
        out.push_str(" ...");
    }
    Some(out)
}

/// Where `text` first holds `needle`, comparing ASCII case only, as the index's tokenizer folds.
fn match_span(text: &str, needle: &str) -> Option<(usize, usize)> {
    text.char_indices()
        .map(|(at, _)| at)
        .chain(std::iter::once(text.len()))
        .find_map(|at| {
            let end = at.checked_add(needle.len())?;
            let window = text.get(at..end)?;
            window.eq_ignore_ascii_case(needle).then_some((at, end))
        })
}

/// The session files directly in `dir`, sorted by name: the files the store names like a session
/// file ([`is_session_file_name`]), so a `.jsonl` that is not a session is never read.
pub(crate) fn session_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(is_session_file_name))
        // The directory entry names its type, so only a symlink is statted here.
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| {
                kind.is_file() || (kind.is_symlink() && entry.path().is_file())
            })
        })
        .map(|entry| entry.path())
        .collect();
    files.sort();
    files
}

pub fn modified_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(frank_types::since_epoch)
        .and_then(|since| i64::try_from(since.as_millis()).ok())
        .unwrap_or(0)
}

pub(crate) fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
