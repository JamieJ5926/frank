//! Moves the rows of old child sessions out of the hot `session_messages` table into one
//! compressed cold file per UTC day. At every instant a row is either hot, or in a file that was
//! reopened, content-verified and catalogued; search hides the cold copy of a hot row. A registered
//! file that is missing or damaged holds back only the sessions sealed in it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, bail, ensure};
use chrono::DateTime;
use frank_fs::durable_write::publish_file;
use frank_rpc::daemon::FileLock;
use frank_session::session::SessionManager;
use frank_session::session::store_caps::{plain_path, resolve_transcript};
use rusqlite::types::{ToSqlOutput, Value, ValueRef};
use rusqlite::{
    Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params, params_from_iter,
};
use sha2::{Digest, Sha256};

use super::{PASS_PENDING_MTIME_MS, cold, modified_ms, pass_lock_path};

/// Milliseconds in one UTC day: the span of one cold file.
const DAY_MS: i64 = 86_400_000;
/// zstd level of a row's text. A file is written once, so it is worth more than the default; the
/// pass lock is held meanwhile, so not the slowest levels.
const ZSTD_LEVEL: i32 = 9;
/// Most bytes of the dictionary trained for one cold file.
const DICT_BYTES: usize = 64 * 1024;
/// Most rows sampled to train the dictionary.
const DICT_SAMPLES: usize = 4096;
/// Most bytes of each sampled text.
const SAMPLE_BYTES: usize = 8 * 1024;
/// How long after its last change a transcript that cannot be read still holds its session.
const UNREADABLE_HOLD: Duration = Duration::from_secs(30 * 86_400);

pub struct SealRequest<'a> {
    /// The hot database file; its pass lock is `pass_lock_path(archive)`.
    pub archive: &'a Path,
    pub cold_dir: &'a Path,
    /// Floored to its UTC midnight.
    pub before_ms: i64,
    pub keep_sessions: &'a [String],
    /// Rows per delete transaction, at least 1.
    pub batch_rows: usize,
}

/// What one day holds. `bytes` is UTF-8 bytes of message text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayPlan {
    /// YYYY-MM-DD
    pub day: String,
    pub sessions: usize,
    pub rows: i64,
    pub bytes: i64,
}

pub struct SealedDay {
    pub plan: DayPlan,
    pub segment: cold::Segment,
    pub deleted: usize,
    /// Rows left hot because they changed after the cold file was written.
    pub changed: usize,
}

pub struct SealReport {
    /// Segment name and rows deleted, for each delete an earlier run left unfinished.
    pub finished: Vec<(String, usize)>,
    pub days: Vec<SealedDay>,
    /// Each registered file that is missing or damaged, by name, with what is wrong with it.
    pub damaged: BTreeMap<String, String>,
}

/// One session ready to seal.
struct Candidate {
    session_id: String,
    rows: i64,
    bytes: i64,
    newest_ms: i64,
}

/// One column of the hot `session_messages` table.
struct Column {
    name: String,
    kind: String,
    not_null: bool,
}

/// Every hot column in table order, so a cold file always has all of them.
struct Columns {
    all: Vec<Column>,
    id: usize,
    session_file: usize,
    entry_id: usize,
    timestamp: usize,
    text: usize,
}

