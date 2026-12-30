//! The TSV files `sessionSearch.docRoots` names, such as the prior-art index and the data catalog: each
//! row is a document of its own that stands for the file in its `path` cell.
//!
//! The rows have their own table and text index beside `doc`. Several rows may name one file, which
//! `doc.path` does not allow, and thousands of short rows in `doc_fts` would change the length and word
//! statistics its best-match order is made from, so the markdown documents would come in another order.

use std::borrow::Cow;

use chrono::{NaiveDate, NaiveTime};
use frank_fs::path_utils::expand_tilde;

use super::search::{Kind, doc_row, one_line};
use super::*;

/// `doc_table` holds each table as last read, so an unchanged one is not read again. A row is known by
/// its table and its number in it; `file` is the file it points at. `text` holds the row's own words,
/// which a hit quotes, and `rest` its other cells. `entry` marks a row that is one item of a log.
pub(super) const DDL: &str = "
CREATE TABLE IF NOT EXISTS doc_table (
  path TEXT PRIMARY KEY, mtime_ms INTEGER NOT NULL, size INTEGER NOT NULL, row_count INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS doc_table_row (
  id INTEGER PRIMARY KEY, table_path TEXT NOT NULL, row_index INTEGER NOT NULL, source TEXT NOT NULL,
  file TEXT NOT NULL, title TEXT NOT NULL, timestamp_ms INTEGER NOT NULL, text TEXT NOT NULL,
  rest TEXT NOT NULL, entry INTEGER NOT NULL,
  UNIQUE (table_path, row_index));
CREATE VIRTUAL TABLE IF NOT EXISTS doc_table_fts USING fts5(
  title, text, rest, content='doc_table_row', content_rowid='id');
CREATE TRIGGER IF NOT EXISTS doc_table_row_ai AFTER INSERT ON doc_table_row BEGIN
  INSERT INTO doc_table_fts(rowid, title, text, rest) VALUES (new.id, new.title, new.text, new.rest);
END;
CREATE TRIGGER IF NOT EXISTS doc_table_row_au AFTER UPDATE OF title, text, rest ON doc_table_row BEGIN
  INSERT INTO doc_table_fts(doc_table_fts, rowid, title, text, rest)
    VALUES ('delete', old.id, old.title, old.text, old.rest);
  INSERT INTO doc_table_fts(rowid, title, text, rest) VALUES (new.id, new.title, new.text, new.rest);
END;
CREATE TRIGGER IF NOT EXISTS doc_table_row_ad AFTER DELETE ON doc_table_row BEGIN
  INSERT INTO doc_table_fts(doc_table_fts, rowid, title, text, rest)
    VALUES ('delete', old.id, old.title, old.text, old.rest);
END;
";

/// Rows written in one transaction, so a large table never holds the write lock for all of it.
const ROW_BATCH: usize = 500;

/// The header name of the column that holds the file a row stands for.
const PATH_COLUMN: &str = "path";
/// The header name of the column that titles a row, when the table has one.
const TITLE_COLUMN: &str = "title";
/// The header name of the column that holds a row's own words, when the table has one.
const TEXT_COLUMN: &str = "text";
/// The header name of the column that says what a row is, when the table has one.
const KIND_COLUMN: &str = "kind";
/// The kinds of the prior-art index whose rows are separate items of one log file (`decisions.tsv`, the
/// memory file, the problem bank). Every other row describes the file it points at as a whole.
const ENTRY_KINDS: [&str; 3] = ["decision", "standing", "problem"];

/// `row_hits` orders.
pub(super) const NEWEST_FIRST: &str = "r.timestamp_ms DESC, r.id";
pub(super) const BEST_FIRST: &str = "bm25(doc_table_fts), r.timestamp_ms DESC, r.id";

/// Whether a `docRoots` entry names a table and not a folder of markdown files.
pub(super) fn is_table(root: &Path) -> bool {
    root.extension().is_some_and(|ext| ext == "tsv") && !root.is_dir()
}

/// Stores each row of the TSV `file`. A file whose modification time and size match the last pass is not
/// read. Rows keep their place by number, so a rewritten file updates the rows that differ and drops the
/// rows past its new end. A table with no `path` column is a warning on every pass and holds no rows. A
/// missing file is skipped like a missing folder, and its rows stay.
pub(super) fn archive_table(
    conn: &Connection,
    file: &Path,
    report: &mut Report,
) -> anyhow::Result<()> {
    let meta = match fs::metadata(file) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            report.warnings.push(format!("{}: {error}", file.display()));
            return Ok(());
        }
    };
    let file = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let table = file.to_string_lossy();
    let (mtime_ms, size) = (modified_ms(&meta), i64::try_from(meta.len())?);
    let unchanged: Option<i64> = conn
        .query_row(
            "SELECT row_count FROM doc_table WHERE path = ?1 AND mtime_ms = ?2 AND size = ?3",
            params![table, mtime_ms, size],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(row_count) = unchanged {
        report.docs_seen += usize::try_from(row_count)?;
        return Ok(());
    }
    let bytes = match fs::read(&file) {
        Ok(bytes) => bytes,
        Err(error) => {
            report.warnings.push(format!("{}: {error}", file.display()));
            return Ok(());
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let rows = table_rows(&text, file.parent().unwrap_or(Path::new("")))?;
    let has_paths = rows.is_some();
    if !has_paths {
        report.warnings.push(format!(
            "{}: no `{PATH_COLUMN}` column in its header, so none of its rows are searchable",
            file.display()
        ));
    }
    let rows = rows.unwrap_or_default();
    report.docs_seen += rows.len();
    let source = file
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();

    let mut row_index: i64 = 0;
    for batch in rows.chunks(ROW_BATCH) {
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let locked = Instant::now();
        {
            let mut write = tx.prepare_cached(
                "INSERT INTO doc_table_row \
                 (table_path, row_index, source, file, title, timestamp_ms, text, rest, entry) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
                 ON CONFLICT(table_path, row_index) DO UPDATE SET file = excluded.file, \
                 title = excluded.title, timestamp_ms = excluded.timestamp_ms, text = excluded.text, \
                 rest = excluded.rest, entry = excluded.entry \
                 WHERE (doc_table_row.file, doc_table_row.title, doc_table_row.timestamp_ms, \
                 doc_table_row.text, doc_table_row.rest, doc_table_row.entry) IS NOT (excluded.file, \
                 excluded.title, excluded.timestamp_ms, excluded.text, excluded.rest, excluded.entry)",
            )?;
            for row in batch {
                row_index += 1;
                report.docs_updated += write.execute(params![
                    table,
                    row_index,
                    source,
                    row.file,
                    row.title,
                    row.date_ms.unwrap_or(mtime_ms),
                    row.text,
                    row.rest,
                    row.entry
                ])?;
            }
        }
        commit_then_leave_gap(tx, locked)?;
    }

    // Last, so a pass that stops before here reads the file again.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM doc_table_row WHERE table_path = ?1 AND row_index > ?2",
        params![table, row_index],
    )?;
    if has_paths {
        tx.execute(
            "INSERT OR REPLACE INTO doc_table (path, mtime_ms, size, row_count) VALUES (?1, ?2, ?3, ?4)",
            params![table, mtime_ms, size, row_index],
        )?;
    } else {
        tx.execute("DELETE FROM doc_table WHERE path = ?1", params![table])?;
    }
    tx.commit()?;
    Ok(())
}

/// Whether the archive has the table of rows. A search opens the archive read-only, so one last written
/// by an older build may not have it.
fn has_table(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'doc_table_row')",
        [],
        |row| row.get(0),
    )
}

