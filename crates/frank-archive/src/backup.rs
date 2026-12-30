//! SQLite-safe copy and integrity check for `frank backup`, the daemon's rolling copy of the session archive, and the restore of that copy (`frank sessions restore`). A plain file copy of a live database can miss the rows still in its `-wal` sidecar or copy pages mid-write, so the backup set goes through here instead.

use std::collections::BTreeMap;
use std::ffi::c_int;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use frank_fs::durable_write::{durable_write_with, publish_file};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, params};
use sha2::{Digest, Sha256};

use crate::session_archive;
use frank_settings::Settings;
use frank_settings::backup::BackupSettings;
use frank_settings::session_search::SessionSearchSettings;

fn open_read_only(path: &Path) -> Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open {} read-only", path.display()))
}

/// Options for one SQLite online backup copy.
pub struct SqliteCopyOptions {
    /// Pages copied per backup step.
    pub step_pages: u32,
    /// Sleep between successful steps.
    pub step_pause: Duration,
    /// Longest a busy or locked source may stall the copy, and the longest the opening read may wait.
    pub timeout: Duration,
    /// Sleep before retrying a busy or locked source.
    pub pause: Duration,
}

impl SqliteCopyOptions {
    /// The options the `[backup]` settings give.
    pub fn from_settings(cfg: &BackupSettings) -> Result<Self> {
        Ok(Self {
            step_pages: u32::try_from(cfg.sqlite_step_pages).with_context(|| {
                format!(
                    "backup.sqliteStepPages {} does not fit in u32",
                    cfg.sqlite_step_pages
                )
            })?,
            step_pause: Duration::from_millis(cfg.sqlite_step_pause_ms),
            timeout: Duration::from_secs(cfg.sqlite_timeout_secs),
            pause: Duration::from_millis(cfg.sqlite_pause_ms),
        })
    }
}

/// What one SQLite online backup copy did.
pub struct SqliteCopyReport {
    /// Number of backup steps taken.
    pub steps: u32,
    /// Times a writer's commit restarted the copy from page one.
    pub restarts: u32,
    /// Largest size the source `-wal` sidecar reached during the copy, or 0 when absent.
    pub wal_bytes: u64,
}

/// Copies the SQLite database at `src` into the new file `dst` with SQLite's online backup API. The online copy reads a consistent snapshot even while a writer is active in WAL mode, and it folds the `-wal` sidecar in; a plain byte copy of the file does neither. `src` is opened read-only and is never written. `dst` must not exist.
///
/// One read transaction is held on the source for the whole copy. The copy advances `step_pages` pages per step, pausing `step_pause` between steps, so a live database's writer can commit between steps; a commit that restarts the copy is counted in the report. A busy or locked source is retried every `pause` until `timeout` has elapsed since the last successful step, then the copy fails. The copy is left in rollback-journal mode so it opens read-only without `-wal`/`-shm` sidecars; Frank sets WAL again when it opens a restored store for writing.
pub fn copy_sqlite(src: &Path, dst: &Path, options: &SqliteCopyOptions) -> Result<SqliteCopyReport> {
    if dst.exists() {
        bail!("backup destination {} already exists", dst.display());
    }
    ensure!(options.step_pages >= 1, "sqliteStepPages must be at least 1");
    let step_pages = c_int::try_from(options.step_pages)?;
    let src_conn = open_read_only(src)?;
    // rusqlite gives every connection a 5 s busy handler. Left on, a locked read blocks for 5 s
    // before it returns Busy, past the budget below, so the loop owns the wait instead.
    src_conn.busy_timeout(Duration::ZERO)?;
    // Hold one read transaction for the whole copy so the backup reads one snapshot.
    src_conn
        .execute_batch("BEGIN")
        .with_context(|| format!("begin read on {}", src.display()))?;
    let read_started = Instant::now();
    loop {
        match src_conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
            row.get::<_, i64>(0)
        }) {
            Ok(_) => break,
            Err(error) if is_busy(&error) && read_started.elapsed() < options.timeout => {
                thread::sleep(options.pause);
            }
            Err(error) => {
                return Err(error).with_context(|| format!("read {} snapshot", src.display()));
            }
        }
    }
    let mut dst_conn =
        Connection::open(dst).with_context(|| format!("create {}", dst.display()))?;
    let backup = Backup::new(&src_conn, &mut dst_conn)
        .with_context(|| format!("copy {} to {}", src.display(), dst.display()))?;
    let wal_path = appended(src, "-wal");
    let mut report = SqliteCopyReport {
        steps: 0,
        restarts: 0,
        wal_bytes: 0,
    };
    // `sqlite3_backup_remaining` reads 0 before the first step, so the baseline is the first
    // step's own count; only a later increase means the copy restarted from page one.
    let mut last_remaining: Option<c_int> = None;
    let mut last_progress = Instant::now();
    loop {
        let result = backup
            .step(step_pages)
            .with_context(|| format!("copy {} to {}", src.display(), dst.display()))?;
        report.steps += 1;
        let remaining = backup.progress().remaining;
        // A step that was Busy or Locked copied nothing; a step that finished with More or Done and
        // still did not lower `remaining` restarted from page one (a restart after the first step
        // leaves `remaining` equal to the previous count when the step size matches).
        if matches!(result, StepResult::More | StepResult::Done) {
            if last_remaining.is_some_and(|previous| remaining >= previous) {
                report.restarts += 1;
            }
            last_remaining = Some(remaining);
        }
        if let Ok(meta) = fs::metadata(&wal_path) {
            report.wal_bytes = report.wal_bytes.max(meta.len());
        }
        match result {
            StepResult::Done => break,
            StepResult::More => {
                thread::sleep(options.step_pause);
                last_progress = Instant::now();
            }
            StepResult::Busy | StepResult::Locked => {
                if last_progress.elapsed() >= options.timeout {
                    bail!(
                        "copy {} to {}: source stayed busy or locked for {}s; the copy gave up",
                        src.display(),
                        dst.display(),
                        options.timeout.as_secs()
                    );
                }
                thread::sleep(options.pause);
            }
            _ => bail!(
                "copy {} to {}: backup step returned {result:?}",
                src.display(),
                dst.display()
            ),
        }
    }
    drop(backup);
    let _ = src_conn.execute_batch("COMMIT");
    // Exclusive locking lets SQLite leave WAL without shared memory, which network shares lack.
    dst_conn
        .pragma_update(None, "locking_mode", "EXCLUSIVE")
        .with_context(|| format!("set locking mode on {}", dst.display()))?;
    let mode: String = dst_conn
        .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
        .with_context(|| format!("set journal mode on {}", dst.display()))?;
    ensure!(
        mode == "delete",
        "{} stayed in journal mode {mode}",
        dst.display()
    );
    Ok(report)
}

