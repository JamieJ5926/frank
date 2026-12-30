//! Cold session storage: sealed SQLite files on slow disk and the hot `cold_segment` catalog
//! that names them. A cold file holds the same `session_messages` rows as the hot archive, either
//! as a plain table or with each row's text zstd-compressed against a dictionary in the file.
//! Paths in the catalog are relative to the configured cold directory, so no machine path is
//! stored.

use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::io::{Cursor, ErrorKind, Read};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use frank_fs::path_utils::resolve_under;
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use super::redact;

/// The hot catalog of cold segment files. `name` is the file's path relative to the cold
/// directory; `rows`, `min_ts_ms`, `max_ts_ms` and `sha256` describe the sealed file; `state` is
/// `open` while a file is being written and `sealed` once it is complete.
pub const SEGMENT_DDL: &str = "CREATE TABLE IF NOT EXISTS cold_segment (
  name TEXT PRIMARY KEY,
  format TEXT NOT NULL,
  rows INTEGER NOT NULL,
  min_ts_ms INTEGER,
  max_ts_ms INTEGER,
  sha256 TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('open', 'sealed'))
);
-- The transcripts whose rows up to sealed_ms were moved to a cold file. session_file has no .zst suffix, so a transcript compressed later is the same key.
CREATE TABLE IF NOT EXISTS cold_session (
  session_file TEXT PRIMARY KEY, session_id TEXT NOT NULL, sealed_ms INTEGER NOT NULL, segment TEXT NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS cold_session_id ON cold_session(session_id);
-- A seal writes its file's row before the file gets its name, and the registration removes it: a row left here names the file of a stopped seal.
CREATE TABLE IF NOT EXISTS cold_pending (
  name TEXT PRIMARY KEY, sha256 TEXT NOT NULL, archive TEXT NOT NULL
) WITHOUT ROWID;
-- Every writer inserts through this: a sealed row read again from its transcript is not written back.
-- A row with seq -2 is one the hit move stores for a sealed session whose cold copy does not take its role;
-- it passes, and the seal never copies or deletes it. The new name is created before the old trigger is dropped,
-- so an ordinary old row is refused at every moment of the upgrade (each statement commits on its own).
CREATE TRIGGER IF NOT EXISTS session_messages_sealed_cold BEFORE INSERT ON session_messages
WHEN NEW.seq <> -2 AND NEW.timestamp_ms > 0 AND NEW.timestamp_ms <= (SELECT sealed_ms FROM cold_session WHERE session_file =
  CASE WHEN NEW.session_file LIKE '%.zst' THEN substr(NEW.session_file, 1, length(NEW.session_file) - 4) ELSE NEW.session_file END)
BEGIN SELECT RAISE(IGNORE); END;
DROP TRIGGER IF EXISTS session_messages_sealed;";

/// The `cold_session` key of the transcript at `path`: the path without a trailing `.zst`.
pub(super) fn seal_key(path: &str) -> &str {
    path.strip_suffix(".zst").unwrap_or(path)
}

/// Gives `file`, another copy of the sealed session `session_id`, that session's newest seal, so
/// the rows already moved to a cold file are not written back under the new path.
pub(super) fn carry_seal(tx: &Connection, session_id: &str, file: &str) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT OR IGNORE INTO cold_session (session_file, session_id, sealed_ms, segment)
         SELECT ?1, session_id, sealed_ms, segment FROM cold_session
         WHERE session_id = ?2 ORDER BY sealed_ms DESC LIMIT 1",
    )?
    .execute(params![seal_key(file), session_id])?;
    Ok(())
}

/// One row of the hot `cold_segment` catalog.
///
/// The cold file's schema (documented in `docs/sessions.md`) has a `message` table with every hot
/// `session_messages` column except `text`, a `text_z` compressed against the file's `dict` row, a
/// `session_messages` view with `frank_unzstd(text_z) AS text`, and an external-content
/// `session_messages_fts` index rebuilt once when the file is sealed. Readers call `register_unzstd`
/// on the connection before selecting text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub name: String,
    pub format: String,
    pub rows: i64,
    pub min_ts_ms: Option<i64>,
    pub max_ts_ms: Option<i64>,
    pub sha256: String,
    pub state: String,
}

/// Registers `frank_unzstd(blob)` on `conn`, decompressing a cold row's `text_z` with the
/// dictionary row in `dict`. SQL NULL in gives SQL NULL out.
pub fn register_unzstd(conn: &rusqlite::Connection) -> Result<()> {
    let dictionary: Vec<u8> = conn
        .query_row("SELECT bytes FROM dict ORDER BY id LIMIT 1", [], |row| {
            row.get(0)
        })
        .context("cold file has no dictionary row in dict")?;
    let dictionary = zstd::dict::DecoderDictionary::copy(&dictionary);
    conn.create_scalar_function(
        "frank_unzstd",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        move |ctx| {
            let blob = ctx.get::<Option<Vec<u8>>>(0)?;
            let Some(blob) = blob else {
                return Ok(None);
            };
            let mut decoder =
                zstd::stream::Decoder::with_prepared_dictionary(Cursor::new(blob), &dictionary)
                    .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))?;
            let mut text = Vec::new();
            decoder
                .read_to_end(&mut text)
                .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))?;
            let text = String::from_utf8(text)
                .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))?;
            Ok(Some(text))
        },
    )?;
    Ok(())
}