/// The rows of every table.
pub(super) fn row_count(conn: &Connection) -> rusqlite::Result<i64> {
    if !has_table(conn)? {
        return Ok(0);
    }
    conn.query_row("SELECT COUNT(*) FROM doc_table_row", [], |row| row.get(0))
}

/// The table rows that match `query`, in `order`, up to `limit`, each as a hit on the file it points
/// at. A row that points at a document in `shown` is left out, so a report found by its own text is not
/// printed again. Of the rows that describe one file, from one table or several, only the first in
/// `order` is kept. An entry of a log is an item of its own: it is kept beside the other rows of its
/// file. `source` is the table's file name, when one is asked for.
pub(super) fn row_hits(
    conn: &Connection,
    query: &str,
    limit: usize,
    source: Option<&str>,
    order: &str,
    shown: &[Hit],
) -> anyhow::Result<Vec<Hit>> {
    if limit == 0 || !has_table(conn)? {
        return Ok(Vec::new());
    }
    let documents: HashSet<String> = shown
        .iter()
        .filter(|hit| hit.kind != Kind::Message)
        .map(|hit| hit.session_file.clone())
        .collect();
    // The files a kept row already describes.
    let mut described = HashSet::new();
    // The walk has no LIMIT, because a row left out must not use up the limit, and the snippet is made
    // only for a row that is kept.
    let mut walk = conn.prepare(&format!(
        "SELECT r.timestamp_ms, r.title, r.file, r.source, '', r.id, r.entry \
         FROM doc_table_fts JOIN doc_table_row r ON r.id = doc_table_fts.rowid \
         WHERE doc_table_fts MATCH ?1 AND (?2 IS NULL OR r.source = ?2) ORDER BY {order}"
    ))?;
    let mut snippet = conn.prepare(
        "SELECT snippet(doc_table_fts, 1, '[', ']', '...', 16) FROM doc_table_fts \
         WHERE doc_table_fts MATCH ?1 AND rowid = ?2",
    )?;
    let mut rows = walk.query(params![query, source])?;
    let mut hits = Vec::new();
    while hits.len() < limit {
        let Some(row) = rows.next()? else {
            break;
        };
        let mut hit = doc_row(row)?;
        let entry: bool = row.get(6)?;
        if is_shown(&documents, &hit.session_file)
            || (!entry && is_shown(&described, &hit.session_file))
        {
            continue;
        }
        if !entry {
            if let Ok(real) = fs::canonicalize(&hit.session_file) {
                described.insert(real.to_string_lossy().into_owned());
            }
            described.insert(hit.session_file.clone());
        }
        let quote: String =
            snippet.query_row(params![query, row.get::<_, i64>(5)?], |row| row.get(0))?;
        hit.quote = one_line(&quote);
        hit.kind = Kind::TableRow;
        hits.push(hit);
    }
    Ok(hits)
}

