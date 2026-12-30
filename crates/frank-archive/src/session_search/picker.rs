//! The session picker's queries: which sessions a search keeps, the last entries of one session for
//! its preview, and the entry a search lands on. Session metadata is matched in memory. Transcript
//! text comes from the archive's messages, or from the session file when no archive is open.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{Connection, params_from_iter, types::Value};

use super::{MIN_INDEXED_CHARS, match_term, path_text, rows, snippet};
use frank_session::session::{SessionListing, SessionManager};

/// Marks a cut text. It counts toward the character limit.
const ELLIPSIS: &str = "...";

/// A picker search: lowercase terms, every one of which a session must match.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Query {
    pub terms: Vec<String>,
}

impl Query {
    /// Splits `text` on whitespace. A double-quoted run is one term: its whitespace runs collapse
    /// to one space and its ends are trimmed, as pi's phrase match does.
    pub fn parse(text: &str) -> Query {
        let mut terms = Vec::new();
        let mut current = String::new();
        let mut quoted = false;
        for ch in text.chars() {
            match ch {
                '"' => quoted = !quoted,
                ch if ch.is_whitespace() && !quoted => push_term(&mut terms, &mut current),
                ch if ch.is_whitespace() => {
                    if !current.ends_with(' ') {
                        current.push(' ');
                    }
                }
                ch => current.push(ch),
            }
        }
        push_term(&mut terms, &mut current);
        Query { terms }
    }
}

fn push_term(terms: &mut Vec<String>, current: &mut String) {
    let term = std::mem::take(current).trim().to_lowercase();
    if !term.trim().is_empty() {
        terms.push(term);
    }
}

/// One entry of a session, as the preview shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewLine {
    pub role: String,
    pub text: String,
}

/// The paths of the root chats in `listings` that match `query`, under `dir` when it is set. A term
/// matches a session when it is a case-insensitive substring of the session's name or first message,
/// or when one of its archived messages whose role is in `roles` holds it as whole words
/// (`match_term`). The project name is matched only when `dir` is `None` (all projects), where the
/// picker row shows it; the id is never read. Different terms may match in different entries. A term
/// shorter than `MIN_INDEXED_CHARS` matches the metadata only. Without `conn` only the metadata is
/// matched.
pub fn matching_paths(
    conn: Option<&Connection>,
    query: &Query,
    listings: &[SessionListing],
    dir: Option<&Path>,
    roles: &[String],
) -> Result<BTreeSet<PathBuf>> {
    let mut found = BTreeSet::new();
    // The archived paths that hold each term, read once for all the listings.
    let mut archived: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for listing in listings {
        let path = PathBuf::from(&listing.path);
        if dir.is_some_and(|dir| !path.starts_with(dir)) {
            continue;
        }
        let project = dir.is_none().then_some(listing.project.as_str());
        let unmatched: Vec<&String> = query
            .terms
            .iter()
            .filter(|term| !metadata_matches(listing, project, term))
            .collect();
        if unmatched.is_empty() {
            found.insert(path);
            continue;
        }
        let Some(conn) = conn else {
            continue;
        };
        let mut all = true;
        for term in unmatched {
            if term.chars().count() < MIN_INDEXED_CHARS {
                all = false;
                break;
            }
            if !archived.contains_key(term.as_str()) {
                archived.insert(
                    term.as_str(),
                    archived_session_paths(conn, term, roles, dir)?,
                );
            }
            if !archived[term.as_str()].contains(&path_text(&path)) {
                all = false;
                break;
            }
        }
        if all {
            found.insert(path);
        }
    }
    Ok(found)
}

fn metadata_matches(listing: &SessionListing, project: Option<&str>, term: &str) -> bool {
    [
        listing.name.as_deref().unwrap_or_default(),
        listing.first_message.as_str(),
    ]
    .into_iter()
    .chain(project)
    .any(|field| field.to_lowercase().contains(term))
}

/// The last `count` entries of the session at `path` whose role is in `roles`, oldest first, each
/// text cut to `chars` characters.
pub fn tail(
    conn: Option<&Connection>,
    path: &Path,
    roles: &[String],
    count: usize,
    chars: usize,
) -> Result<Vec<PreviewLine>> {
    let lines = entries(conn, path, roles, count)?;
    Ok(lines
        .into_iter()
        .map(|line| PreviewLine {
            role: line.role,
            text: cut(&line.text, chars),
        })
        .collect())
}

/// The first entry of the session at `path` whose role is in `roles` and whose text holds the first
/// term of `query`, longer than `MIN_INDEXED_CHARS`, that any entry holds. The text is cut to `chars`
/// characters around the match. `None` when no term matches.
pub fn hit_line(
    conn: Option<&Connection>,
    path: &Path,
    query: &Query,
    roles: &[String],
    chars: usize,
) -> Result<Option<PreviewLine>> {
    let lines = entries(conn, path, roles, usize::MAX)?;
    for term in query
        .terms
        .iter()
        .filter(|term| term.chars().count() >= MIN_INDEXED_CHARS)
    {
        for line in &lines {
            if let Some(window) = snippet(&line.text, term) {
                return Ok(Some(PreviewLine {
                    role: line.role.clone(),
                    text: cut(&window, chars),
                }));
            }
        }
    }
    Ok(None)
}