/// Whether a SQLite error says another connection holds the database.
fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _)
            if matches!(
                failure.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

fn appended(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// zstd level of the rolling copy: 3, the level `zstd` itself defaults to, which compresses the session archive about 3 to 4 times.
const ZSTD_LEVEL: i32 = 3;

/// Seconds the daemon's backup thread waits before it looks again when no copy was made; `frank doctor`
/// gives a new archive three such waits for its first copy.
pub const SESSIONS_RETRY_SECS: u64 = 5 * 60;

/// The session archive and its rolling copy `<archive>.bak.zst`, resolved the way `sessionSearch.archivePath` resolves. The copy sits beside the archive so one directory holds both.
pub fn sessions_paths(agent_dir: &Path, settings: &Settings) -> Result<(PathBuf, PathBuf)> {
    let search = settings.get::<SessionSearchSettings>();
    let archive = session_archive::archive_path(agent_dir, search.archive_path.as_deref())?;
    let copy = rolling_copy(&archive);
    Ok((archive, copy))
}

fn rolling_copy(archive: &Path) -> PathBuf {
    appended(archive, ".bak.zst")
}

/// How a refused caller gets a copy: the daemon's backup thread makes a missing or late one at start.
const MAKE_COPY: &str = "run `frank daemon restart`, which makes a new copy in the background, and try again once the file is there";

/// Fails unless the rolling copy of `archive` is a non-empty file written within `max_age`. Call it before shrinking the archive or deleting its rows, and before opening it for writing. Callers pass twice `backup.sessionsSecs`, so a zero `max_age` means the copies are turned off.
pub fn require_fresh(archive: &Path, max_age: Duration) -> Result<()> {
    ensure!(
        !max_age.is_zero(),
        "backups of the session database are off because `backup.sessionsSecs` is 0; set it above 0, then {MAKE_COPY}"
    );
    let copy = rolling_copy(archive);
    let meta = match fs::metadata(&copy) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => bail!(
            "the session database has no backup: {} is missing; {MAKE_COPY}",
            copy.display()
        ),
        Err(error) => return Err(error).with_context(|| format!("stat {}", copy.display())),
    };
    // An empty file with a recent mtime is not due for a refresh, so it has to go first.
    ensure!(
        meta.is_file() && meta.len() > 0,
        "the session database backup {} is empty or not a regular file; remove it, then {MAKE_COPY}",
        copy.display()
    );
    let modified = meta
        .modified()
        .with_context(|| format!("read the mtime of {}", copy.display()))?;
    let age = SystemTime::now()
        .duration_since(modified)
        .unwrap_or(Duration::ZERO);
    ensure!(
        age <= max_age,
        "the session database backup {} is {:.1} hours old and the limit is {:.1} hours; {MAKE_COPY}",
        copy.display(),
        age.as_secs_f64() / 3600.0,
        max_age.as_secs_f64() / 3600.0
    );
    Ok(())
}

/// How long until `dst` is due for a refresh every `every`. Zero when `dst` is missing or its mtime is at least `every` old, so a missing copy is made at once and a zero interval means due now.
pub fn due_in(dst: &Path, every: Duration) -> Result<Duration> {
    let modified = match fs::metadata(dst) {
        Ok(meta) => meta
            .modified()
            .with_context(|| format!("read the mtime of {}", dst.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Duration::ZERO),
        Err(error) => return Err(error).with_context(|| format!("stat {}", dst.display())),
    };
    let age = SystemTime::now()
        .duration_since(modified)
        .unwrap_or(Duration::ZERO);
    Ok(every.saturating_sub(age))
}

fn remove_stale(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove stale {}", path.display())),
    }
}

/// Writes the file `src` as one zstd stream into the new file `dst`, at `ZSTD_LEVEL`.
fn compress_file(src: &Path, dst: &Path) -> Result<()> {
    let mut input = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let output = File::create(dst).with_context(|| format!("create {}", dst.display()))?;
    let mut encoder = zstd::stream::write::Encoder::new(output, ZSTD_LEVEL)
        .with_context(|| format!("start zstd for {}", dst.display()))?;
    // A restore has no other hash of the copy; `integrity_check` does not see changed text.
    encoder.include_checksum(true)?;
    io::copy(&mut input, &mut encoder)
        .with_context(|| format!("compress {} to {}", src.display(), dst.display()))?;
    encoder
        .finish()
        .with_context(|| format!("finish {}", dst.display()))?;
    Ok(())
}

/// Fails unless SQLite's `integrity_check` of the database `snapshot` reports no damage.
fn check_integrity(snapshot: &Path) -> Result<()> {
    let conn = open_read_only(snapshot)?;
    // One problem is enough to reject the copy, so SQLite stops at the first.
    let found: String = conn
        .query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))
        .with_context(|| format!("integrity_check of {}", snapshot.display()))?;
    ensure!(
        found == "ok",
        "integrity_check of {} failed: {found}",
        snapshot.display()
    );
    Ok(())
}

