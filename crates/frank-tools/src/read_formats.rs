use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, types::ValueRef};
use serde_json::Value;

use crate::archive::read_member_capped;

/// `max_archive_member_bytes` is `read.archiveMemberMaxBytes`, the cap on one archive member.
/// `max_sqlite_rows` is `read.sqliteRowsMax`, the most rows one SQLite read returns.
/// A `raw` read resolves members and tables but converts no file named directly: the caller reads
/// that file's own bytes.
pub(crate) fn read_path(
    path: &str,
    raw: bool,
    cwd: &Path,
    admit: impl Fn(&Path) -> Result<()>,
    max_archive_member_bytes: usize,
    max_sqlite_rows: usize,
) -> Result<Option<(String, PathBuf)>> {
    let direct = frank_fs::path_utils::resolve_read_path(path, cwd)?;
    if direct.is_file() {
        if raw {
            return Ok(None);
        }
        admit(&direct)?;
        if is_notebook(&direct) {
            return Ok(Some((notebook_text(&direct)?, direct)));
        }
        if is_sqlite(&direct) {
            return Ok(Some((sqlite_text(&direct, None, max_sqlite_rows)?, direct)));
        }
        if is_archive(&direct) {
            return Ok(Some((
                archive_text(&direct, None, max_archive_member_bytes)?,
                direct,
            )));
        }
        return Ok(None);
    }

    for (container, member) in split_container(path) {
        let target = frank_fs::path_utils::resolve_read_path(container, cwd)?;
        if !target.is_file() {
            continue;
        }
        admit(&target)?;
        if is_sqlite(&target) {
            return Ok(Some((
                sqlite_text(&target, Some(member), max_sqlite_rows)?,
                target,
            )));
        }
        if is_archive(&target) {
            return Ok(Some((
                archive_text(&target, Some(member), max_archive_member_bytes)?,
                target,
            )));
        }
        break;
    }
    Ok(None)
}

/// Every way to cut `path` into a container and a member or query: after each archive or database
/// extension that `:` or `?` follows, shortest container first. The member or SQL may name such a
/// file itself, so the caller takes the first cut whose container is a file.
fn split_container(path: &str) -> Vec<(&str, &str)> {
    let lower = path.to_ascii_lowercase();
    let extensions = [
        ".sqlite", ".sqlite3", ".db", ".db3", ".zip", ".tar", ".tgz", ".tar.gz",
    ];
    let mut ends: Vec<usize> = extensions
        .iter()
        .flat_map(|ext| lower.match_indices(ext).map(|(at, _)| at + ext.len()))
        .filter(|&end| matches!(path.as_bytes().get(end), Some(b':' | b'?')))
        .collect();
    ends.sort_unstable();
    ends.into_iter()
        .map(|end| (&path[..end], &path[end + 1..]))
        .collect()
}

fn is_notebook(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("ipynb"))
}

fn is_sqlite(path: &Path) -> bool {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "sqlite" | "sqlite3" | "db" | "db3"
    ) && File::open(path)
        .and_then(|mut f| {
            let mut header = [0u8; 16];
            f.read_exact(&mut header).map(|_| header)
        })
        .is_ok_and(|header| &header == b"SQLite format 3\0")
}

fn is_archive(path: &Path) -> bool {
    let name = path.to_string_lossy().to_ascii_lowercase();
    name.ends_with(".zip")
        || name.ends_with(".tar")
        || name.ends_with(".tgz")
        || name.ends_with(".tar.gz")
}

fn notebook_text(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut notebook: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid notebook JSON in {}", path.display()))?;
    let cells = match notebook.get_mut("cells").map(Value::take) {
        Some(Value::Array(cells)) => cells,
        _ => Vec::new(),
    };
    let mut output = String::new();
    for (index, cell) in cells.iter().enumerate() {
        let kind = cell
            .get("cell_type")
            .and_then(Value::as_str)
            .unwrap_or("raw");
        output.push_str(&format!("# %% [{kind}] cell:{index}\n"));
        if let Some(source) = cell.get("source") {
            append_json_lines(source, &mut output);
        }
        if !output.ends_with('\n') {
            output.push('\n');
        }
    }
    Ok(output)
}

fn append_json_lines(value: &Value, output: &mut String) {
    match value {
        Value::String(text) => output.push_str(text),
        Value::Array(lines) => {
            for line in lines {
                if let Some(line) = line.as_str() {
                    output.push_str(line);
                }
            }
        }
        _ => {}
    }
}