impl Columns {
    fn read(conn: &Connection) -> Result<Self> {
        let all = conn
            .prepare("SELECT name, type, \"notnull\" FROM pragma_table_info('session_messages') ORDER BY cid")?
            .query_map([], |row| {
                Ok(Column {
                    name: row.get(0)?,
                    kind: row.get(1)?,
                    not_null: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let position = |name: &str| {
            all.iter()
                .position(|column| column.name == name)
                .with_context(|| format!("session_messages has no {name} column"))
        };
        Ok(Self {
            id: position("id")?,
            session_file: position("session_file")?,
            entry_id: position("entry_id")?,
            timestamp: position("timestamp_ms")?,
            text: position("text")?,
            all,
        })
    }

    /// The select list of every column, each prefixed by `prefix`.
    fn list(&self, prefix: &str) -> String {
        self.all
            .iter()
            .map(|column| format!("{prefix}\"{}\"", column.name))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The row count and the sha256 of every column of rows ordered by (session_file, entry_id).
#[derive(Debug, PartialEq, Eq)]
struct Content {
    rows: i64,
    sha256: [u8; 32],
}

fn hash_value(hasher: &mut Sha256, value: ValueRef<'_>) {
    let number;
    let (tag, bytes): (u8, &[u8]) = match value {
        ValueRef::Null => {
            hasher.update([0]);
            return;
        }
        ValueRef::Integer(integer) => {
            number = integer.to_le_bytes();
            (1, &number)
        }
        ValueRef::Real(real) => {
            number = real.to_bits().to_le_bytes();
            (2, &number)
        }
        ValueRef::Text(text) => (3, text),
        ValueRef::Blob(blob) => (4, blob),
    };
    hasher.update([tag]);
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Hashes the columns of `row` that start at `first`.
fn hash_row(
    hasher: &mut Sha256,
    row: &Row<'_>,
    first: usize,
    columns: &Columns,
) -> rusqlite::Result<()> {
    for index in 0..columns.all.len() {
        hash_value(hasher, row.get_ref(first + index)?);
    }
    Ok(())
}

fn row_hash(row: &Row<'_>, columns: &Columns) -> rusqlite::Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    hash_row(&mut hasher, row, 0, columns)?;
    Ok(hasher.finalize().into())
}

/// Dry run: what a seal would move, one entry per day, oldest first. Reads only.
pub fn plan_seal(
    conn: &Connection,
    before_ms: i64,
    keep_sessions: &[String],
) -> Result<Vec<DayPlan>> {
    let keep = resolve_keep(conn, keep_sessions)?;
    candidates(conn, cutoff(before_ms), &keep)?
        .into_iter()
        .map(|(day_ms, sessions)| {
            Ok(DayPlan {
                day: day_label(day_ms)?,
                sessions: sessions.len(),
                rows: sessions.iter().map(|session| session.rows).sum(),
                bytes: sessions.iter().map(|session| session.bytes).sum(),
            })
        })
        .collect()
}

/// Finishes any delete an earlier run left, then seals each day before the cutoff, oldest first.
/// The archive pass lock is held per step, so archive passes run between days. The sessions of a
/// missing or damaged file are left as they are: their hot rows may be the only copy.
pub fn seal(conn: &Connection, request: &SealRequest<'_>) -> Result<SealReport> {
    // Never created: an unmounted disk must not become a folder.
    fs::read_dir(request.cold_dir).with_context(|| {
        format!(
            "cannot read the cold directory {}",
            request.cold_dir.display()
        )
    })?;
    ensure!(request.batch_rows >= 1, "batch_rows must be at least 1");
    let mut keep = resolve_keep(conn, request.keep_sessions)?;
    let columns = Columns::read(conn)?;
    let mut damaged = damaged_files(conn, request.cold_dir)?;
    let finished = {
        let _lock = pass_lock(request.archive)?;
        remove_part(&request.cold_dir.join(part_name(request.archive)))?;
        remove_leftovers(conn, request)?;
        finish_deletes(conn, request, &columns, &mut damaged)?
    };
    tell_damaged(&damaged);
    keep.extend(sealed_in(conn, damaged.keys())?);
    let cutoff = cutoff(request.before_ms);
    let mut days = Vec::new();
    for (day_ms, sessions) in candidates(conn, cutoff, &keep)? {
        let _lock = pass_lock(request.archive)?;
        let pending = pending_sessions(conn)?;
        let mut unchanged = Vec::with_capacity(sessions.len());
        for session in sessions {
            if session.newest_ms < cutoff
                && !pending.contains(&session.session_id)
                && newest_row(conn, &session.session_id)? == Some(session.newest_ms)
            {
                unchanged.push(session);
            }
        }
        if unchanged.is_empty() {
            continue;
        }
        let registered =
            write_and_register(conn, request, &columns, day_label(day_ms)?, &unchanged)?;
        let path = cold::segment_path(request.cold_dir, &registered.segment)?;
        let segment_conn = cold::open_segment(&path, &registered.segment)?;
        let (deleted, changed) =
            delete_sealed(conn, &segment_conn, &columns, request.batch_rows)
                .with_context(|| format!("delete the rows sealed in {}", path.display()))?;
        days.push(SealedDay {
            plan: registered.plan,
            segment: registered.segment,
            deleted,
            changed,
        });
    }
    Ok(SealReport {
        finished,
        days,
        damaged,
    })
}

/// The registered files that fail the quick check, with the reason.
fn damaged_files(conn: &Connection, cold_dir: &Path) -> Result<BTreeMap<String, String>> {
    Ok(cold::list_segments(conn)?
        .into_iter()
        .filter_map(|segment| {
            let error = cold::check_segment(cold_dir, &segment).err()?;
            Some((segment.name, format!("{error:#}")))
        })
        .collect())
}

/// Names each damaged file on stderr, which is `daemon.log` for the daemon's seal. Once per process,
/// because the daemon calls `seal` for every day.
fn tell_damaged(damaged: &BTreeMap<String, String>) {
    static TOLD: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let mut told = TOLD.lock().unwrap_or_else(PoisonError::into_inner);
    for (name, reason) in damaged {
        if told.insert(name.clone()) {
            eprintln!(
                "frank: cold seal: cold file {name} {reason}; its sessions are left as they are, `frank doctor` says how to get their rows back"
            );
        }
    }
}

/// The sessions whose newest seal is in one of the cold files `names`.
fn sealed_in<'a>(
    conn: &Connection,
    names: impl Iterator<Item = &'a String>,
) -> Result<HashSet<String>> {
    let mut statement = conn.prepare("SELECT session_id FROM cold_session WHERE segment = ?1")?;
    let mut sessions = HashSet::new();
    for name in names {
        for session_id in statement.query_map([name], |row| row.get::<_, String>(0))? {
            sessions.insert(session_id?);
        }
    }
    Ok(sessions)
}

fn pass_lock(archive: &Path) -> Result<FileLock> {
    let path = pass_lock_path(archive);
    FileLock::exclusive(&path).with_context(|| format!("cannot lock {}", path.display()))
}

fn cutoff(before_ms: i64) -> i64 {
    before_ms - before_ms.rem_euclid(DAY_MS)
}

fn day_label(day_ms: i64) -> Result<String> {
    let day = DateTime::from_timestamp_millis(day_ms)
        .with_context(|| format!("timestamp {day_ms} is out of range"))?;
    Ok(day.format("%Y-%m-%d").to_string())
}

/// The sessions the `--keep-session` ids name. An id is a session id or a lane id.
fn resolve_keep(conn: &Connection, keep_sessions: &[String]) -> Result<HashSet<String>> {
    let mut statement = conn.prepare(
        "SELECT session_id FROM archived_file WHERE session_id = ?1
         UNION SELECT session_id FROM lane_runs WHERE session_id = ?1 OR lane = ?1",
    )?;
    let mut keep = HashSet::new();
    for id in keep_sessions {
        let found = statement
            .query_map([id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if found.is_empty() {
            bail!("--keep-session {id}: no archived session or lane has this id");
        }
        keep.extend(found);
    }
    Ok(keep)
}

/// The file a pass would read for the rows still owed by a row filed as `path`: the plain transcript
/// or its `.jsonl.zst`, whichever name the row holds, as a `.zst` may have been restored since.
/// `None` when neither is there, or when the file cannot be read and has not changed for
/// `UNREADABLE_HOLD`, so that it cannot hold its session for ever.
fn owed_form(path: &str) -> Option<PathBuf> {
    // One read for each file and change: a seal asks again for every day it seals.
    static READ: Mutex<BTreeMap<PathBuf, (SystemTime, bool)>> = Mutex::new(BTreeMap::new());
    let form = resolve_transcript(&plain_path(Path::new(path)))?;
    // A file whose age cannot be told still holds.
    let Some(changed) = fs::metadata(&form)
        .and_then(|meta| meta.modified())
        .ok()
        .filter(|changed| changed.elapsed().is_ok_and(|age| age > UNREADABLE_HOLD))
    else {
        return Some(form);
    };
    let mut read = READ.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(&(at, readable)) = read.get(&form)
        && at == changed
    {
        return readable.then_some(form);
    }
    let readable = match SessionManager::open_read_only_lenient_in_memory(&form) {
        Ok(_) => true,
        Err(error) => {
            eprintln!(
                "frank: cold seal: {} cannot be read ({error:#}) and has not changed for 30 days; its session no longer waits for it",
                form.display()
            );
            false
        }
    };
    read.insert(form.clone(), (changed, readable));
    readable.then_some(form)
}

/// The sessions the next archive pass still has rows to write for. A transcript may be on disk
/// plain or as `.jsonl.zst`.
fn pending_sessions(conn: &Connection) -> Result<HashSet<String>> {
    let mut pending = HashSet::new();
    let mut unread =
        conn.prepare("SELECT session_id, path FROM archived_file WHERE mtime_ms = ?1")?;
    let mut untooled = conn.prepare(
        "SELECT l.session_id, l.transcript FROM lane_runs l WHERE l.tool_indexed = 0
           AND NOT EXISTS (SELECT 1 FROM session_messages m
             WHERE m.session_file = l.transcript AND m.entry_id LIKE 'tool:%')",
    )?;
    // A pass reads no file that a row of its session is as new and as large as (`archive`'s
    // incumbent test), so a mark left on such a file owes nothing.
    let mut outranked = conn.prepare(
        "SELECT EXISTS(SELECT 1 FROM archived_file WHERE session_id = ?1
           AND (mtime_ms > ?2 OR (mtime_ms = ?2 AND size >= ?3)))",
    )?;
    let pair =
        |row: &Row<'_>| -> rusqlite::Result<(String, String)> { Ok((row.get(0)?, row.get(1)?)) };
    for found in unread.query_map([PASS_PENDING_MTIME_MS], pair)? {
        let (session_id, path) = found?;
        let Some(form) = owed_form(&path) else {
            continue;
        };
        let meta =
            fs::metadata(&form).with_context(|| format!("cannot stat {}", form.display()))?;
        let size = i64::try_from(meta.len())?;
        if !outranked.query_row(params![&session_id, modified_ms(&meta), size], |row| {
            row.get::<_, bool>(0)
        })? {
            pending.insert(session_id);
        }
    }
    for found in untooled.query_map([], pair)? {
        let (session_id, path) = found?;
        if owed_form(&path).is_some() {
            pending.insert(session_id);
        }
    }
    Ok(pending)
}

/// The child sessions whose every row is before `cutoff` and that nothing holds hot, by the UTC
/// day of each one's newest row.
fn candidates(
    conn: &Connection,
    cutoff: i64,
    keep: &HashSet<String>,
) -> Result<BTreeMap<i64, Vec<Candidate>>> {
    let session_of = conn
        .prepare("SELECT path, session_id FROM archived_file")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<HashMap<String, String>>>()?;
    let mut sessions: HashMap<&str, Candidate> = HashMap::new();
    // NOT INDEXED: the unique index would turn one scan of a large table into random reads.
    let mut scan = conn.prepare(
        "SELECT session_file, count(*), sum(octet_length(text)), max(timestamp_ms)
         FROM session_messages NOT INDEXED WHERE seq <> -2 GROUP BY session_file",
    )?;
    let mut files = scan.query([])?;
    while let Some(row) = files.next()? {
        let Some(session_id) = session_of.get(&row.get::<_, String>(0)?) else {
            continue;
        };
        let session = sessions.entry(session_id).or_insert_with(|| Candidate {
            session_id: session_id.clone(),
            rows: 0,
            bytes: 0,
            newest_ms: i64::MIN,
        });
        session.rows += row.get::<_, i64>(1)?;
        session.bytes += row.get::<_, i64>(2)?;
        session.newest_ms = session.newest_ms.max(row.get(3)?);
    }
    let ids = |sql: &str| -> Result<HashSet<String>> {
        Ok(conn
            .prepare(sql)?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let children =
        ids("SELECT DISTINCT session_id FROM lane_runs WHERE parent IS NOT NULL AND parent <> ''")?;
    let asked = ids("SELECT DISTINCT f.session_id FROM user_asks a
         CROSS JOIN json_each('[' || a.msg_ids || ']') j
         CROSS JOIN session_messages m ON m.id = j.value
         CROSS JOIN archived_file f ON f.path = m.session_file
         WHERE a.msg_ids IS NOT NULL AND a.msg_ids <> ''")?;
    let pending = pending_sessions(conn)?;
    let mut days: BTreeMap<i64, Vec<Candidate>> = BTreeMap::new();
    for session in sessions.into_values() {
        let id = &session.session_id;
        if session.newest_ms < cutoff
            && children.contains(id)
            && !keep.contains(id)
            && !asked.contains(id)
            && !pending.contains(id)
        {
            let day = session.newest_ms - session.newest_ms.rem_euclid(DAY_MS);
            days.entry(day).or_default().push(session);
        }
    }
    Ok(days)
}

fn newest_row(conn: &Connection, session_id: &str) -> rusqlite::Result<Option<i64>> {
    conn.prepare_cached(
        "SELECT max(m.timestamp_ms) FROM archived_file f
         CROSS JOIN session_messages m ON m.session_file = f.path WHERE f.session_id = ?1 AND m.seq <> -2",
    )?
    .query_row([session_id], |row| row.get(0))
}

/// A day whose cold file is verified and catalogued, its rows still hot.
struct Registered {
    plan: DayPlan,
    segment: cold::Segment,
}

/// What `write_rows` put into a cold file.
struct Written {
    content: Content,
    bytes: i64,
    /// The newest row of each session.
    newest: HashMap<String, i64>,
}

/// What tells this archive's files from those of another archive that shares the cold directory.
fn archive_key(archive: &Path) -> String {
    let hash = format!(
        "{:x}",
        Sha256::digest(archive.as_os_str().as_encoded_bytes())
    );
    hash[..8].to_owned()
}

fn part_name(archive: &Path) -> String {
    format!(".sealing-{}.part", archive_key(archive))
}

fn remove_part(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

/// Removes the cold files that a stopped seal of this archive named and did not register. Their rows
/// are still hot. A file goes only while it holds the very bytes that seal wrote and no catalog row
/// has them; the archive key keeps a copy of this database from removing the original's file.
fn remove_leftovers(conn: &Connection, request: &SealRequest<'_>) -> Result<()> {
    let pending = conn
        .prepare("SELECT name, sha256 FROM cold_pending WHERE archive = ?1")?
        .query_map([archive_key(request.archive)], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
    for (name, sha256) in pending {
        let path = request.cold_dir.join(&name);
        // Stopped before the rename, on a disk not mounted, or unreadable: the next seal looks again.
        let Ok(found) = crate::backup::sha256_file(&path) else {
            continue;
        };
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let registered: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM cold_segment WHERE name = ?1 OR sha256 = ?2)",
            [&name, &sha256],
            |row| row.get(0),
        )?;
        if found == sha256 && !registered {
            fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        }
        tx.execute("DELETE FROM cold_pending WHERE name = ?1", [&name])?;
        tx.commit()?;
    }
    Ok(())
}

/// Writes the cold file of one day from one snapshot of the hot archive, verifies the file, then
/// catalogues it and records its sessions as sealed. Deletes no row.
fn write_and_register(
    conn: &Connection,
    request: &SealRequest<'_>,
    columns: &Columns,
    day: String,
    sessions: &[Candidate],
) -> Result<Registered> {
    let part = request.cold_dir.join(part_name(request.archive));
    remove_part(&part)?;
    let mut files: Vec<(String, &str)> = Vec::new();
    let written = {
        // Dropped uncommitted, which also removes the temp table.
        let snapshot = conn.unchecked_transaction()?;
        snapshot.execute_batch(
            "CREATE TEMP TABLE seal_file (path TEXT PRIMARY KEY, session_id TEXT NOT NULL) WITHOUT ROWID",
        )?;
        let mut paths = snapshot.prepare("SELECT path FROM archived_file WHERE session_id = ?1")?;
        let mut insert =
            snapshot.prepare("INSERT INTO temp.seal_file (path, session_id) VALUES (?1, ?2)")?;
        for session in sessions {
            for path in paths.query_map([&session.session_id], |row| row.get::<_, String>(0))? {
                let path = path?;
                insert.execute(params![path, session.session_id])?;
                files.push((path, &session.session_id));
            }
        }
        write_rows(&snapshot, &part, columns)
            .inspect_err(|_| {
                // A full disk gets its space back now; the error to report is the write's.
                let _ = fs::remove_file(&part);
            })
            .with_context(|| format!("write cold file {}", part.display()))?
    };
    // The archive is part of the name, so two copies of one archive never write the same file.
    let archive = archive_key(request.archive);
    let mut hasher = Sha256::new();
    hasher.update(&archive);
    hasher.update(written.content.sha256);
    let hash = format!("{:x}", hasher.finalize());
    let name = format!("messages-{day}-{}.sqlite", &hash[..12]);
    let path = request.cold_dir.join(&name);
    // Committed before the rename, so a seal stopped before the registration leaves a file it can name.
    conn.execute(
        "INSERT OR REPLACE INTO cold_pending (name, sha256, archive) VALUES (?1, ?2, ?3)",
        [&name, &crate::backup::sha256_file(&part)?, &archive],
    )?;
    publish_file(&part, &path)?;
    verify(&path, columns, &written.content)?;
    let segment = cold::describe_segment(request.cold_dir, &path)?;

    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    cold::catalog_segment(&tx, &segment)?;
    {
        let mut mark = tx.prepare(
            "INSERT INTO cold_session (session_file, session_id, sealed_ms, segment) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(session_file) DO UPDATE SET session_id = excluded.session_id,
               sealed_ms = max(sealed_ms, excluded.sealed_ms), segment = excluded.segment",
        )?;
        for (file, session_id) in &files {
            if let Some(newest) = written.newest.get(*session_id) {
                mark.execute(params![
                    cold::seal_key(file),
                    session_id,
                    newest,
                    segment.name
                ])?;
            }
        }
        // Else the next pass would parse the transcript again for tool rows it no longer finds.
        let mut indexed =
            tx.prepare("UPDATE lane_runs SET tool_indexed = 1 WHERE session_id = ?1")?;
        for session in sessions {
            indexed.execute([&session.session_id])?;
        }
    }
    tx.commit()?;
    Ok(Registered {
        plan: DayPlan {
            day,
            sessions: sessions.len(),
            rows: written.content.rows,
            bytes: written.bytes,
        },
        segment,
    })
}

const DAY_ROWS: &str =
    "FROM temp.seal_file t CROSS JOIN session_messages m ON m.session_file = t.path AND m.seq <> -2";

/// A dictionary trained on an even sample of the day's texts, empty when there are too few to train.
fn train_dictionary(snapshot: &Connection) -> Result<Vec<u8>> {
    let rows: i64 =
        snapshot.query_row(&format!("SELECT count(*) {DAY_ROWS}"), [], |row| row.get(0))?;
    let stride = usize::try_from(rows)?.div_ceil(DICT_SAMPLES).max(1);
    let mut statement = snapshot.prepare(&format!("SELECT m.text {DAY_ROWS}"))?;
    let mut texts = statement.query([])?;
    let mut samples = Vec::new();
    let mut index = 0;
    while let Some(row) = texts.next()? {
        if index % stride == 0 {
            let text = row.get_ref(0)?.as_bytes()?;
            samples.push(text[..text.len().min(SAMPLE_BYTES)].to_vec());
        }
        index += 1;
    }
    Ok(zstd::dict::from_samples(&samples, DICT_BYTES).unwrap_or_default())
}

/// Writes the rows of the sessions in `temp.seal_file` into the new database `part`.
fn write_rows(snapshot: &Connection, part: &Path, columns: &Columns) -> Result<Written> {
    let dictionary = train_dictionary(snapshot)?;
    let mut compressor = zstd::bulk::Compressor::with_dictionary(ZSTD_LEVEL, &dictionary)?;
    let file = Connection::open(part)?;
    // No journal: a part file that did not finish is removed, never read.
    file.pragma_update(None, "journal_mode", "OFF")?;
    file.pragma_update(None, "synchronous", "OFF")?;
    let tx = file.unchecked_transaction()?;
    tx.execute_batch("CREATE TABLE dict (id INTEGER PRIMARY KEY, bytes BLOB NOT NULL)")?;
    tx.execute(
        "INSERT INTO dict (id, bytes) VALUES (1, ?1)",
        params![dictionary],
    )?;
    cold::register_unzstd(&tx)?;

    let mut declared = Vec::new();
    let mut stored = Vec::new();
    for (index, column) in columns.all.iter().enumerate() {
        if index == columns.text {
            continue;
        }
        let name = format!("\"{}\"", column.name);
        declared.push(if index == columns.id {
            format!("{name} INTEGER PRIMARY KEY")
        } else if column.not_null {
            format!("{name} {} NOT NULL", column.kind)
        } else {
            format!("{name} {}", column.kind)
        });
        stored.push(name);
    }
    stored.push("text_z".to_owned());
    let view: Vec<String> = columns
        .all
        .iter()
        .enumerate()
        .map(|(index, column)| {
            if index == columns.text {
                format!("frank_unzstd(text_z) AS \"{}\"", column.name)
            } else {
                format!("\"{}\"", column.name)
            }
        })
        .collect();
    tx.execute_batch(&format!(
        "CREATE TABLE message ({}, text_z BLOB NOT NULL, UNIQUE (session_file, entry_id));
         CREATE VIEW session_messages AS SELECT {} FROM message;
         CREATE VIRTUAL TABLE session_messages_fts USING fts5(text, content='session_messages', content_rowid='id');",
        declared.join(", "),
        view.join(", "),
    ))?;

    let mut hasher = Sha256::new();
    let mut rows = 0;
    let mut bytes = 0;
    let mut newest: HashMap<String, i64> = HashMap::new();
    {
        let marks = vec!["?"; stored.len()].join(", ");
        let mut insert = tx.prepare(&format!(
            "INSERT INTO message ({}) VALUES ({marks})",
            stored.join(", ")
        ))?;
        let mut select = snapshot.prepare(&format!(
            "SELECT t.session_id, {} {DAY_ROWS} ORDER BY t.path, m.entry_id",
            columns.list("m.")
        ))?;
        let mut found = select.query([])?;
        while let Some(row) = found.next()? {
            hash_row(&mut hasher, row, 1, columns)?;
            let text = row.get_ref(1 + columns.text)?.as_bytes()?;
            rows += 1;
            bytes += i64::try_from(text.len())?;
            let session_id: String = row.get(0)?;
            let timestamp: i64 = row.get(1 + columns.timestamp)?;
            let held = newest.entry(session_id).or_insert(timestamp);
            *held = (*held).max(timestamp);
            let mut values = Vec::with_capacity(stored.len());
            for index in 0..columns.all.len() {
                if index != columns.text {
                    values.push(ToSqlOutput::Borrowed(row.get_ref(1 + index)?));
                }
            }
            values.push(ToSqlOutput::Owned(Value::Blob(compressor.compress(text)?)));
            insert.execute(params_from_iter(values))?;
        }
    }
    tx.execute(
        "INSERT INTO session_messages_fts(session_messages_fts) VALUES ('rebuild')",
        [],
    )?;
    tx.commit()?;
    file.close().map_err(|(_, error)| error)?;
    Ok(Written {
        content: Content {
            rows,
            sha256: hasher.finalize().into(),
        },
        bytes,
        newest,
    })
}

/// The content of the cold file behind `conn`, read through its `session_messages` view.
fn read_content(conn: &Connection, columns: &Columns) -> Result<Content> {
    let mut statement = conn.prepare(&format!(
        "SELECT {} FROM session_messages ORDER BY session_file, entry_id",
        columns.list("")
    ))?;
    let mut found = statement.query([])?;
    let mut hasher = Sha256::new();
    let mut rows = 0;
    while let Some(row) = found.next()? {
        hash_row(&mut hasher, row, 0, columns)?;
        rows += 1;
    }
    Ok(Content {
        rows,
        sha256: hasher.finalize().into(),
    })
}

/// Reopens the written file and fails unless it holds exactly `expected`, every row indexed.
fn verify(path: &Path, columns: &Columns, expected: &Content) -> Result<()> {
    let check = || -> Result<bool> {
        let conn = cold::open_immutable(path)?;
        cold::register_unzstd(&conn)?;
        let indexed: i64 = conn.query_row(
            "SELECT count(*) FROM session_messages_fts_docsize",
            [],
            |row| row.get(0),
        )?;
        Ok(indexed == expected.rows && read_content(&conn, columns)? == *expected)
    };
    let matches = check().with_context(|| format!("cannot verify cold file {}", path.display()))?;
    ensure!(
        matches,
        "cold file {} does not hold the rows read from the archive",
        path.display()
    );
    Ok(())
}

/// Deletes the hot rows of every segment an earlier run registered and did not finish deleting.
/// Each file is checked against its catalog row before any of its rows is deleted; one that does not
/// match is added to `damaged` and keeps its hot rows.
fn finish_deletes(
    conn: &Connection,
    request: &SealRequest<'_>,
    columns: &Columns,
    damaged: &mut BTreeMap<String, String>,
) -> Result<Vec<(String, usize)>> {
    let names = conn
        .prepare(
            "SELECT DISTINCT c.segment FROM cold_session c WHERE EXISTS (SELECT 1 FROM session_messages m
               WHERE m.session_file IN (c.session_file, c.session_file || '.zst') AND m.seq <> -2 AND m.timestamp_ms <= c.sealed_ms)",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let catalog = cold::list_segments(conn)?;
    let mut finished = Vec::with_capacity(names.len());
    for name in names {
        if damaged.contains_key(&name) {
            continue;
        }
        let open_checked = || -> Result<Connection> {
            let segment = catalog
                .iter()
                .find(|segment| segment.name == name)
                .context("is not registered")?;
            let path = cold::segment_path(request.cold_dir, segment)?;
            let sha256 = crate::backup::sha256_file(&path).context("cannot be read")?;
            ensure!(
                sha256 == segment.sha256,
                "does not match its registered sha256"
            );
            cold::open_segment(&path, segment).context("cannot be opened")
        };
        let segment_conn = match open_checked() {
            Ok(segment_conn) => segment_conn,
            Err(error) => {
                damaged.insert(name, format!("{error:#}"));
                continue;
            }
        };
        let (deleted, _) = delete_sealed(conn, &segment_conn, columns, request.batch_rows)
            .with_context(|| format!("delete the rows sealed in {name}"))?;
        finished.push((name, deleted));
    }
    Ok(finished)
}

/// One cold row a delete compares the hot row with.
struct ColdRow {
    id: i64,
    session_file: String,
    entry_id: String,
    sha256: [u8; 32],
}

/// At most `limit` rows of a cold file whose id is above `after`, in id order.
fn cold_page(
    segment: &Connection,
    columns: &Columns,
    after: i64,
    limit: usize,
) -> Result<Vec<ColdRow>> {
    let mut statement = segment.prepare_cached(&format!(
        "SELECT {} FROM session_messages WHERE id > ?1 ORDER BY id LIMIT ?2",
        columns.list("")
    ))?;
    let page = statement
        .query_map(params![after, i64::try_from(limit)?], |row| {
            Ok(ColdRow {
                id: row.get(columns.id)?,
                session_file: row.get(columns.session_file)?,
                entry_id: row.get(columns.entry_id)?,
                sha256: row_hash(row, columns)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(page)
}

/// Deletes, in one transaction, each hot row that equals its cold row in every column. Returns the
/// rows deleted and the rows left because they changed.
fn delete_page(conn: &Connection, page: &[ColdRow], columns: &Columns) -> Result<(usize, usize)> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let (mut deleted, mut changed) = (0, 0);
    {
        let mut read = tx.prepare_cached(&format!(
            "SELECT {} FROM session_messages WHERE id = ?1",
            columns.list("")
        ))?;
        let mut delete = tx.prepare_cached("DELETE FROM session_messages WHERE id = ?1")?;
        for cold_row in page {
            let hot = read
                .query_row([cold_row.id], |row| {
                    Ok((
                        row_hash(row, columns)?,
                        row.get::<_, String>(columns.session_file)?,
                        row.get::<_, String>(columns.entry_id)?,
                    ))
                })
                .optional()?;
            match hot {
                Some((sha256, ..)) if sha256 == cold_row.sha256 => {
                    deleted += delete.execute([cold_row.id])?
                }
                // Another key under this id is a newer row that reused it.
                Some((_, session_file, entry_id))
                    if session_file == cold_row.session_file && entry_id == cold_row.entry_id =>
                {
                    changed += 1;
                }
                _ => {}
            }
        }
    }
    tx.commit()?;
    Ok((deleted, changed))
}

/// Deletes the hot copies of a cold file's rows in short transactions. A page is read and hashed
/// before its transaction begins, so no write lock is held while text is decompressed.
fn delete_sealed(
    conn: &Connection,
    segment: &Connection,
    columns: &Columns,
    batch_rows: usize,
) -> Result<(usize, usize)> {
    let (mut deleted, mut changed) = (0, 0);
    let mut after = i64::MIN;
    loop {
        let page = cold_page(segment, columns, after, batch_rows)?;
        let Some(last) = page.last() else {
            return Ok((deleted, changed));
        };
        after = last.id;
        let (gone, kept) = delete_page(conn, &page, columns)?;
        deleted += gone;
        changed += kept;
    }
}