/// Fails unless the zstd file `compressed` unpacks to exactly the bytes of `original`.
fn check_unpacks_to(compressed: &Path, original: &Path) -> Result<()> {
    let input = File::open(compressed).with_context(|| format!("open {}", compressed.display()))?;
    let mut decoder = zstd::stream::Decoder::new(input)
        .with_context(|| format!("start zstd for {}", compressed.display()))?;
    let mut hashed = HashingWriter::new(io::sink());
    io::copy(&mut decoder, &mut hashed)
        .with_context(|| format!("unpack {}", compressed.display()))?;
    let (_, unpacked) = hashed.finish();
    ensure!(
        unpacked == sha256_file(original)?,
        "{} does not unpack to the bytes of {}",
        compressed.display(),
        original.display()
    );
    Ok(())
}

/// The bytes a SQLite file starts with.
const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";
/// The bytes a zstd frame starts with.
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
/// The part of a SQLite header that ends with `application_id`, a big-endian integer at byte 68.
const HEADER_BYTES: usize = 72;

/// The `application_id` in the SQLite header that `input` starts with. The archive keeps its own id
/// there: the field is in the first page, so every copy carries it and `VACUUM` keeps it. 0 is a
/// database that was never given one.
fn header_id(mut input: impl Read) -> Result<u32> {
    let mut header = [0u8; HEADER_BYTES];
    input
        .read_exact(&mut header)
        .context("read the SQLite header")?;
    ensure!(header.starts_with(SQLITE_MAGIC), "not a SQLite database");
    let [.., a, b, c, d] = header;
    Ok(u32::from_be_bytes([a, b, c, d]))
}

/// The id of the database inside the zstd copy `copy`; only its first block is unpacked.
fn copy_id(copy: &Path) -> Result<u32> {
    let input = File::open(copy).with_context(|| format!("open {}", copy.display()))?;
    let decoder = zstd::stream::Decoder::new(input)
        .with_context(|| format!("start zstd for {}", copy.display()))?;
    header_id(decoder).with_context(|| format!("read the id of {}", copy.display()))
}

fn set_new_id(conn: &Connection) -> Result<()> {
    let id: i64 = conn.query_row("SELECT 1 + abs(random() % 2147483647)", [], |row| row.get(0))?;
    conn.pragma_update(None, "application_id", id)?;
    Ok(())
}

fn has_table(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        params![name],
        |row| row.get(0),
    )
}