fn sqlite_text(path: &Path, selector: Option<&str>, max_rows: usize) -> Result<String> {
    let connection = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("cannot open SQLite database {}", path.display()))?;
    connection.execute_batch("PRAGMA query_only=ON")?;
    match selector {
        None | Some("") => sqlite_tables(&connection),
        Some(selector) if selector.starts_with("q=") => {
            let params = url::form_urlencoded::parse(selector.as_bytes())
                .collect::<std::collections::BTreeMap<_, _>>();
            let query = params.get("q").map(|q| q.as_ref()).unwrap_or_default();
            let limit = params
                .get("limit")
                .and_then(|n| n.parse().ok())
                .unwrap_or(20)
                .min(max_rows);
            let offset = params
                .get("offset")
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            sqlite_query(&connection, query, limit, offset, true)
        }
        Some(selector) => {
            let (table, query) = selector.split_once('?').unwrap_or((selector, ""));
            if let Some((table, key)) = table.split_once(':') {
                if !query.is_empty() {
                    bail!("row lookup does not accept query parameters");
                }
                sqlite_row(&connection, table, key)
            } else if query.is_empty() {
                sqlite_schema(&connection, table)
            } else {
                let params = parse_query(query)?;
                sqlite_table_query(&connection, table, &params, max_rows)
            }
        }
    }
}

fn sqlite_tables(connection: &Connection) -> Result<String> {
    let mut statement = connection.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = String::from("Tables\n======\n");
    for row in rows {
        let table = row?;
        let count: i64 = connection.query_row(
            &format!("SELECT count(*) FROM {}", quote_ident(&table)),
            [],
            |row| row.get(0),
        )?;
        out.push_str(&format!("{table}\t{count} rows\n"));
    }
    Ok(out)
}

fn sqlite_schema(connection: &Connection, table: &str) -> Result<String> {
    let sql: String = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
            [table],
            |row| row.get(0),
        )
        .with_context(|| format!("unknown SQLite table: {table}"))?;
    let mut out = format!("{sql}\n\n");
    out.push_str(&sqlite_query(
        connection,
        &format!("SELECT * FROM {}", quote_ident(table)),
        5,
        0,
        false,
    )?);
    Ok(out)
}

fn sqlite_row(connection: &Connection, table: &str, key: &str) -> Result<String> {
    let mut statement =
        connection.prepare(&format!("PRAGMA table_info({})", quote_ident(table)))?;
    let columns = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(1)?, row.get::<_, i64>(5)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if columns.is_empty() {
        bail!("unknown SQLite table: {table}");
    }
    let keys = columns.iter().filter(|(_, pk)| *pk > 0).collect::<Vec<_>>();
    let column = if keys.len() == 1 {
        quote_ident(&keys[0].0)
    } else {
        "rowid".to_owned()
    };
    let escaped = key.replace('\'', "''");
    sqlite_query(
        connection,
        &format!(
            "SELECT * FROM {} WHERE {column} = '{escaped}'",
            quote_ident(table)
        ),
        1,
        0,
        false,
    )
}

fn sqlite_table_query(
    connection: &Connection,
    table: &str,
    params: &std::collections::BTreeMap<String, String>,
    max_rows: usize,
) -> Result<String> {
    let limit = params
        .get("limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(20)
        .min(max_rows);
    let offset = params
        .get("offset")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let order = params
        .get("order")
        .map(|s| {
            let (column, direction) = s.split_once(':').unwrap_or((s.as_str(), "asc"));
            format!(
                " ORDER BY {} {}",
                quote_ident(column),
                if direction.eq_ignore_ascii_case("desc") {
                    "DESC"
                } else {
                    "ASC"
                }
            )
        })
        .unwrap_or_default();
    let where_clause = params
        .get("where")
        .map(|s| format!(" WHERE {s}"))
        .unwrap_or_default();
    sqlite_query(
        connection,
        &format!("SELECT * FROM {}{where_clause}{order}", quote_ident(table)),
        limit,
        offset,
        true,
    )
}

/// `report_more` appends a notice when rows remain past `limit`; a caller that fixes its own row
/// count, such as the schema sample, leaves it off.
fn sqlite_query(
    connection: &Connection,
    query: &str,
    limit: usize,
    offset: usize,
    report_more: bool,
) -> Result<String> {
    if query.trim().is_empty() {
        bail!("SQLite query is empty");
    }
    let mut statement = connection.prepare(query)?;
    if !statement.readonly() {
        bail!("SQLite query must be read-only");
    }
    let names = statement
        .column_names()
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();
    let mut rows = statement.query([])?;
    let mut values = Vec::new();
    let mut stepped = 0usize;
    let end = offset.saturating_add(limit);
    let mut more = false;
    while let Some(row) = rows.next()? {
        if stepped >= end {
            more = true;
            break;
        }
        if stepped >= offset {
            values.push(
                (0..names.len())
                    .map(|index| value_text(row.get_ref(index).unwrap_or(ValueRef::Null)))
                    .collect::<Vec<_>>(),
            );
        }
        stepped += 1;
    }
    let mut out = render_table(&names, &values)?;
    if report_more && more && !values.is_empty() {
        out.push_str(&format!(
            "\n[Showing rows {}-{}; more rows follow. Add limit= and offset=]",
            offset + 1,
            offset + values.len()
        ));
    }
    Ok(out)
}

fn render_table(names: &[String], rows: &[Vec<String>]) -> Result<String> {
    if names.is_empty() {
        return Ok(String::new());
    }
    let mut out = String::new();
    out.push_str(&names.join(" | "));
    out.push('\n');
    out.push_str(&names.iter().map(|_| "---").collect::<Vec<_>>().join(" | "));
    out.push('\n');
    for row in rows {
        out.push_str(&row.join(" | "));
        out.push('\n');
    }
    Ok(out.trim_end_matches('\n').to_owned())
}

fn value_text(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => "NULL".into(),
        ValueRef::Integer(value) => value.to_string(),
        ValueRef::Real(value) => value.to_string(),
        ValueRef::Text(value) => String::from_utf8_lossy(value).into_owned(),
        ValueRef::Blob(value) => format!("<blob {} bytes>", value.len()),
    }
}