/// The configured cold directory, or `None` when the setting is unset or blank.
pub fn cold_dir(agent_dir: &Path, configured: Option<&str>) -> Result<Option<PathBuf>> {
    let Some(configured) = configured.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    resolve_under(agent_dir, configured, "", "sessionSearch.coldDir")
        .map(Some)
        .context("cannot resolve sessionSearch.coldDir")
}

/// Where the catalogued file of `segment` lies. Lexical, because a name may start with `..`.
pub fn segment_path(cold_dir: &Path, segment: &Segment) -> Result<PathBuf> {
    absolute_normalized(&cold_dir.join(&segment.name))
}

/// Opens the sealed file at the absolute `path` for reading. `immutable=1` makes SQLite take no lock
/// and create no `-wal` or `-shm` beside it, which is right only because a registered file is sealed.
/// The row counts then describe the same main-file bytes the sha256 covers.
pub(super) fn open_immutable(path: &Path) -> Result<Connection> {
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri.push_str("?immutable=1");
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("cannot open cold file {} read-only", path.display()))?;
    conn.execute_batch("PRAGMA query_only = ON")
        .with_context(|| format!("cannot make {} read-only", path.display()))?;
    Ok(conn)
}

pub(super) fn open_segment(path: &Path, segment: &Segment) -> Result<Connection> {
    let conn = open_immutable(path)?;
    if segment.format == "zstd" {
        register_unzstd(&conn)?;
    }
    Ok(conn)
}

/// The quick check of a registered file, which reads a few pages whatever its size: the file is
/// there, is as long as its SQLite header says, and opens. The error says which of these fails.
/// Damage inside the file shows only in its sha256.
pub fn check_segment(cold_dir: &Path, segment: &Segment) -> Result<Metadata> {
    let path = segment_path(cold_dir, segment)?;
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => bail!("is missing"),
        Err(error) => return Err(error).context("cannot be read"),
    };
    if !metadata.is_file() {
        bail!("is not a regular file");
    }
    let bytes = metadata.len();
    let mut header = [0u8; 100];
    if bytes < header.len() as u64 {
        bail!("has the wrong size: {bytes} bytes");
    }
    File::open(&path)
        .and_then(|mut file| file.read_exact(&mut header))
        .context("cannot be read")?;
    if let Some(expected) = header_bytes(&header) {
        // SQLite accepts a plain database with unused bytes after its last page; a seal leaves none.
        if bytes < expected || (bytes > expected && segment.format == "zstd") {
            bail!("has the wrong size: {bytes} bytes, its header says {expected}");
        }
    }
    open_segment(&path, segment)
        .and_then(|conn| {
            conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))?;
            Ok(())
        })
        .context("cannot be opened")?;
    Ok(metadata)
}

/// The database size an SQLite file header states: the page size at byte 16 times the page count at
/// byte 28. The count is valid only when the change counter at byte 24 equals the one at byte 92.
fn header_bytes(header: &[u8; 100]) -> Option<u64> {
    let word = |at: usize| {
        u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    let page = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65_536,
        size => u64::from(size),
    };
    let pages = u64::from(word(28));
    (word(24) == word(92) && page > 0 && pages > 0).then_some(page * pages)
}

/// Adds the cold file `file` to the hot catalog in `hot`. `cold_dir` is the configured cold
/// directory the catalog's relative `name` is measured from. The cold file is opened read-only
/// and never written.
pub fn add_segment(hot: &Connection, cold_dir: &Path, file: &Path) -> Result<Segment> {
    let segment = describe_segment(cold_dir, file)?;
    catalog_segment(hot, &segment)?;
    Ok(segment)
}