/// Gives the archive `src` an id when it has none. Ok(false) when its tables are not made yet: the
/// process that creates it is still at work, and a write now would fix the page layout before it does.
fn ensure_id(src: &Path, wait: Duration) -> Result<bool> {
    let conn = Connection::open_with_flags(src, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .with_context(|| format!("open {}", src.display()))?;
    // rusqlite takes i32 milliseconds and panics above that.
    conn.busy_timeout(wait.min(Duration::from_millis(i32::MAX as u64)))?;
    if !has_table(&conn, "session_messages")
        .with_context(|| format!("read the tables of {}", src.display()))?
    {
        return Ok(false);
    }
    let id: i64 = conn.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    if id == 0 {
        set_new_id(&conn).with_context(|| format!("give {} an id", src.display()))?;
    }
    Ok(true)
}

/// Whether the archive `src`, just copied to `snapshot`, is a later state of the database in the copy
/// `dst`, so that `dst` can be replaced. The two hold the same id then. A copy older than the ids is
/// judged by time: a file created after the copy was written is not the database the copy was made
/// from. When neither can be told the answer is no, which costs space and loses nothing.
fn continues(dst: &Path, src: &Path, snapshot: &Path) -> Result<bool> {
    let meta = match fs::metadata(dst) {
        Ok(meta) if meta.len() > 0 => meta,
        Ok(_) => return Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error).with_context(|| format!("stat {}", dst.display())),
    };
    Ok(match copy_id(dst) {
        Ok(0) => {
            let created = fs::metadata(src).and_then(|meta| meta.created());
            matches!((created, meta.modified()), (Ok(created), Ok(copied)) if created <= copied)
        }
        Ok(id) => {
            let snapshot = File::open(snapshot)
                .with_context(|| format!("open {}", snapshot.display()))?;
            id == header_id(snapshot)?
        }
        Err(_) => false,
    })
}

/// `<base>.<label>-<UTC time><end>`, with a number after the time when that name is taken, by a database
/// or by a sidecar of one: a restore killed part way can leave the sidecar alone.
fn unused_path(base: &Path, label: &str, at: SystemTime, end: &str) -> PathBuf {
    let stamp = DateTime::<Utc>::from(at).format("%Y%m%dT%H%M%SZ");
    let mut path = appended(base, &format!(".{label}-{stamp}{end}"));
    let mut number = 2u32;
    let taken = |path: &Path| {
        std::iter::once("")
            .chain(SIDECARS)
            .any(|end| fs::symlink_metadata(appended(path, end)).is_ok())
    };
    while taken(&path) {
        path = appended(base, &format!(".{label}-{stamp}-{number}{end}"));
        number += 1;
    }
    path
}

/// Moves the rolling copy `copy` of `archive` to `<archive>.kept-<when it was made>.bak.zst`.
fn keep_copy(archive: &Path, copy: &Path) -> Result<PathBuf> {
    let made = fs::metadata(copy)
        .and_then(|meta| meta.modified())
        .with_context(|| format!("read the mtime of {}", copy.display()))?;
    let kept = unused_path(archive, "kept", made, ".bak.zst");
    fs::rename(copy, &kept)
        .with_context(|| format!("keep {} as {}", copy.display(), kept.display()))?;
    Ok(kept)
}

/// The copies `refresh_sqlite` kept under a second name, newest first. Nothing removes them by itself.
pub fn kept_copies(archive: &Path) -> Result<Vec<PathBuf>> {
    named_beside(archive, "kept", ".bak.zst")
}

/// The label in the name a restore gives the database it replaces.
const SET_ASIDE: &str = "before-restore";

/// Whether `name` is the file name of a database a restore set aside. Nothing writes such a file
/// again, and it may be one SQLite cannot read.
pub fn is_set_aside(name: &str) -> bool {
    name.strip_suffix(".sqlite")
        .and_then(|stem| stem.rsplit_once('.'))
        .and_then(|(_, last)| last.strip_prefix(SET_ASIDE))
        .is_some_and(|time| time.starts_with('-'))
}

/// The databases earlier restores of `db` set aside, newest first.
pub fn set_aside_databases(db: &Path) -> Result<Vec<PathBuf>> {
    named_beside(&db.with_extension(""), SET_ASIDE, ".sqlite")
}

/// The files `<base>.<label>-...<end>`, last name first.
fn named_beside(base: &Path, label: &str, end: &str) -> Result<Vec<PathBuf>> {
    let (Some(dir), Some(name)) = (base.parent(), base.file_name()) else {
        return Ok(Vec::new());
    };
    let start = format!("{}.{label}-", name.to_string_lossy());
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("list {}", dir.display())),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("list {}", dir.display()))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&start) && name.ends_with(end) {
            found.push(entry.path());
        }
    }
    found.sort_unstable_by(|a, b| b.cmp(a));
    Ok(found)
}

/// What a finished `refresh_sqlite` did besides writing the new copy.
pub struct Refreshed {
    /// Where the copy that was there before now lies, when it holds another database than the new one.
    pub kept: Option<PathBuf>,
}

