//! The session picker's queries: which sessions a search keeps, the last entries of one session for
//! its preview, and the entry a search lands on. Session metadata is matched in memory. Transcript
//! text comes from the index, except for the live files, which are read directly.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{Connection, params_from_iter, types::Value};

use super::{MIN_INDEXED_CHARS, path_text, rows, snippet, trigram_query};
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

/// The paths of the sessions in `listings` that match `query`, under `dir` when it is set. A term
/// matches a session when it is a case-insensitive substring of the session's name, id, project or
/// first message, or of the text of one of its entries whose role is in `roles`. Different terms may
/// match in different entries. A term shorter than `MIN_INDEXED_CHARS` matches the metadata only.
/// Without `conn` only the metadata is matched. Paths in `live` are read directly, not from the index.
pub fn matching_paths(
    conn: Option<&Connection>,
    query: &Query,
    listings: &[SessionListing],
    dir: Option<&Path>,
    roles: &[String],
    live: &[PathBuf],
) -> Result<BTreeSet<PathBuf>> {
    let mut found = BTreeSet::new();
    // The index's session paths for each term, read once for all the listings.
    let mut indexed: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for listing in listings {
        let path = PathBuf::from(&listing.path);
        if dir.is_some_and(|dir| !path.starts_with(dir)) {
            continue;
        }
        let unmatched: Vec<&String> = query
            .terms
            .iter()
            .filter(|term| !metadata_matches(listing, term))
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
            let hit = if is_live(live, &path) {
                // A live file that cannot be read matches nothing, as `live_hits` skips it.
                direct_lines(&path, roles).is_ok_and(|lines| contains_term(&lines, term))
            } else {
                if !indexed.contains_key(term.as_str()) {
                    indexed.insert(
                        term.as_str(),
                        indexed_session_paths(conn, term, roles, dir)?,
                    );
                }
                indexed[term.as_str()].contains(&path_text(&path))
            };
            if !hit {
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

fn metadata_matches(listing: &SessionListing, term: &str) -> bool {
    [
        listing.name.as_deref().unwrap_or_default(),
        listing.id.as_str(),
        listing.project.as_str(),
        listing.first_message.as_str(),
    ]
    .iter()
    .any(|field| field.to_lowercase().contains(term))
}

fn contains_term(lines: &[PreviewLine], term: &str) -> bool {
    lines
        .iter()
        .any(|line| line.text.to_lowercase().contains(term))
}

/// The last `count` entries of the session at `path` whose role is in `roles`, oldest first, each
/// text cut to `chars` characters.
pub fn tail(
    conn: Option<&Connection>,
    path: &Path,
    roles: &[String],
    count: usize,
    chars: usize,
    live: &[PathBuf],
) -> Result<Vec<PreviewLine>> {
    let lines = entries(conn, path, roles, live, count)?;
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
    live: &[PathBuf],
) -> Result<Option<PreviewLine>> {
    let lines = entries(conn, path, roles, live, usize::MAX)?;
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

/// The newest `last` entries of the session at `path` in `roles`, in file order. An indexed session
/// reads its rows; a live one, or any session without `conn`, is read directly.
fn entries(
    conn: Option<&Connection>,
    path: &Path,
    roles: &[String],
    live: &[PathBuf],
    last: usize,
) -> Result<Vec<PreviewLine>> {
    match conn {
        Some(conn) if !is_live(live, path) => indexed_entries(conn, path, roles, last),
        _ => {
            let lines = direct_lines(path, roles)?;
            let start = lines.len().saturating_sub(last);
            Ok(lines.into_iter().skip(start).collect())
        }
    }
}

fn is_live(live: &[PathBuf], path: &Path) -> bool {
    live.iter().any(|candidate| candidate.as_path() == path)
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

/// The newest `last` indexed entries of `path` whose role is in `roles`, in file order.
fn indexed_entries(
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
        "SELECT role, text FROM (SELECT id, role, text FROM hit \
         WHERE session_path = ? AND role IN ({placeholders}) ORDER BY id DESC LIMIT ?) \
         ORDER BY id"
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

/// The session paths with an indexed entry whose role is in `roles` and that holds `term`, from one
/// query for every listing. The trigram query narrows the rows; `instr` keeps the ones that hold the
/// term as one run. Under one directory the rows are that directory's own files, which the picker's
/// listing reads (`session_dir = dir`), so the `hit_dir` index serves the scope.
fn indexed_session_paths(
    conn: &Connection,
    term: &str,
    roles: &[String],
    dir: Option<&Path>,
) -> Result<BTreeSet<String>> {
    if roles.is_empty() {
        return Ok(BTreeSet::new());
    }
    let (placeholders, role_values) = role_filter(roles);
    let (sql, values) = match dir {
        // Driven by the directory's rows, so `hit_dir` serves the scope; the FTS match is a set of rowids.
        Some(dir) => {
            let mut values = vec![Value::Text(path_text(dir))];
            values.extend(role_values);
            values.push(Value::Text(trigram_query(term)));
            values.push(Value::Text(term.to_owned()));
            let sql = format!(
                "SELECT DISTINCT h.session_path FROM hit h WHERE h.session_dir = ? \
                 AND h.role IN ({placeholders}) \
                 AND h.id IN (SELECT rowid FROM hit_fts WHERE hit_fts MATCH ?) \
                 AND instr(lower(h.text), lower(?)) > 0"
            );
            (sql, values)
        }
        None => {
            let mut values = vec![
                Value::Text(trigram_query(term)),
                Value::Text(term.to_owned()),
            ];
            values.extend(role_values);
            let sql = format!(
                "SELECT DISTINCT h.session_path FROM hit_fts f JOIN hit h ON h.id = f.rowid \
                 WHERE hit_fts MATCH ? AND instr(lower(h.text), lower(?)) > 0 \
                 AND h.role IN ({placeholders})"
            );
            (sql, values)
        }
    };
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