/// The newest `last` entries of the session at `path` in `roles`, in time order. Read from the archive
/// when `conn` is given, else from the session file.
fn entries(
    conn: Option<&Connection>,
    path: &Path,
    roles: &[String],
    last: usize,
) -> Result<Vec<PreviewLine>> {
    match conn {
        Some(conn) => archived_entries(conn, path, roles, last),
        None => {
            let lines = direct_lines(path, roles)?;
            let start = lines.len().saturating_sub(last);
            Ok(lines.into_iter().skip(start).collect())
        }
    }
}

/// Every entry of the session file at `path` whose role is in `roles`, in file order, read directly.
fn direct_lines(path: &Path, roles: &[String]) -> Result<Vec<PreviewLine>> {
    let manager = SessionManager::open_read_only(path)?;
    Ok(rows::session_rows(&manager)?
        .into_iter()
        .filter(|row| roles.iter().any(|role| role.as_str() == row.role.as_ref()))
        .map(|row| PreviewLine {
            role: row.role.into_owned(),
            text: row.text,
        })
        .collect())
}

/// The newest `last` archived messages of the session at `path` whose role is in `roles`, in time order.
fn archived_entries(
    conn: &Connection,
    path: &Path,
    roles: &[String],
    last: usize,
) -> Result<Vec<PreviewLine>> {
    if roles.is_empty() {
        return Ok(Vec::new());
    }
    let (placeholders, mut values) = role_filter(roles);
    values.insert(0, Value::Text(path_text(path)));
    values.push(Value::Integer(i64::try_from(last).unwrap_or(i64::MAX)));
    let sql = format!(
        "SELECT role, text FROM (SELECT timestamp_ms, id, role, text FROM session_messages \
         WHERE session_file = ? AND role IN ({placeholders}) ORDER BY timestamp_ms DESC, id DESC LIMIT ?) \
         ORDER BY timestamp_ms, id"
    );
    let mut statement = conn.prepare(&sql)?;
    let lines = statement
        .query_map(params_from_iter(values), |row| {
            Ok(PreviewLine {
                role: row.get(0)?,
                text: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(lines)
}

/// The archived paths of the root chats under `dir` (every folder when it is `None`) with a message whose
/// role is in `roles` and which holds `term` as whole words, one query: the driver is the root chats, each
/// tested with `EXISTS` against its messages' FTS rows.
fn archived_session_paths(
    conn: &Connection,
    term: &str,
    roles: &[String],
    dir: Option<&Path>,
) -> Result<BTreeSet<String>> {
    if roles.is_empty() {
        return Ok(BTreeSet::new());
    }
    // `?1` is the term, `?2` the folder or NULL, and the roles follow from `?3`.
    let placeholders: Vec<String> = (3..3 + roles.len()).map(|n| format!("?{n}")).collect();
    let sql = format!(
        "SELECT f.path FROM archived_file f \
         WHERE COALESCE(f.lane, 0) = 0 \
           AND (?2 IS NULL OR (f.path > ?2 || '/' AND f.path < ?2 || '0')) \
           AND EXISTS (SELECT 1 FROM session_messages m WHERE m.session_file = f.path \
             AND m.role IN ({}) \
             AND +m.id IN (SELECT rowid FROM session_messages_fts WHERE session_messages_fts MATCH ?1))",
        placeholders.join(", ")
    );
    let mut values = vec![
        Value::Text(match_term(term)),
        dir.map_or(Value::Null, |dir| Value::Text(path_text(dir))),
    ];
    values.extend(roles.iter().map(|role| Value::Text(role.clone())));
    let mut statement = conn.prepare(&sql)?;
    let mut paths = BTreeSet::new();
    for row in statement.query_map(params_from_iter(values), |row| row.get::<_, String>(0))? {
        paths.insert(row?);
    }
    Ok(paths)
}

/// The SQL placeholders for `roles` and their values.
fn role_filter(roles: &[String]) -> (String, Vec<Value>) {
    let placeholders = vec!["?"; roles.len()].join(", ");
    let values = roles.iter().map(|role| Value::Text(role.clone())).collect();
    (placeholders, values)
}

/// `text` on one line, cut to `chars` characters. A cut text ends in `ELLIPSIS`, which counts toward
/// `chars`.
fn cut(text: &str, chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= chars {
        return flat;
    }
    let keep = chars.saturating_sub(ELLIPSIS.chars().count());
    let mut out: String = flat.chars().take(keep).collect();
    out.push_str(ELLIPSIS);
    out
}