/// Refreshes `dst` with a zstd-compressed, SQLite-safe copy of `src`. SQLite's online backup writes into a database file, not a stream, so the snapshot goes to `<dst>.snapshot`; it is compressed into `<dst>.part` and removed. Before `<dst>.part` replaces `dst`, the snapshot must pass `integrity_check` and `<dst>.part` must unpack to the snapshot's exact bytes, so prune and cold seal never rely on a damaged copy; a failed check keeps the old `dst`. `<dst>.part` is then renamed over `dst`, because a rename is atomic, so a reader sees the old copy or the new one, never a partial file.
///
/// A `src` that is not a later state of the database in `dst` was made anew after a loss, and `dst` may be all that is left of the old one, so `dst` is first moved to a second name (`Refreshed::kept`) that no later refresh touches. Returns Ok(None) when `src` does not exist yet or has no tables yet, as on a fresh install.
pub fn refresh_sqlite(
    src: &Path,
    dst: &Path,
    options: &SqliteCopyOptions,
) -> Result<Option<Refreshed>> {
    if !src.exists() || !ensure_id(src, options.timeout)? {
        return Ok(None);
    }
    let part = appended(dst, ".part");
    let snapshot = appended(dst, ".snapshot");
    remove_stale(&part)?;
    remove_stale(&snapshot)?;
    let refreshed = copy_sqlite(src, &snapshot, options)
        .and_then(|_| check_integrity(&snapshot))
        .and_then(|()| compress_file(&snapshot, &part))
        .and_then(|()| check_unpacks_to(&part, &snapshot))
        .and_then(|()| continues(dst, src, &snapshot))
        .and_then(|continues| {
            remove_stale(&snapshot)?;
            let kept = if continues {
                None
            } else {
                Some(keep_copy(src, dst)?)
            };
            publish_file(&part, dst)?;
            Ok(Refreshed { kept })
        });
    if refreshed.is_err() {
        // A failed copy must not leave a partial file or an uncompressed snapshot beside the archive
        // for an interval. The error is the one to report; a remove that fails here is retried by the
        // next attempt, which removes the stale files first.
        let _ = fs::remove_file(&part);
        let _ = fs::remove_file(&snapshot);
    }
    refreshed.map(Some)
}

/// The files SQLite reads beside a database. One left by another database is replayed into the file it
/// now lies beside and damages it, so a restore moves them with the database they belong to.
const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];

/// The copies a restore of `archive` can start from: the rolling copy, then the kept ones, newest first.
pub fn restore_sources(archive: &Path) -> Result<Vec<PathBuf>> {
    let copy = rolling_copy(archive);
    let mut sources = kept_copies(archive)?;
    if fs::metadata(&copy).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
        sources.insert(0, copy);
    }
    Ok(sources)
}

/// What one session database holds, by number of rows.
pub struct Contents {
    pub roles: BTreeMap<String, i64>,
    /// User and assistant messages of root chats, or `None` in a database older than that mark.
    pub root_chat: Option<i64>,
    pub newest_ms: Option<i64>,
    /// Every table except the search indexes.
    pub tables: BTreeMap<String, i64>,
}

fn contents(conn: &Connection) -> Result<Contents> {
    ensure!(
        has_table(conn, "session_messages")?,
        "it holds no session_messages table, so it is not a session database"
    );
    let roles: BTreeMap<String, i64> = conn
        .prepare("SELECT role, COUNT(*) FROM session_messages GROUP BY role")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let newest_ms = conn.query_row("SELECT MAX(timestamp_ms) FROM session_messages", [], |row| {
        row.get(0)
    })?;
    let marks_lanes: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('archived_file') WHERE name = 'lane')",
        [],
        |row| row.get(0),
    )?;
    let root_chat = if marks_lanes {
        Some(conn.query_row(
            "SELECT COUNT(*) FROM session_messages m JOIN archived_file f ON f.path = m.session_file \
             WHERE f.lane = 0 AND m.role IN ('user', 'assistant')",
            [],
            |row| row.get(0),
        )?)
    } else {
        None
    };
    let names: Vec<String> = conn
        .prepare(
            r"SELECT name FROM sqlite_master WHERE type = 'table' AND sql NOT LIKE 'CREATE VIRTUAL%'
              AND name NOT LIKE 'sqlite\_%' ESCAPE '\' AND name NOT LIKE '%\_fts\_%' ESCAPE '\'",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut tables = BTreeMap::new();
    for name in names {
        let count = format!("SELECT COUNT(*) FROM \"{}\"", name.replace('"', "\"\""));
        let rows: i64 = conn.query_row(&count, [], |row| row.get(0))?;
        tables.insert(name, rows);
    }
    Ok(Contents {
        roles,
        root_chat,
        newest_ms,
        tables,
    })
}