/// The catalog row of the cold file `file`, read from the file alone, its sha256 included.
pub(super) fn describe_segment(cold_dir: &Path, file: &Path) -> Result<Segment> {
    if cold_dir.as_os_str().is_empty() {
        bail!("cold directory is empty");
    }
    let cold_dir = absolute_normalized(cold_dir)?;
    let file_abs = absolute_normalized(file)?;
    let metadata = std::fs::metadata(&file_abs)
        .with_context(|| format!("cold file {} does not exist", file.display()))?;
    if !metadata.is_file() {
        bail!("cold file {} is not a regular file", file.display());
    }
    let name = relative_path(&cold_dir, &file_abs)
        .to_str()
        .with_context(|| format!("cold file path is not valid UTF-8: {}", file.display()))?
        .to_string();

    let conn = open_immutable(&file_abs)?;

    let format = detect_format(&conn, &file_abs)
        .with_context(|| format!("cannot read the format of cold file {}", file_abs.display()))?;
    let source = match format.as_str() {
        "plain" => "session_messages",
        _ => "message",
    };
    let (rows, min_ts_ms, max_ts_ms): (i64, Option<i64>, Option<i64>) = conn
        .query_row(
            &format!("SELECT count(*), min(timestamp_ms), max(timestamp_ms) FROM {source}"),
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .with_context(|| format!("cannot read row summary from {}", file.display()))?;
    let sha256 = crate::backup::sha256_file(&file_abs)?;

    Ok(Segment {
        name,
        format,
        rows,
        min_ts_ms,
        max_ts_ms,
        sha256,
        state: "sealed".to_string(),
    })
}

/// Writes `segment` into the hot `cold_segment` catalog, replacing a row of the same name. A
/// registered file is no seal's leftover any more.
pub(super) fn catalog_segment(hot: &Connection, segment: &Segment) -> Result<()> {
    hot.execute_batch(SEGMENT_DDL)
        .context("cannot create the cold_segment catalog")?;
    redact::remember_marked_rows(hot)?;
    hot.execute(
        "INSERT INTO cold_segment (name, format, rows, min_ts_ms, max_ts_ms, sha256, state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(name) DO UPDATE SET format = excluded.format, rows = excluded.rows,
           min_ts_ms = excluded.min_ts_ms, max_ts_ms = excluded.max_ts_ms,
           sha256 = excluded.sha256, state = excluded.state",
        params![
            segment.name,
            segment.format,
            segment.rows,
            segment.min_ts_ms,
            segment.max_ts_ms,
            segment.sha256,
            segment.state
        ],
    )?;
    hot.execute("DELETE FROM cold_pending WHERE name = ?1", [&segment.name])?;
    Ok(())
}

/// Lists the hot `cold_segment` catalog ordered by name. An older hot database with no catalog
/// reads as an empty list rather than an error.
pub fn list_segments(hot: &Connection) -> Result<Vec<Segment>> {
    let exists: bool = hot.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'cold_segment')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut statement = hot.prepare(
        "SELECT name, format, rows, min_ts_ms, max_ts_ms, sha256, state
         FROM cold_segment ORDER BY name",
    )?;
    let segments = statement
        .query_map([], |row| {
            Ok(Segment {
                name: row.get(0)?,
                format: row.get(1)?,
                rows: row.get(2)?,
                min_ts_ms: row.get(3)?,
                max_ts_ms: row.get(4)?,
                sha256: row.get(5)?,
                state: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(segments)
}

/// How many of the sessions last sealed in the cold file `name` still have a transcript, plain or
/// compressed, at a path the archive knows, and how many sessions those are in all.
pub fn transcripts_left(hot: &Connection, name: &str) -> Result<(usize, usize)> {
    let mut statement =
        hot.prepare("SELECT session_id, session_file FROM cold_session WHERE segment = ?1")?;
    let mut sessions: HashMap<String, bool> = HashMap::new();
    for found in statement.query_map([name], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (session_id, file) = found?;
        let exists = Path::new(&file).exists() || Path::new(&format!("{file}.zst")).exists();
        *sessions.entry(session_id).or_default() |= exists;
    }
    let held = sessions.values().filter(|exists| **exists).count();
    Ok((held, sessions.len()))
}

/// Returns the format of the cold database at `file`: `zstd` for a file with a `message` table
/// whose `text_z` column decodes, `plain` for a file with a `session_messages` table and `text`
/// column.
fn detect_format(conn: &Connection, file: &Path) -> Result<String> {
    if has_column(conn, "message", "text_z")? {
        require_object(conn, "table", "dict", file)?;
        require_object(conn, "view", "session_messages", file)?;
        require_object(conn, "table", "session_messages_fts", file)?;
        register_unzstd(conn)?;
        conn.query_row("SELECT frank_unzstd(text_z) FROM message LIMIT 1", [], |_| {
            Ok(())
        })
        .optional()
        .with_context(|| format!("cannot decode text in cold file {}", file.display()))?;
        return Ok("zstd".to_string());
    }
    if has_column(conn, "session_messages", "text")? {
        return Ok("plain".to_string());
    }
    bail!(
        "{} is neither a zstd cold file (message.text_z) nor a plain session archive (session_messages.text)",
        file.display()
    );
}

/// Whether `table` exists and has a column named `column`.
fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
        params![table, column],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// Fails unless `sqlite_master` holds an object of `kind` named `name`.
fn require_object(conn: &Connection, kind: &str, name: &str, file: &Path) -> Result<()> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = ?1 AND name = ?2",
        params![kind, name],
        |row| row.get(0),
    )?;
    if count == 0 {
        bail!(
            "cold file {} has no {kind} named {name}",
            file.display()
        );
    }
    Ok(())
}

/// `path` made absolute against the current directory and lexically normalized, resolving `.` and
/// `..` without touching the filesystem.
fn absolute_normalized(path: &Path) -> Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("cannot read the current directory")?
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

/// The path of `to` relative to `from`; both are absolute and normalized. A file outside `from`
/// names its leading `..` components, e.g. `../backup/sessions.sqlite`.
fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let from_parts: Vec<Component<'_>> = from.components().collect();
    let to_parts: Vec<Component<'_>> = to.components().collect();
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let mut relative = PathBuf::new();
    for _ in common..from_parts.len() {
        relative.push("..");
    }
    for component in &to_parts[common..] {
        relative.push(component.as_os_str());
    }
    relative
}
