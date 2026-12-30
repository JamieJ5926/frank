//! Cross-session search: a disposable sqlite FTS5 index over the saved session transcripts.
//!
//! The session files stay the source of truth. `crate::index` reads each file once and hands it to
//! `index_file` when its modification time or size differ from its checkpoint, which rewrites that
//! file's rows. A file a running Frank is still appending to is left out of the index and read
//! directly at query time, so a live session is always searched as it stands on disk.

pub mod picker;
pub mod rows;
pub mod schema;
pub mod writepath;

pub(crate) use writepath::{checkpoint, delete_file, index_file, try_index_appended};

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use chrono::{DateTime, SecondsFormat};
use rusqlite::types::Value;
use rusqlite::{Connection, ErrorCode, params_from_iter};

use frank_session::session::{SessionManager, is_session_file_name};
pub use rows::Row;

/// The fewest characters the trigram index matches. A shorter query reads the indexed text itself.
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

    fn is_after(&self, hit: &Hit) -> bool {
        (hit.ts_ms, hit.session_id.as_str(), hit.entry_id.as_str())
            < (self.ts_ms, self.session_id.as_str(), self.entry_id.as_str())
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

/// Searches the index and the live files for `request.text`, newest first. `live` is the list the
/// catch-up just reported: those files are read directly and their indexed rows are not used.
pub fn search(conn: &Connection, request: &Request<'_>, live: &[PathBuf]) -> anyhow::Result<Page> {
    let needle = request
        .text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if needle.is_empty() {
        bail!("search text must not be empty");
    }
    let limit = request.limit.max(1);
    let scoped: Vec<&PathBuf> = live
        .iter()
        .filter(|path| request.dir.is_none_or(|dir| path.parent() == Some(dir)))
        .collect();

    let mut hits = indexed_hits(conn, &needle, request, limit + 1, &scoped)?;
    hits.extend(live_hits(&scoped, &needle, request, limit + 1)?);
    hits.sort_by(|a, b| {
        (b.ts_ms, b.session_id.as_str(), b.entry_id.as_str()).cmp(&(
            a.ts_ms,
            a.session_id.as_str(),
            a.entry_id.as_str(),
        ))
    });
    let next = if hits.len() > limit {
        hits.truncate(limit);
        hits.last().map(Hit::cursor)
    } else {
        None
    };
    Ok(Page { hits, next })
}

fn indexed_hits(
    conn: &Connection,
    needle: &str,
    request: &Request<'_>,
    limit: usize,
    live: &[&PathBuf],
) -> anyhow::Result<Vec<Hit>> {
    let mut sql =
        String::from("SELECT h.session_id, h.entry_id, h.session_path, h.ts_ms, h.role, h.text ");
    let mut values = Vec::new();
    let indexed = needle.chars().count() >= MIN_INDEXED_CHARS;
    if indexed {
        sql.push_str("FROM hit_fts f JOIN hit h ON h.id = f.rowid WHERE hit_fts MATCH ? AND ");
        values.push(Value::Text(trigram_query(needle)));
    } else {
        sql.push_str("FROM hit h WHERE ");
    }
    if let Some(dir) = request.dir {
        // A child transcript lives in a directory named after its parent's file, under `dir`, and its
        // text is another agent's, so the scope is `dir` itself and never its subdirectories.
        // Checked before the text, so text is only read for this folder's rows.
        sql.push_str("h.session_dir = ? AND ");
        values.push(Value::Text(path_text(dir)));
    }
    if indexed {
        // The trigrams narrow to a superset: a row can hold every trigram of the needle without
        // holding it as one run. `lower` folds ASCII only, the same comparison the snippet makes.
        sql.push_str("instr(lower(h.text), lower(?)) > 0");
        values.push(Value::Text(needle.to_owned()));
    } else {
        sql.push_str("h.text LIKE ? ESCAPE '\\'");
        values.push(Value::Text(format!("%{}%", escape_like(needle))));
    }
    let live_paths: Vec<String> = live.iter().map(|path| path_text(path)).collect();
    sql.push_str(" AND h.session_path NOT IN (SELECT value FROM json_each(?))");
    values.push(Value::Text(serde_json::to_string(&live_paths)?));
    if let Some(cursor) = &request.after {
        sql.push_str(" AND (h.ts_ms, h.session_id, h.entry_id) < (?, ?, ?)");
        values.push(Value::Integer(cursor.ts_ms));
        values.push(Value::Text(cursor.session_id.clone()));
        values.push(Value::Text(cursor.entry_id.clone()));
    }
    sql.push_str(" ORDER BY h.ts_ms DESC, h.session_id DESC, h.entry_id DESC LIMIT ?");
    values.push(Value::Integer(i64::try_from(limit)?));

    let needle = needle.to_lowercase();
    let mut statement = conn.prepare(&sql)?;
    let hits = statement
        .query_map(params_from_iter(values), |row| {
            let text: String = row.get(5)?;
            Ok(Hit {
                session_id: row.get(0)?,
                entry_id: row.get(1)?,
                session_path: PathBuf::from(row.get::<_, String>(2)?),
                ts_ms: row.get(3)?,
                role: row.get(4)?,
                snippet: snippet(&text, &needle).unwrap_or_default(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(hits)
}

/// The FTS5 query that narrows to the rows holding every trigram of `needle`.
///
/// The index keeps no positions, so a phrase cannot be asked of it. A row holds the needle as one
/// run only if it holds every trigram of it, so the and of those trigrams is a superset that
/// `snippet` then keeps exactly. Trigrams are whole characters, the unit the tokenizer counts.
fn trigram_query(needle: &str) -> String {
    let mut terms: Vec<String> = Vec::new();
    for window in needle
        .chars()
        .collect::<Vec<char>>()
        .windows(MIN_INDEXED_CHARS)
    {
        let trigram: String = window.iter().collect();
        let quoted = format!("\"{}\"", trigram.replace('"', "\"\""));
        if !terms.contains(&quoted) {
            terms.push(quoted);
        }
    }
    terms.join(" AND ")
}

fn live_hits(
    live: &[&PathBuf],
    needle: &str,
    request: &Request<'_>,
    limit: usize,
) -> anyhow::Result<Vec<Hit>> {
    let lowered = needle.to_lowercase();
    let mut hits = Vec::new();
    for path in live {
        let Ok(manager) = SessionManager::open_read_only(path) else {
            continue;
        };
        for row in rows::session_rows(&manager)? {
            if !row.text.to_lowercase().contains(&lowered) {
                continue;
            }
            let hit = Hit {
                ts_ms: row.ts_ms,
                session_id: row.session_id,
                entry_id: row.entry_id,
                session_path: (*path).clone(),
                role: row.role.into_owned(),
                snippet: snippet(&row.text, &lowered).unwrap_or_default(),
            };
            if request
                .after
                .as_ref()
                .is_some_and(|after| !after.is_after(&hit))
            {
                continue;
            }
            hits.push(hit);
        }
    }
    hits.sort_by(|a, b| {
        (b.ts_ms, b.session_id.as_str(), b.entry_id.as_str()).cmp(&(
            a.ts_ms,
            a.session_id.as_str(),
            a.entry_id.as_str(),
        ))
    });
    hits.truncate(limit);
    Ok(hits)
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

/// Drops the checkpoints and rows of the files under `root` that are gone, whatever folder they
/// sat in: a `/session delete` removes a session's child transcript folder with its file, and the
/// walk no longer reaches a removed folder, so the rows are matched by prefix, not by folder. A
/// file a writer removed, such as a `/session delete`, stops matching at once.
pub(crate) fn prune(
    conn: &Connection,
    root: &Path,
    present: &BTreeSet<PathBuf>,
    warnings: &mut Vec<String>,
) -> anyhow::Result<()> {
    let recorded: Vec<String> = conn
        .prepare("SELECT path FROM indexed_file")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for path in recorded {
        if !Path::new(&path).starts_with(root) {
            continue;
        }
        if !present.contains(Path::new(&path)) {
            match delete_file(conn, Path::new(&path)) {
                Ok(()) => {}
                Err(error) => warnings.push(format!("{path}: {error:#}")),
            }
        }
    }
    Ok(())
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

fn escape_like(needle: &str) -> String {
    let mut out = String::with_capacity(needle.len());
    for ch in needle.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}