/// The database a restore replaces, compared with the copy.
pub struct Present {
    pub contents: Contents,
    /// Messages the copy does not hold, by role.
    pub only_here: BTreeMap<String, i64>,
    /// Rows of the copy whose text was redacted after it was made, so the restore brings it back.
    pub unredacted: Vec<i64>,
}

fn compare(present: &Connection, copy: &Connection) -> Result<Present> {
    let contents = contents(present)?;
    let mut held =
        copy.prepare("SELECT 1 FROM session_messages WHERE session_file = ?1 AND entry_id = ?2")?;
    let mut only_here: BTreeMap<String, i64> = BTreeMap::new();
    let mut messages = present.prepare("SELECT role, session_file, entry_id FROM session_messages")?;
    let mut rows = messages.query([])?;
    while let Some(row) = rows.next()? {
        let (file, entry): (String, String) = (row.get(1)?, row.get(2)?);
        if !held.exists(params![file, entry])? {
            *only_here.entry(row.get(0)?).or_insert(0) += 1;
        }
    }
    let mut unredacted: Vec<i64> = Vec::new();
    if has_table(present, "redacted_message")? {
        let known = if has_table(copy, "redacted_message")? {
            "AND NOT EXISTS (SELECT 1 FROM redacted_message r \
             WHERE r.session_file = m.session_file AND r.entry_id = m.entry_id)"
        } else {
            ""
        };
        let mut find = copy.prepare(&format!(
            "SELECT m.id FROM session_messages m WHERE m.session_file = ?1 AND m.entry_id = ?2 {known}"
        ))?;
        let mut redacted = present.prepare("SELECT session_file, entry_id FROM redacted_message")?;
        let mut rows = redacted.query([])?;
        while let Some(row) = rows.next()? {
            let (file, entry): (String, String) = (row.get(0)?, row.get(1)?);
            for id in find.query_map(params![file, entry], |row| row.get(0))? {
                unredacted.push(id?);
            }
        }
    }
    Ok(Present {
        contents,
        only_here,
        unredacted,
    })
}

/// Opens the database a restore would replace, for reading. While another process has it open this is
/// an ordinary read. Otherwise no file may change or appear: SQLite then takes no lock and keeps the
/// index of a leftover `-wal` in memory, and with no `-wal` to read it is told the file cannot change.
fn open_present(db: &Path, in_use: bool) -> Result<Connection> {
    if in_use {
        return open_read_only(db);
    }
    let failed = || format!("open {} read-only", db.display());
    if fs::metadata(appended(db, "-wal")).is_ok_and(|meta| meta.len() > 0) {
        let conn =
            Connection::open_with_flags_and_vfs(db, OpenFlags::SQLITE_OPEN_READ_ONLY, c"unix-none")
                .with_context(failed)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        return Ok(conn);
    }
    let mut uri = String::from("file:");
    for &byte in std::path::absolute(db)?.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri.push_str("?immutable=1");
    Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(failed)
}

/// Writes the database in `from` into the new file `part`: a zstd copy is unpacked, and a plain SQLite
/// file (one a restore set aside, or one from `frank backup`) is copied with its `-wal` folded in.
fn unpack(from: &Path, part: &Path, options: &SqliteCopyOptions) -> Result<()> {
    let mut start = [0u8; ZSTD_MAGIC.len()];
    let mut input = File::open(from).with_context(|| format!("open {}", from.display()))?;
    input
        .read_exact(&mut start)
        .with_context(|| format!("read {}", from.display()))?;
    drop(input);
    if start != ZSTD_MAGIC {
        return copy_sqlite(from, part, options).map(|_| ());
    }
    let input = File::open(from).with_context(|| format!("open {}", from.display()))?;
    let mut decoder = zstd::stream::Decoder::new(input)
        .with_context(|| format!("start zstd for {}", from.display()))?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(part)
        .with_context(|| format!("create {}", part.display()))?;
    io::copy(&mut decoder, &mut output)
        .with_context(|| format!("unpack {} to {}", from.display(), part.display()))?;
    Ok(())
}

/// Folds any log into the database `part` and leaves it in rollback-journal mode, so that it is one
/// file. `new_id` gives it an id of its own.
fn settle_part(part: &Path, new_id: bool) -> Result<()> {
    let conn = Connection::open_with_flags(part, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
    let mode: String = conn.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
    ensure!(mode == "delete", "it stayed in journal mode {mode}");
    if new_id {
        set_new_id(&conn)?;
    }
    Ok(())
}

/// What `prepare_restore` works on.
pub struct RestoreRequest<'a> {
    pub from: &'a Path,
    /// The archive as the settings name it; its rolling copy lies beside it.
    pub archive: &'a Path,
    /// The file the archive's path leads to: another one than `archive` only through a symbolic link.
    pub db: &'a Path,
    /// Another process has the present database open.
    pub in_use: bool,
    pub dry_run: bool,
}