fn quote_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn parse_query(query: &str) -> Result<std::collections::BTreeMap<String, String>> {
    let mut values = std::collections::BTreeMap::new();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if !matches!(key.as_ref(), "limit" | "offset" | "order" | "where") {
            bail!("unknown SQLite query parameter: {key}");
        }
        values.insert(key.into_owned(), value.into_owned());
    }
    Ok(values)
}

fn archive_text(
    path: &Path,
    member: Option<&str>,
    max_archive_member_bytes: usize,
) -> Result<String> {
    let name = path.to_string_lossy().to_ascii_lowercase();
    if name.ends_with(".zip") {
        let file = File::open(path)?;
        let mut archive = zip::ZipArchive::new(file)?;
        return match member {
            None | Some("") => {
                let mut out = String::new();
                for index in 0..archive.len() {
                    let entry = archive.by_index(index)?;
                    out.push_str(entry.name());
                    out.push('\n');
                }
                Ok(out.trim_end_matches('\n').to_owned())
            }
            Some(member) => {
                let mut entry = archive.by_name(member)?;
                let what = format!("archive member {member}");
                let size = entry.size();
                // A symlink member's content is its target path.
                let is_link = entry.is_symlink();
                let bytes = read_member_capped(
                    &mut entry,
                    &what,
                    size,
                    max_archive_member_bytes,
                    "read.archiveMemberMaxBytes",
                    max_archive_member_bytes,
                )?;
                if is_link {
                    bail!("{what} is a link to {}", String::from_utf8_lossy(&bytes));
                }
                String::from_utf8(bytes)
                    .with_context(|| format!("archive entry is not UTF-8: {member}"))
            }
        };
    }
    let file = File::open(path)?;
    let mut archive = tar::Archive::new(if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Box::new(flate2::read::GzDecoder::new(file)) as Box<dyn Read>
    } else {
        Box::new(file)
    });
    let mut selected = None;
    let mut out = String::new();
    for item in archive.entries()? {
        let mut entry = item?;
        let entry_name = entry.path()?.to_string_lossy().into_owned();
        if let Some(member) = member {
            if entry_name == member {
                let what = format!("archive member {entry_name}");
                // A tar link stores no bytes of its own.
                let kind = entry.header().entry_type();
                if kind.is_hard_link() || kind.is_symlink() {
                    let target = entry.link_name()?.unwrap_or_default();
                    bail!("{what} is a link to {}", target.display());
                }
                let size = entry.header().size()?;
                let bytes = read_member_capped(
                    &mut entry,
                    &what,
                    size,
                    max_archive_member_bytes,
                    "read.archiveMemberMaxBytes",
                    max_archive_member_bytes,
                )?;
                selected = Some(String::from_utf8(bytes)?);
                break;
            }
        } else {
            out.push_str(&entry_name);
            out.push('\n');
        }
    }
    selected
        .or_else(|| {
            if member.is_none() {
                Some(out.trim_end_matches('\n').to_owned())
            } else {
                None
            }
        })
        .ok_or_else(|| anyhow!("archive member not found: {}", member.unwrap_or_default()))
}