/// Whether `file` is one of the files in `shown`. Documents are stored by their real path, and a table
/// may spell the same file through a symlink.
fn is_shown(shown: &HashSet<String>, file: &str) -> bool {
    !shown.is_empty()
        && (shown.contains(file)
            || fs::canonicalize(file)
                .is_ok_and(|real| real.to_str().is_some_and(|real| shown.contains(real))))
}

/// One row of a table, as it is stored.
struct TableRow {
    /// The file the row points at.
    file: String,
    title: String,
    /// UTC midnight of the row's first cell that is a date, in epoch milliseconds.
    date_ms: Option<i64>,
    /// The row's own words: its `text` cell, or else its cells other than the path, the kind and dates,
    /// with tabs between them.
    text: String,
    /// Its other cells that are not empty, with tabs between them.
    rest: String,
    /// Whether the row's kind is one of [`ENTRY_KINDS`].
    entry: bool,
}

/// The rows of a table that name a file. Blank lines and lines that start with `#` are not rows; the
/// first other line is the header. `None` when the header has no `path` column. A relative path is
/// taken from `dir`, the table's own folder, and a leading `~` is the home directory.
fn table_rows(text: &str, dir: &Path) -> anyhow::Result<Option<Vec<TableRow>>> {
    let mut lines = text
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty());
    let header = cells(lines.next().unwrap_or_default());
    let column = |name: &str| header.iter().position(|cell| cell.trim() == name);
    let Some(path_at) = column(PATH_COLUMN) else {
        return Ok(None);
    };
    let title_at = column(TITLE_COLUMN);
    let text_at = column(TEXT_COLUMN);
    let kind_at = column(KIND_COLUMN);
    let mut rows = Vec::new();
    for line in lines {
        let cells = cells(line);
        let cell = |at: usize| {
            cells
                .get(at)
                .map(|cell| cell.trim())
                .filter(|cell| !cell.is_empty())
        };
        let Some(path) = cell(path_at) else {
            continue;
        };
        let file = dir.join(expand_tilde(path)?);
        let title = title_at.and_then(cell).map_or_else(
            || {
                file.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            },
            str::to_owned,
        );
        let text_cell_at = text_at.filter(|&at| cell(at).is_some());
        let (own, rest): (Vec<usize>, Vec<usize>) = (0..cells.len())
            .filter(|&at| cell(at).is_some())
            .partition(|&at| match text_cell_at {
                Some(text_at) => at == text_at,
                None => {
                    at != path_at && Some(at) != kind_at && cell(at).and_then(date_ms).is_none()
                }
            });
        let joined = |columns: Vec<usize>| {
            columns
                .into_iter()
                .filter_map(cell)
                .collect::<Vec<_>>()
                .join("\t")
        };
        rows.push(TableRow {
            file: file.to_string_lossy().into_owned(),
            title,
            date_ms: (0..cells.len()).filter_map(cell).find_map(date_ms),
            entry: kind_at
                .and_then(cell)
                .is_some_and(|kind| ENTRY_KINDS.contains(&kind)),
            text: joined(own),
            rest: joined(rest),
        });
    }
    Ok(Some(rows))
}

fn date_ms(cell: &str) -> Option<i64> {
    NaiveDate::parse_from_str(cell, "%Y-%m-%d")
        .ok()
        .map(|date| date.and_time(NaiveTime::MIN).and_utc().timestamp_millis())
}

/// The cells of one line. Python's `csv`, which writes both tables, puts a cell that holds a quote or a
/// tab in double quotes; any other cell is taken as it is written.
fn cells(line: &str) -> Vec<Cow<'_, str>> {
    let mut cells = Vec::new();
    let mut rest = Some(line);
    while let Some(text) = rest {
        let (cell, after) = quoted_cell(text).unwrap_or_else(|| match text.split_once('\t') {
            Some((cell, after)) => (Cow::Borrowed(cell), Some(after)),
            None => (Cow::Borrowed(text), None),
        });
        cells.push(cell);
        rest = after;
    }
    cells
}

/// The content of the quoted cell `text` starts with, and what follows its tab. `None` when `text` does
/// not start with a cell that is quoted from end to end.
fn quoted_cell(text: &str) -> Option<(Cow<'_, str>, Option<&str>)> {
    let mut rest = text.strip_prefix('"')?;
    let mut cell = String::new();
    loop {
        let (part, after) = rest.split_once('"')?;
        cell.push_str(part);
        if let Some(more) = after.strip_prefix('"') {
            cell.push('"');
            rest = more;
        } else if after.is_empty() {
            return Some((Cow::Owned(cell), None));
        } else {
            return after
                .strip_prefix('\t')
                .map(|next| (Cow::Owned(cell), Some(next)));
        }
    }
}