/// A copy unpacked beside the database it is to replace and checked whole. The unpacked file is removed
/// when this drops without `install`.
pub struct Restore {
    db: PathBuf,
    part: PathBuf,
    pub copy: Contents,
    /// The database there now, `None` when there is none; the text says why it could not be read.
    pub present: Option<std::result::Result<Present, String>>,
}

/// Removes the unpacked database `part` and what SQLite may have left beside it.
fn remove_part(part: &Path) -> Result<()> {
    remove_stale(part)?;
    for end in SIDECARS {
        remove_stale(&appended(part, end))?;
    }
    Ok(())
}

/// Unpacks the copy, checks it and compares it with the present database, which is only read.
///
/// A restored rolling copy keeps its id, since the next copy continues it. Any other source gets a new
/// one: the rolling copy may hold a later state of that same database, and with the old id the next
/// refresh would replace it.
pub fn prepare_restore(
    request: &RestoreRequest<'_>,
    options: &SqliteCopyOptions,
) -> Result<Restore> {
    let RestoreRequest {
        from,
        archive,
        db,
        in_use,
        dry_run,
    } = *request;
    let real = fs::canonicalize(from).with_context(|| format!("find {}", from.display()))?;
    ensure!(
        fs::canonicalize(db).ok().as_ref() != Some(&real),
        "{} is the present database itself",
        from.display()
    );
    let rolling = fs::canonicalize(rolling_copy(archive)).is_ok_and(|copy| copy == real);
    // A dry run holds no lock, so it must not share a name with a restore that is under way.
    let part = appended(db, if dry_run { ".dry-run.part" } else { ".restore.part" });
    remove_part(&part)?;
    let read = || -> Result<(Contents, Option<std::result::Result<Present, String>>)> {
        unpack(from, &part, options)?;
        settle_part(&part, !rolling)
            .and_then(|()| check_integrity(&part))
            .with_context(|| format!("{} did not pass the check", from.display()))?;
        let copy = open_read_only(&part)?;
        let held = contents(&copy).with_context(|| format!("read {}", from.display()))?;
        let present = db.exists().then(|| {
            open_present(db, in_use)
                .and_then(|present| compare(&present, &copy))
                .map_err(|error| format!("{error:#}"))
        });
        Ok((held, present))
    };
    match read() {
        Ok((copy, present)) => Ok(Restore {
            db: db.to_path_buf(),
            part,
            copy,
            present,
        }),
        Err(error) => {
            // The error is what the caller needs; a file left behind is removed by the next restore.
            let _ = remove_part(&part);
            Err(error)
        }
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        // A file left behind is removed by the next restore.
        let _ = remove_part(&self.part);
    }
}

impl Restore {
    /// Puts the checked database in place and returns the name the present one was moved to, `None`
    /// when there was no database, though a sidecar left without one is still moved. The caller must
    /// keep every other process out of the database meanwhile.
    ///
    /// The present files first get their second names as hard links, so from then on a complete set
    /// lies under the new name whatever happens. With no sidecar, one rename replaces the database. With
    /// one, the database's own name goes first and the sidecars after it, so none ever lies beside the
    /// restored file. A failed step puts the old names back; a kill between those steps leaves no
    /// database in place, and the next restore puts one there.
    pub fn install(&self) -> Result<Option<PathBuf>> {
        fs::set_permissions(&self.part, fs::Permissions::from_mode(0o600))
            .and_then(|()| File::open(&self.part)?.sync_all())
            .with_context(|| format!("flush {}", self.part.display()))?;
        let aside = unused_path(
            &self.db.with_extension(""),
            SET_ASIDE,
            SystemTime::now(),
            ".sqlite",
        );
        // The database last: it is put back after its sidecars and taken away before them.
        let mut moved = SIDECARS.to_vec();
        moved.push("");
        moved.retain(|end| fs::symlink_metadata(appended(&self.db, end)).is_ok());
        if let Err(error) = self.swap(&aside, &moved) {
            return Err(match self.put_back(&aside, &moved) {
                Ok(()) => error.context("nothing was restored; the present database is as it was"),
                Err(undo) => error.context(format!(
                    "nothing was restored, and the old names could not be put back ({undo}); the present database lies whole at {}",
                    aside.display()
                )),
            });
        }
        self.sync_dir()
            .context("the restored database is in place, but its folder could not be flushed")?;
        Ok(moved.contains(&"").then_some(aside))
    }

    fn swap(&self, aside: &Path, moved: &[&str]) -> Result<()> {
        for end in moved {
            let (live, second) = (appended(&self.db, end), appended(aside, end));
            fs::hard_link(&live, &second)
                .with_context(|| format!("name {} also {}", live.display(), second.display()))?;
        }
        self.sync_dir()?;
        if moved.iter().any(|end| !end.is_empty()) {
            for end in moved.iter().rev() {
                let live = appended(&self.db, end);
                fs::remove_file(&live).with_context(|| format!("move {} away", live.display()))?;
            }
        }
        fs::rename(&self.part, &self.db)
            .with_context(|| format!("put {} in place", self.db.display()))
    }

    fn put_back(&self, aside: &Path, moved: &[&str]) -> io::Result<()> {
        for end in moved {
            let (live, second) = (appended(&self.db, end), appended(aside, end));
            if fs::symlink_metadata(&live).is_err() {
                fs::hard_link(&second, &live)?;
            }
        }
        for end in moved {
            // The file keeps its own name; a second name that stays is only clutter.
            let _ = fs::remove_file(appended(aside, end));
        }
        Ok(())
    }

    fn sync_dir(&self) -> Result<()> {
        let dir = match self.db.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        File::open(dir)
            .and_then(|dir| dir.sync_all())
            .with_context(|| format!("flush {}", dir.display()))
    }
}

/// Writes through to `inner` while hashing every byte written, so a copy can be hashed in one pass.
pub struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> HashingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    /// Returns the wrapped writer and the lowercase hex SHA-256 of everything written.
    pub fn finish(self) -> (W, String) {
        (self.inner, hex(&self.hasher.finalize()))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Streams the file at `path` in 1 MiB chunks and returns its lowercase hex SHA-256.
pub fn sha256_file(path: &Path) -> Result<String> {
    const CHUNK_BYTES: usize = 1024 * 1024;
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK_BYTES];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

/// The stage a file has reached in the backup set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RowState {
    Copied,
    Hashed,
    HddOnly,
    Verified,
}

/// One file's row in the backup manifest.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ManifestRow {
    pub rel: String,
    pub len: u64,
    pub mtime_ns: u64,
    pub mode: u32,
    pub sha256: String,
    pub state: RowState,
    pub verified_at: i64,
}

/// The backup manifest read from its JSON Lines file.
pub struct Manifest {
    pub rows: BTreeMap<String, ManifestRow>,
    pub truncated: bool,
}

/// Reads the manifest at `path`. `None` when the file is missing. A trailing line without a newline
/// is ignored and sets `truncated`, since an append interrupted mid-line left it incomplete. The
/// bytes are split before decoding, so a tear inside a multi-byte character still leaves the
/// complete lines readable.
pub fn read_manifest(path: &Path) -> Result<Option<Manifest>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let mut truncated = false;
    let complete = match bytes.iter().rposition(|&byte| byte == b'\n') {
        Some(index) if index + 1 == bytes.len() => &bytes[..index + 1],
        Some(index) => {
            truncated = true;
            &bytes[..index + 1]
        }
        None if bytes.is_empty() => &bytes[..],
        None => {
            truncated = true;
            &bytes[..0]
        }
    };
    let mut rows = BTreeMap::new();
    for line in complete.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let line = std::str::from_utf8(line)
            .with_context(|| format!("decode manifest row in {}", path.display()))?;
        let row: ManifestRow = serde_json::from_str(line)
            .with_context(|| format!("parse manifest row in {}", path.display()))?;
        rows.insert(row.rel.clone(), row);
    }
    Ok(Some(Manifest { rows, truncated }))
}

/// Appends `rows` to the manifest at `path`, one JSON line each, and flushes the file to disk once.
pub fn append_manifest_rows(path: &Path, rows: &[ManifestRow]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let mut lines = String::new();
    for row in rows {
        lines.push_str(
            &serde_json::to_string(row)
                .with_context(|| format!("serialize manifest row for {}", path.display()))?,
        );
        lines.push('\n');
    }
    file.write_all(lines.as_bytes())
        .with_context(|| format!("append {}", path.display()))?;
    file.sync_data()
        .with_context(|| format!("flush {}", path.display()))?;
    Ok(())
}

/// Rewrites the manifest at `path` compactly, one JSON line per row in key order, atomically. A
/// non-regular file already at `path` is refused.
pub fn write_manifest(path: &Path, rows: &BTreeMap<String, ManifestRow>) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => ensure!(
            meta.file_type().is_file(),
            "{} is not a regular file",
            path.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("stat {}", path.display())),
    }
    let mut text = String::new();
    for row in rows.values() {
        text.push_str(
            &serde_json::to_string(row)
                .with_context(|| format!("serialize manifest row for {}", path.display()))?,
        );
        text.push('\n');
    }
    durable_write_with(path, |out| {
        out.write_all(text.as_bytes())?;
        Ok(())
    })
    .with_context(|| format!("write manifest {}", path.display()))
}
