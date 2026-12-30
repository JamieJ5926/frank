//! The one sqlite index over the saved session transcripts, and the one ingest that fills it.
//!
//! The session files stay the source of truth and the index can always be dropped and rebuilt from
//! them. A single walk reads each file once, or for a metrics view only the bytes appended past its
//! checkpoint offset, and feeds both derived views: the metrics tables
//! (`crate::metrics`, the call, tool call and event rows behind `frank usage`) and the search
//! tables (`crate::session_search`, the rows behind `frank sessions search --transcripts` and
//! `history_search` with `all_roles: true`).
//! The database is `metrics.dbPath`, by default `<agent_dir>/metrics.sqlite`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context as _;
use frank_tool_api::api::Handles;
use frank_tool_api::path_refusal::{PathRefusal, WalkEntry, WalkRefusal};
use frank_types::QuotaWindow;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};

use crate::metrics;
use crate::private_store;
use crate::session_search::{self, modified_ms};
use frank_session::session;
use frank_session::session::SessionManager;
use frank_session::session::entries::CallEntry;
use frank_settings::Settings;
use frank_settings::metrics::MetricsSettings;
use frank_settings::session_search::SessionSearchSettings;

const DB_FILE_NAME: &str = "metrics.sqlite";

/// The file `sessionSearch.dbPath` named before the search tables moved into the shared database.
const LEGACY_SEARCH_DB_FILE: &str = "session-search.sqlite";

/// One live SQLite database and the files that belong to it, as one listing of its directory saw them
/// (`IndexRefusal` reuses it across tool calls until that directory changes). No tool may open
/// these files: a process that holds a SQLite connection loses its locks when any descriptor on the
/// same file is closed, and the daemon's `-shm` then dies (see docs/tools.md#grep). `holds` refuses a
/// path named like the database, a sidecar or a `.corrupt-<ms>` copy in the database's directory, and a
/// path whose device and inode are those of the database or a sidecar that existed when `of` ran (a
/// symlink or hard link). A sidecar or a `.corrupt-*` copy created during the call is still refused by
/// name; the device and inode identity is the one of the snapshot a call starts with, and is read
/// again by `holds` for a path whose link count is above one.
#[derive(Clone)]
pub struct IndexFiles {
    db: PathBuf,
    /// The canonical directory of `db`, or `None` when it cannot be read.
    dir: Option<PathBuf>,
    ids: Vec<(u64, u64)>,
    /// Whether only a change of names in the database's directory can change this snapshot: every
    /// read succeeded and no recorded path is a symlink, whose target can be replaced elsewhere.
    reusable: bool,
}

impl IndexFiles {
    pub fn of(db: &Path) -> Self {
        let dir = db.parent().and_then(|dir| fs::canonicalize(dir).ok());
        let mut reusable = dir.is_some();
        let mut paths: Vec<PathBuf> = ["", "-wal", "-shm", "-journal"]
            .iter()
            .map(|suffix| with_suffix(db, suffix))
            .collect();
        // A rebuild renames the corrupt database and its sidecars to `<name>.corrupt-<ms>...` (or to
        // `<name>.carry-failed-<ms>...` when its live rows could not be carried), and the daemon's connection
        // stays open on those inodes. Record every such entry too.
        if let (Some(dir), Some(db_name)) = (&dir, db.file_name()) {
            let db_text = db_name.to_string_lossy();
            match fs::read_dir(dir) {
                Ok(entries) => {
                    for entry in entries {
                        let Ok(entry) = entry else {
                            reusable = false;
                            continue;
                        };
                        if entry
                            .file_name()
                            .to_string_lossy()
                            .strip_prefix(db_text.as_ref())
                            .is_some_and(is_damaged_copy_suffix)
                        {
                            paths.push(entry.path());
                        }
                    }
                }
                Err(_) => reusable = false,
            }
        }
        let mut ids = Vec::with_capacity(paths.len());
        for path in &paths {
            let meta = fs::symlink_metadata(path).and_then(|meta| {
                if !meta.is_symlink() {
                    return Ok(meta);
                }
                reusable = false;
                fs::metadata(path)
            });
            match meta {
                Ok(meta) => ids.push((meta.dev(), meta.ino())),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => reusable = false,
            }
        }
        Self {
            db: db.to_path_buf(),
            dir,
            ids,
            reusable,
        }
    }

    pub fn holds(&self, path: &Path) -> bool {
        if self.is_named(path) {
            return true;
        }
        let Ok(meta) = fs::metadata(path) else {
            return false;
        };
        self.holds_meta(&meta)
    }

    /// The identity part of `holds` for a name that is not one of the database's, from metadata the
    /// caller already read once for every database in a walk.
    pub fn holds_meta(&self, meta: &fs::Metadata) -> bool {
        let id = (meta.dev(), meta.ino());
        if self.ids.contains(&id) {
            return true;
        }
        // A regular file with a link count above one can be a file created after the walk started,
        // hard-linked into the tree, so its identity is read from a fresh listing of the database
        // directory; the device and inode already read from the path answer the comparison.
        meta.is_file()
            && meta.nlink() > 1
            && Self::of(&self.db).ids.contains(&id)
    }

    /// Whether `path` is the database, a sidecar or a `.corrupt-*` copy by name, in the database's
    /// directory. `frank usage --rebuild` moves the corrupt database to `<name>.corrupt-<ms>`.
    fn is_named(&self, path: &Path) -> bool {
        let (Some(dir), Some(name), Some(db_name)) =
            (&self.dir, path.file_name(), self.db.file_name())
        else {
            return false;
        };
        let db_text = db_name.to_string_lossy();
        let name_text = name.to_string_lossy();
        let named = name == db_name
            || name_text.strip_prefix(db_text.as_ref()).is_some_and(|rest| {
                matches!(rest, "-wal" | "-shm" | "-journal") || is_damaged_copy_suffix(rest)
            });
        named
            && path
                .parent()
                .and_then(|parent| fs::canonicalize(parent).ok())
                .is_some_and(|parent| &parent == dir)
    }
}

/// Where the index lives: the settings that name its file, resolved against the agent directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub agent_dir: PathBuf,
    /// `metrics.dbPath`, or a resolved index file a daemon pinned for its archive child: a
    /// `PathBuf` so a non-UTF-8 path survives intact instead of through a lossy string.
    pub metrics_db: Option<PathBuf>,
    /// `sessionSearch.dbPath`, which no longer names a database of its own.
    pub legacy_search_db: Option<String>,
    /// `metrics.busyTimeoutMs`, how long a write waits for another process's lock.
    pub busy_timeout_ms: u64,
}

impl Location {
    /// Both keys are global-layer only, so `global` is the global layer's settings.
    pub fn of(agent_dir: &Path, global: &Settings) -> Self {
        Self {
            agent_dir: agent_dir.to_path_buf(),
            metrics_db: global.get::<MetricsSettings>().db_path.clone().map(PathBuf::from),
            legacy_search_db: global.get::<SessionSearchSettings>().db_path.clone(),
            busy_timeout_ms: global.get::<MetricsSettings>().busy_timeout_ms,
        }
    }

    /// `metrics.dbPath` when set (`~` expands to HOME, a relative path resolves against the agent
    /// directory), else `<agent_dir>/metrics.sqlite`.
    pub fn path(&self) -> anyhow::Result<PathBuf> {
        match &self.metrics_db {
            Some(configured) if !configured.as_os_str().is_empty() => {
                // A configured `metrics.dbPath` is a settings string, so it is UTF-8 and the
                // settings-file rules apply; a pinned file is already resolved absolute.
                if let Some(text) = configured.to_str() {
                    frank_fs::path_utils::resolve_under(
                        &self.agent_dir,
                        text,
                        DB_FILE_NAME,
                        "metrics.dbPath",
                    )
                } else if configured.is_absolute() {
                    Ok(configured.clone())
                } else {
                    // A relative non-UTF-8 pin: `resolve_under` cannot take it, so join it the
                    // same way it joins a relative configured path.
                    Ok(self.agent_dir.join(configured))
                }
            }
            _ => Ok(self.agent_dir.join(DB_FILE_NAME)),
        }
    }

    /// Opens the index, after retiring the separate search database an earlier build wrote.
    pub fn open(&self) -> anyhow::Result<Store> {
        let path = self.path()?;
        let conn = open(&path, self.busy_timeout_ms)?;
        metrics::price_stored_calls(&conn, &self.agent_dir)?;
        let notes = self.retire_legacy_search_db(&path);
        Ok(Store { conn, notes })
    }

    /// Opens the index for reading only, or `None` while its file does not exist yet. `open` writes
    /// on every call (journal mode, both schemas), so it takes the write lock; a reader that polls
    /// must never take that lock, or it is refused with `database is locked` whenever a writer
    /// holds it. This creates nothing, sets no write pragma and applies no schema, so it holds no
    /// lock beyond a read. Nothing is retired, so the notes are empty. A path that cannot be read is
    /// an error, not a missing database: `None` means the file is not there yet.
    pub fn open_read_only(&self) -> anyhow::Result<Option<Store>> {
        let path = self.path()?;
        match path.try_exists() {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("reading session index {}", path.display()))
            }
        }
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening session index {}", path.display()))?;
        conn.busy_timeout(Duration::from_millis(self.busy_timeout_ms.min(i32::MAX as u64)))?;
        conn.execute_batch("PRAGMA query_only = ON")?;
        Ok(Some(Store {
            conn,
            notes: Vec::new(),
        }))
    }

    /// The identity of the index file as it stands now, or `None` while it does not exist yet. A
    /// reader that keeps a connection compares this with what it opened on: `frank usage --rebuild`
    /// and a restore replace the file in place, and the connection then keeps reading the file it
    /// opened, so the reader reopens on a different identity.
    pub fn read_only_file_id(&self) -> anyhow::Result<Option<FileId>> {
        Ok(file_id(&self.path()?))
    }

    /// `sessionSearch.dbPath` is ignored now that the search tables live in the shared database.
    /// The file an earlier build kept there holds nothing the session files do not, so it is
    /// deleted once it is recognised as that index and not the shared database itself. A rerun
    /// finds nothing left to delete. Each thing done or ignored is returned as a note.
    fn retire_legacy_search_db(&self, store: &Path) -> Vec<String> {
        let mut notes = Vec::new();
        if self
            .legacy_search_db
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        {
            notes.push(format!(
                "sessionSearch.dbPath is ignored: the search index is part of the session index database ({}), named by metrics.dbPath. Remove sessionSearch.dbPath from your settings.",
                store.display()
            ));
        }
        let legacy = match frank_fs::path_utils::resolve_under(
            &self.agent_dir,
            self.legacy_search_db.as_deref().unwrap_or_default(),
            LEGACY_SEARCH_DB_FILE,
            "sessionSearch.dbPath",
        ) {
            Ok(legacy) => legacy,
            Err(error) => {
                notes.push(format!("{error:#}"));
                return notes;
            }
        };
        if legacy == store || !holds_only_search_tables(&legacy) {
            return notes;
        }
        let mut gone = true;
        for suffix in ["", "-wal", "-shm"] {
            let mut name = legacy.clone().into_os_string();
            name.push(suffix);
            match fs::remove_file(&name) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    gone = false;
                    notes.push(format!(
                        "could not remove {}: {error}",
                        Path::new(&name).display()
                    ));
                }
            }
        }
        if gone {
            notes.push(format!(
                "removed the old session search index {}; its rows are rebuilt in {}",
                legacy.display(),
                store.display()
            ));
        }
        notes
    }
}

/// Whether `path` is a database an earlier build kept only the search tables in: it has the search
/// tables and none of the metrics tables.
fn holds_only_search_tables(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Ok(conn) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return false;
    };
    let has = |name: &str| {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |row| row.get::<_, i64>(0),
        )
        .is_ok_and(|count| count > 0)
    };
    has("indexed_file") && has("hit") && !has("ingest")
}

/// An open index and what opening it did.
#[derive(Debug)]
pub struct Store {
    pub conn: Connection,
    /// Warnings and notices for the user: a retired database, an ignored setting.
    pub notes: Vec<String>,
}

/// Which derived tables a catch-up writes. Each follows the setting that turns its command on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Parts {
    /// `metrics.enabled`.
    pub metrics: bool,
    /// `sessionSearch.liveSecs` when `sessionSearch.enabled`, else `None`.
    pub search_live_secs: Option<u64>,
    /// `metrics.errorTextMaxBytes`, the bound on each `tool_call.error_text`.
    pub error_text_max_bytes: u64,
}

impl Parts {
    pub fn of(settings: &Settings) -> Self {
        let metrics = settings.get::<MetricsSettings>();
        let search = settings.get::<SessionSearchSettings>();
        Self {
            metrics: metrics.enabled,
            search_live_secs: search.enabled.then_some(search.live_secs),
            error_text_max_bytes: metrics.error_text_max_bytes,
        }
    }
}

/// Session files a catch-up opened for parsing, and their bytes: the cost the index pays per pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ParseCount {
    pub files: usize,
    pub bytes: u64,
}

impl ParseCount {
    pub fn record(&mut self, bytes: u64) {
        self.files += 1;
        self.bytes += bytes;
    }
}

/// What one catch-up did.
#[derive(Debug, Default)]
pub struct CatchUp {
    pub files_scanned: usize,
    /// Session files whose metrics rows were rewritten, and the call rows they hold.
    pub sessions_ingested: usize,
    pub calls_written: usize,
    /// Session files whose search rows were rewritten.
    pub files_indexed: usize,
    /// Session files opened for parsing, including a fork's parent read for its entry ids.
    pub parsed: ParseCount,
    /// The session files a running Frank may still be appending to. Search reads them directly per
    /// query instead of trusting indexed rows.
    pub live: Vec<PathBuf>,
    pub warnings: Vec<String>,
    /// True when the byte budget left session files for a later pass. The next catch-up of the same
    /// root, parts and database continues where this one stopped.
    pub deferred: bool,
    /// True when this walk recorded its snapshot and settled a file, so the next catch-up resumes where
    /// this one stopped. Any other walk would read the same files again, so a chain ends there.
    pub resumable: bool,
    /// Session files this walk could not index: a non-live file whose open or search index failed. Each
    /// one is settled, so a later walk does not retry it until its size or mtime changes.
    pub unindexed: usize,
}

/// Opens or creates the index at `path`. WAL and a busy timeout let two Frank processes write the
/// same file; `busy_timeout_ms` is how long a write waits for the other process's lock. A new
/// index is built beside the path under a temporary name and published only once both schemas are
/// in place, so a concurrent reader of `Location::open_read_only` never opens a schema-less file.
pub fn open(path: &Path, busy_timeout_ms: u64) -> anyhow::Result<Connection> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        private_store::private_dir(parent)?;
    }
    if !path
        .try_exists()
        .with_context(|| format!("checking {}", path.display()))?
    {
        publish_new_index(path, busy_timeout_ms)?;
    }
    private_store::private_sqlite(path)?;
    let conn = Connection::open(path)
        .with_context(|| format!("opening session index {}", path.display()))?;
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms.min(i32::MAX as u64)))?;
    // Setting `auto_vacuum` writes the database header and needs the write lock, so a reader that
    // opens an already-INCREMENTAL store must not issue it: every `frank usage` would queue behind a
    // running writer and, with this store's short timeout, be refused with `database is locked`.
    let vacuumed: i64 = conn.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
    if vacuumed != 2 {
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    }
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    metrics::schema::apply(&conn)?;
    session_search::schema::apply(&conn)?;
    Ok(conn)
}

/// Builds a complete index under a unique temporary sibling of `path` and publishes it at `path`
/// with a hard link. A reader that polls `path` never sees the file before both schemas exist; a
/// concurrent init that published first wins, and its file is used.
fn publish_new_index(path: &Path, busy_timeout_ms: u64) -> anyhow::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = with_suffix(path, &format!(".init-{}-{seq}", std::process::id()));
    for suffix in ["", "-wal", "-shm", "-journal"] {
        remove_if_present(&with_suffix(&temp, suffix))?;
    }
    let built = (|| -> anyhow::Result<()> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .with_context(|| format!("creating new session index {}", temp.display()))?;
        let conn = Connection::open(&temp)
            .with_context(|| format!("opening new session index {}", temp.display()))?;
        conn.busy_timeout(Duration::from_millis(busy_timeout_ms.min(i32::MAX as u64)))?;
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        metrics::schema::apply(&conn)?;
        session_search::schema::apply(&conn)?;
        Ok(())
    })();
    if let Err(error) = built {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = remove_if_present(&with_suffix(&temp, suffix));
        }
        return Err(error);
    }
    // The connection dropped as the closure returned, closing the last connection to the temp
    // file; remove any sidecar that outlived it so the published file stands alone.
    for suffix in ["-wal", "-shm", "-journal"] {
        remove_if_present(&with_suffix(&temp, suffix))?;
    }
    match fs::hard_link(&temp, path) {
        Ok(()) => remove_if_present(&temp),
        // Another process published a complete index first: discard this one and open theirs.
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            remove_if_present(&temp)
        }
        Err(error) => {
            let _ = remove_if_present(&temp);
            Err(error).with_context(|| format!("publishing {}", path.display()))
        }
    }
}

/// The file `conn` was opened on; `None` for an in-memory connection a writer cannot open.
pub fn record_path(conn: &Connection) -> Option<PathBuf> {
    conn.path()
        .filter(|path| !path.is_empty() && *path != ":memory:")
        .map(PathBuf::from)
}

/// How long the call index's writer waits for another connection's lock. sqlite refuses a write
/// while another connection holds the lock. The writer waits this long instead of failing the call,
/// because a call is already in the session journal and the catch-up re-derives it.
pub const WRITER_BUSY_TIMEOUT_MS: u64 = 35_000;

const WAL_DRAIN_INTERVAL_SECS: u64 = 1;

/// Returns the write-ahead log to zero bytes once a batch has committed.
///
/// sqlite's automatic checkpoint moves a page from the log into the database but never shrinks the
/// `-wal` file, and a checkpoint gives up on any frame a reader still holds instead of waiting, so a
/// busy store keeps its log at the high-water mark of its longest batch. PASSIVE never blocks. Its
/// busy column is 0 even when frames remain, so TRUNCATE runs only once the log and the checkpointed
/// count agree, meaning every frame has moved.
pub(crate) fn drain_wal(conn: &Connection) {
    let drained = conn
        .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
            Ok(row.get::<_, i64>(0)? == 0 && row.get::<_, i64>(1)? == row.get::<_, i64>(2)?)
        })
        .unwrap_or(false);
    if drained {
        // TRUNCATE waits out the busy timeout for a reader that started after PASSIVE, holding the
        // write lock all that time, so it runs with no wait; a later drain tries again.
        let timeout = conn.query_row("PRAGMA busy_timeout", [], |row| row.get::<_, u32>(0));
        if let Ok(timeout) = timeout
            && conn.busy_timeout(Duration::ZERO).is_ok()
        {
            let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
            let _ = conn.busy_timeout(Duration::from_millis(u64::from(timeout)));
        }
    }
}

/// Moves a committed batch's pages from the write-ahead log into the database without ever
/// taking a lock that can block: PASSIVE skips a frame a reader still holds and fails instead of
/// waiting, so a reader's own catch-up can run it and leave the log ready for the writer's reset.
fn move_wal(conn: &Connection) {
    let _ = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()));
}

/// The byte budget that never stops a catch-up: every session file in one pass.
pub const UNBOUNDED: u64 = u64::MAX;

/// One write for the call index's writer thread; `CallEntry` is boxed as the large variant.
/// A call that cannot be written is dropped: the journal keeps the only copy a rebuild reads.
pub enum Job {
    Call {
        session_id: String,
        lane: Option<String>,
        role: Option<String>,
        /// The peer machine that made a relayed call; `None` for a call this machine made.
        machine: Option<String>,
        entry: Box<CallEntry>,
        /// A write that takes longer than this, retries included, is logged with its session.
        slow_index_call_ms: u64,
    },
    Quota {
        account_key: String,
        provider: String,
        windows: Vec<QuotaWindow>,
        observed_at_ms: i64,
    },
    Balance {
        account_key: String,
        provider: String,
        remaining: f64,
        unit: String,
        observed_at_ms: i64,
    },
    /// One catch-up step of the index over `root`, reading at most `budget_bytes` of session files. A
    /// step that stops at its budget queues the next one behind the jobs already waiting, so the
    /// writer serves calls between steps. `state` is the database's, shared with the requests.
    CatchUp {
        root: PathBuf,
        parts: Parts,
        budget_bytes: u64,
        state: Arc<CatchUpState>,
    },
    /// One reading of the day's model spend on the writer's connection: a catch-up pass over `root`
    /// at `budget_bytes`, then the day's rollup, stored for the gate's warm reads. The reply, when
    /// there is one, gets the reading; a background refresh sends none.
    DaySpend {
        root: PathBuf,
        parts: Parts,
        budget_bytes: u64,
        reply: Option<Sender<anyhow::Result<i64>>>,
    },
    EnsureWideIndex { state: Arc<CatchUpState> },
    Flush { reply: Sender<()> },
}

/// What a database's writer knows of its catch-up: behind/failed state, retried after
/// `sessionSearch.retrySecs`; `record_catch_up` clears a failure at once.
pub struct CatchUpState {
    /// A catch-up chain is queued or running; a request starts one only when this is clear.
    chain: AtomicBool,
    behind: AtomicBool,
    failed: AtomicBool,
    /// The wall-clock ms of the last failed step, 0 when none.
    failed_at_ms: AtomicI64,
    /// The last finished step's `CatchUp.unindexed`.
    unindexed: AtomicUsize,
    wide_queued: AtomicBool,
}

impl CatchUpState {
    fn new() -> Self {
        Self {
            chain: AtomicBool::new(false),
            behind: AtomicBool::new(true),
            failed: AtomicBool::new(false),
            failed_at_ms: AtomicI64::new(0),
            unindexed: AtomicUsize::new(0),
            wide_queued: AtomicBool::new(false),
        }
    }
}

type Writers = Vec<(PathBuf, Sender<Job>, Arc<CatchUpState>)>;

static WRITERS: OnceLock<Mutex<Writers>> = OnceLock::new();

/// The day's model spend one index database's writer keeps warm, so a request reads memory instead
/// of walking the session index. `at` is when the reading was taken; `refreshing` marks a
/// background refresh queued, so concurrent stale requests queue one refresh, not one each.
/// `complete` is false for a reading whose catch-up was short or skipped, so `nano` may count less
/// than the day's spend.
#[derive(Clone, Copy)]
struct DaySpend {
    day: chrono::NaiveDate,
    nano: i64,
    at: Instant,
    refreshing: bool,
    complete: bool,
}

/// The longest a partial reading is used, so requests do not each queue a catch-up on the writer.
const PARTIAL_DAY_SPEND_AGE: Duration = Duration::from_secs(5);

/// What a gate reads of `path`'s warm day spend. `Fresh` is a reading of the day taken within the
/// gate's `spend.refreshSecs`, used as it is. `Stale` is an older reading, still used while a
/// background refresh runs. `Miss` is no usable reading of the day, which the caller reads before
/// its request goes out. A partial reading is `Fresh` for at most `PARTIAL_DAY_SPEND_AGE` and then
/// `Miss`, never `Stale`.
pub enum DaySpendHit {
    Fresh(i64),
    Stale(i64),
    Miss,
}

/// The warm day spend of every database a writer thread serves, keyed by its path.
static DAY_SPEND: OnceLock<Mutex<HashMap<PathBuf, DaySpend>>> = OnceLock::new();

fn day_spend() -> &'static Mutex<HashMap<PathBuf, DaySpend>> {
    DAY_SPEND.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The UTC day `now_ms` falls in.
fn utc_day(now_ms: i64) -> chrono::NaiveDate {
    chrono::DateTime::from_timestamp_millis(now_ms)
        .map(|at| at.date_naive())
        .unwrap_or_default()
}

/// The UTC midnight that started `now_ms`'s day, in milliseconds.
fn utc_midnight_ms(now_ms: i64) -> i64 {
    utc_day(now_ms)
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis()
}

/// The day's spend the writer stored for `path`: `Fresh` within `max_age` of its reading, `Stale`
/// past it, and `Miss` when there is no reading of the day `now_ms` falls in. A partial reading is
/// `Fresh` within the shorter of `max_age` and `PARTIAL_DAY_SPEND_AGE`, and `Miss` past that.
pub fn day_spend_hit(path: &Path, now_ms: i64, max_age: Duration) -> DaySpendHit {
    let day = utc_day(now_ms);
    let spend = day_spend()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(path)
        .copied();
    match spend {
        Some(spend) if spend.day == day => {
            let fresh_for = if spend.complete {
                max_age
            } else {
                max_age.min(PARTIAL_DAY_SPEND_AGE)
            };
            if spend.at.elapsed() <= fresh_for {
                DaySpendHit::Fresh(spend.nano)
            } else if spend.complete {
                DaySpendHit::Stale(spend.nano)
            } else {
                DaySpendHit::Miss
            }
        }
        _ => DaySpendHit::Miss,
    }
}

/// Stores a reading of `path`'s day spend, replacing what the writer had, except that a partial
/// reading leaves a complete one of the same day in place and only ends its refresh.
fn store_day_spend(path: &Path, day: chrono::NaiveDate, nano: i64, complete: bool) {
    let mut spends = day_spend()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if !complete
        && let Some(spend) = spends.get_mut(path)
        && spend.day == day
        && spend.complete
    {
        spend.refreshing = false;
        return;
    }
    spends.insert(
        path.to_path_buf(),
        DaySpend {
            day,
            nano,
            at: Instant::now(),
            refreshing: false,
            complete,
        },
    );
}

/// Unmarks `path`'s refresh as queued after the refresh failed, so a later stale reading tries
/// again instead of the count staying unreconciled for the rest of the day.
fn unmark_day_spend_refresh(path: &Path) {
    if let Some(spend) = day_spend()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get_mut(path)
    {
        spend.refreshing = false;
    }
}

/// Re-reads `path`'s warm day spend after one call was written. The call's row may already be in the
/// total: a catch-up step or a day-spend reading ingests the journal entry before this job runs, so
/// adding the call's cost here would count it twice. The writer decides which row a copied call keeps,
/// so this re-read is the total either way. A call from before today changes no total. A day with no
/// warm reading is read by the gate when it needs one.
fn refresh_day_spend_after_call(
    conn: &Connection,
    path: &Path,
    entry: &CallEntry,
    now_ms: i64,
) -> anyhow::Result<()> {
    let ts_ms = i64::try_from(frank_session::session::store::millis_from_iso8601(
        &entry.timestamp,
    ))
    .unwrap_or(0);
    if ts_ms < utc_midnight_ms(now_ms) {
        return Ok(());
    }
    let day = utc_day(now_ms);
    let warm_today = day_spend()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(path)
        .is_some_and(|spend| spend.day == day);
    if !warm_today {
        return Ok(());
    }
    let nano = read_day_spend(conn, now_ms)?;
    // Only the total changes. The reading keeps its age, so the gate's refresh still runs every
    // `spend.refreshSecs` and ingests the journal entries no sink indexed.
    if let Some(spend) = day_spend()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get_mut(path)
        && spend.day == day
    {
        spend.nano = nano;
    }
    Ok(())
}

/// Replaces `path`'s warm day spend with a fresh read after a catch-up step wrote rows. The read is
/// the index's own total, so a call already in it is never counted twice.
fn fold_day_spend(conn: &Connection, path: &Path, now_ms: i64) -> anyhow::Result<()> {
    let nano = read_day_spend(conn, now_ms)?;
    store_day_spend(path, utc_day(now_ms), nano, true);
    Ok(())
}

/// Reads the day's spend since UTC midnight through `conn`, which the writer thread owns, so the
/// reading cannot interleave with the calls the writer adds.
fn read_day_spend(conn: &Connection, now_ms: i64) -> anyhow::Result<i64> {
    crate::metrics::plan_value::ensure_day_spend(conn)?;
    crate::metrics::plan_value::day_cost_nano(conn, utc_midnight_ms(now_ms))
}

/// Queues a background refresh of `path`'s day spend on its writer thread: one catch-up pass and a
/// fresh rollup read, which is the other place calls another process wrote enter the count. Fire
/// and forget: the request that queued the refresh compares the cap on the reading it has, which
/// is at most `spend.refreshSecs` behind the index.
pub fn refresh_day_spend(location: &Location, root: &Path, parts: Parts, backfill_bytes: u64) {
    let Ok(path) = location.path() else {
        return;
    };
    {
        let mut spends = day_spend()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match spends.get_mut(&path) {
            Some(spend) if spend.refreshing => return,
            Some(spend) => spend.refreshing = true,
            None => return,
        }
    }
    let job = Job::DaySpend {
        root: root.to_path_buf(),
        parts,
        budget_bytes: backfill_bytes,
        reply: None,
    };
    if writer(&path).send(job).is_err() {
        unmark_day_spend_refresh(&path);
    }
}

/// Serializes the cold reads of the day's spend; see `day_spend_today`.
static DAY_SPEND_READ: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn day_spend_read() -> &'static tokio::sync::Mutex<()> {
    DAY_SPEND_READ.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Reads the day's spend since UTC midnight on `path`'s writer thread, bringing the index up to
/// date first, and waits for the reading. The gate calls this when it has no reading of the day,
/// so its cap compare never goes out on an unread day; running on the writer thread keeps the
/// reading consistent with the calls the writer adds while it runs. The wait is on tokio's blocking
/// pool, so the daemon's LocalSet serves its other tasks meanwhile. One cold read runs at a time: a
/// request that waited behind another takes the reading that one stored, while `day_spend_hit` calls
/// it fresh (a partial one for at most `PARTIAL_DAY_SPEND_AGE`), so a burst of first requests walks
/// the index once.
pub async fn day_spend_today(
    location: &Location,
    root: &Path,
    parts: Parts,
    backfill_bytes: u64,
    max_age: Duration,
) -> anyhow::Result<i64> {
    let path = location.path()?;
    let _turn = day_spend_read().lock().await;
    if let DaySpendHit::Fresh(spend_nano) =
        day_spend_hit(&path, chrono::Utc::now().timestamp_millis(), max_age)
    {
        return Ok(spend_nano);
    }
    let (reply, received) = mpsc::channel();
    let job = Job::DaySpend {
        root: root.to_path_buf(),
        parts,
        budget_bytes: backfill_bytes,
        reply: Some(reply),
    };
    writer(&path)
        .send(job)
        .map_err(|_| anyhow::anyhow!("the index writer for {} is gone", path.display()))?;
    tokio::task::spawn_blocking(move || received.recv())
        .await
        .map_err(|error| anyhow::anyhow!("the wait for the day spend reading failed: {error}"))?
        .map_err(|_| {
            anyhow::anyhow!(
                "the index writer for {} dropped the day spend reading",
                path.display()
            )
        })?
}

impl Job {
    /// The noun the writer's failure line names.
    fn kind(&self) -> &'static str {
        match self {
            Job::Call { .. } => "call",
            Job::Quota { .. } => "quota reading",
            Job::Balance { .. } => "balance reading",
            Job::CatchUp { .. } => "catch-up step",
            Job::DaySpend { .. } => "day spend reading",
            Job::EnsureWideIndex { .. } => "wide index build",
            Job::Flush { .. } => "flush",
        }
    }
}

mod sessions_writer; pub use sessions_writer::{AppendedEntry, SessionsSender, flush_sessions_writers, sessions_writer};

pub fn writer(path: &Path) -> Sender<Job> {
    writer_entry(path).0
}

/// The writer of `path` with its catch-up state; see `writer`.
fn writer_entry(path: &Path) -> (Sender<Job>, Arc<CatchUpState>) {
    let mut writers = WRITERS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some((_, sender, state)) = writers.iter().find(|(known, _, _)| known == path) {
        return (sender.clone(), Arc::clone(state));
    }
    let state = Arc::new(CatchUpState::new());
    let (sender, receiver) = mpsc::channel();
    // The writer requeues a catch-up step that stopped at its budget, behind the jobs already queued.
    let requeue = sender.clone();
    let owned = path.to_path_buf();
    // A writer thread that cannot start degrades to dropping the write, which every send site
    // already ignores, instead of panicking the session or the poll that asked for it.
    if thread::Builder::new()
        .name("frank-index-writer".to_owned())
        .spawn(move || run_writer(&owned, receiver, requeue))
        .is_ok()
    {
        writers.push((path.to_path_buf(), sender.clone(), Arc::clone(&state)));
    }
    (sender, state)
}

/// The device and inode of a file: the identity of what a connection was opened on.
pub type FileId = (u64, u64);

/// The writer's connection and the identity of the file it was opened on.
type Held = (Connection, Option<FileId>);

fn file_id(path: &Path) -> Option<FileId> {
    fs::metadata(path).ok().map(|meta| (meta.dev(), meta.ino()))
}

/// Whether a connection opened on the file with identity `opened` is no longer on the file under
/// `path`. A connection opened before the file existed has no identity, so it is stale: the open
/// created the file, and the next job reopens on it.
fn is_stale(opened: Option<FileId>, path: &Path) -> bool {
    opened.is_none() || opened != file_id(path)
}

fn run_writer(path: &Path, receiver: Receiver<Job>, requeue: Sender<Job>) {
    // The connection, with the identity of the file it was opened on.
    let mut held: Option<Held> = None;
    // Connections to files that are no longer under the path; see `write_job`.
    let mut retired: Vec<Connection> = Vec::new();
    let mut last_drain: Option<Instant> = None;
    loop {
        let mut first = match receiver.recv() {
            Ok(job) => job,
            Err(_) => return,
        };
        loop {
            let mut batch = vec![first];
            while let Ok(job) = receiver.try_recv() {
                batch.push(job);
            }
            for job in &batch {
                // A panicked job is logged and the writer goes on; a panicked catch-up ends its chain.
                let written = panic::catch_unwind(AssertUnwindSafe(|| {
                    write_one(&mut held, &mut retired, path, job)
                }));
                match written {
                    Ok(Some(next)) => {
                        let _ = requeue.send(next);
                    }
                    Ok(None) => {}
                    Err(_) => {
                        eprintln!(
                            "frank: index writer: a {} panicked; the writer goes on with the next job",
                            job.kind()
                        );
                        job_failed(
                            job,
                            path,
                            anyhow::anyhow!(
                                "the day spend reading panicked; the index writer went on with the next job"
                            ),
                        );
                    }
                }
            }
            // With automatic checkpointing off on this connection, the explicit drain is what moves
            // committed frames into the database. While work is queued, keep the rate limit; when the
            // queue is empty the writer is about to block in recv(), so drain before going to sleep.
            let next = receiver.try_recv();
            if let Some((conn, _)) = held.as_ref() {
                let now = Instant::now();
                let due = last_drain.is_none()
                    || last_drain.is_some_and(|last| {
                        now.duration_since(last) >= Duration::from_secs(WAL_DRAIN_INTERVAL_SECS)
                    });
                if due || next.is_err() {
                    drain_wal(conn);
                    last_drain = Some(now);
                }
            }
            match next {
                Ok(job) => first = job,
                Err(_) => break,
            }
        }
    }
}

/// Marks a job as failed; each variant's recovery is its own note below.
fn job_failed(job: &Job, path: &Path, error: anyhow::Error) {
    if let Job::CatchUp { state, .. } = job {
        state.behind.store(true, Ordering::Release);
        state.failed.store(true, Ordering::Release);
        state.failed_at_ms.store(
            i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX),
            Ordering::Release,
        );
        state.chain.store(false, Ordering::Release);
    }
    // A blocked day-spend waiter gets its error; a background refresh sends none, so it is
    // unmarked here or no later request queues one for the rest of the day.
    if let Job::DaySpend { reply, .. } = job {
        if let Some(reply) = reply {
            let _ = reply.send(Err(error));
        }
        unmark_day_spend_refresh(path);
    }
    if let Job::EnsureWideIndex { state } = job {
        state.wide_queued.store(false, Ordering::Release);
    }
    if let Job::Flush { reply } = job {
        let _ = reply.send(());
    }
}

/// Writes one job; a failed attempt drops its connection (see `write_job`) and the job is retried
/// once. A call whose second attempt fails is dropped: the journal holds the only copy a rebuild
/// needs. A call slower than its threshold is logged, retries included. Returns the catch-up step
/// that follows this one, when this one stopped at its byte budget.
fn write_one(
    held: &mut Option<Held>,
    retired: &mut Vec<Connection>,
    path: &Path,
    job: &Job,
) -> Option<Job> {
    let started = Instant::now();
    // A rebuild in another process renames the index aside and installs a new one under the same
    // path. A connection to the renamed file keeps accepting writes, so it is retired as soon as the
    // path names another file. This is checked before every job, so a rebuild during a batch stops
    // the batch's later writes too.
    if held
        .as_ref()
        .is_some_and(|(_, opened)| is_stale(*opened, path))
    {
        retired.extend(held.take().map(|(conn, _)| conn));
    }
    let next = match write_job(held, retired, path, job) {
        Ok(next) => Ok(next),
        Err(_) => write_job(held, retired, path, job),
    }
    .unwrap_or_else(|error| {
        eprintln!("frank: could not index one {}: {error:#}", job.kind());
        job_failed(job, path, error);
        None
    });
    if let Job::Call {
        session_id,
        slow_index_call_ms,
        ..
    } = job
    {
        let elapsed = started.elapsed().as_millis();
        if elapsed > u128::from(*slow_index_call_ms) {
            eprintln!("frank: slow index call ms={elapsed} session={session_id}");
        }
    }
    next
}

/// Writes one job through the writer's connection, opening it when there is none. The connection is
/// put back only when the job succeeded. A failed job's connection is closed when the path still
/// names its file, and retired otherwise: closing the last connection to a WAL database deletes its
/// `-wal` by name, and after a rebuild that name belongs to the rebuilt file. The identity is taken
/// before the open, so a rename during the open is seen at the next job.
fn write_job(
    held: &mut Option<Held>,
    retired: &mut Vec<Connection>,
    path: &Path,
    job: &Job,
) -> anyhow::Result<Option<Job>> {
    let (conn, opened) = match held.take() {
        Some(held) => held,
        None => {
            let opened = file_id(path);
            let conn = open(path, WRITER_BUSY_TIMEOUT_MS)?;
            // SQLite's automatic checkpoint copies every pending WAL frame into the database inside
            // whichever commit crosses the page threshold. After a reader has held the log back that
            // is a long write inside one call's write, which the writer's timer counts. The writer
            // drains the WAL itself after each batch (`drain_wal`), outside the jobs.
            conn.pragma_update(None, "wal_autocheckpoint", 0)?;
            (conn, opened)
        }
    };
    // A panic that unwound through `conn` would drop the last connection to a WAL database by name
    // without the stale-file rule, so the panic becomes this attempt's error.
    let result = panic::catch_unwind(AssertUnwindSafe(|| write_rows(&conn, path, job)))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("the write panicked")));
    match result {
        Ok(next) => {
            *held = Some((conn, opened));
            Ok(next)
        }
        Err(error) => {
            if is_stale(opened, path) {
                retired.push(conn);
            }
            Err(error)
        }
    }
}

/// Writes one job's rows through `conn`.
fn write_rows(conn: &Connection, path: &Path, job: &Job) -> anyhow::Result<Option<Job>> {
    crate::metrics::rollup::ensure_generation(conn)?;
    match job {
        Job::CatchUp {
            root,
            parts,
            budget_bytes,
            state,
        } => {
            let now_ms = chrono::Utc::now().timestamp_millis();
            let (next, complete) = catch_up_step(conn, root, *parts, *budget_bytes, state)?;
            if complete {
                if let Err(error) = fold_day_spend(conn, path, now_ms) {
                    eprintln!("frank: daily spend: fold after catch-up failed: {error:#}");
                }
            } else {
                unmark_day_spend_refresh(path);
            }
            return Ok(next);
        }
        Job::DaySpend {
            root,
            parts,
            budget_bytes,
            reply,
        } => {
            let now_ms = chrono::Utc::now().timestamp_millis();
            let result = (|| -> anyhow::Result<(i64, bool)> {
                // A lock on the metrics index gives a short reading of the rows already indexed:
                // caching it as partial for `PARTIAL_DAY_SPEND_AGE` means a later request reads
                // again once the lock clears, rather than each request queueing a catch-up or
                // refusing every request while another process writes. Any other
                // catch-up failure still fails the reading, so the gate refuses saying the spend
                // could not be read, never that the cap was reached. A catch-up that returns a lock
                // warning, unindexed files, or a deferred backlog also reads short by those files,
                // so that reading is likewise returned and cached only as partial.
                let complete = match catch_up(conn, root, *parts, now_ms, *budget_bytes) {
                    Ok(caught_up) => {
                        let complete = catch_up_complete(&caught_up);
                        for warning in caught_up.warnings {
                            eprintln!("frank: daily spend: skipping {warning}");
                        }
                        complete
                    }
                    Err(error)
                        if crate::session_archive::LostCause::of_error(&error)
                            == Some(crate::session_archive::LostCause::DatabaseLock) =>
                    {
                        eprintln!(
                            "frank: daily spend: another process holds the metrics index's write lock, so the catch-up was skipped and this reading counts only the rows already indexed; it is cached only briefly, as partial: {error:#}"
                        );
                        false
                    }
                    Err(error) => {
                        return Err(
                            error.context("the catch-up before the daily spend reading failed")
                        );
                    }
                };
                Ok((read_day_spend(conn, now_ms)?, complete))
            })();
            match &result {
                Ok((nano, complete)) => store_day_spend(path, utc_day(now_ms), *nano, *complete),
                Err(_) => unmark_day_spend_refresh(path),
            }
            if let Some(reply) = reply {
                let _ = reply.send(result.map(|(nano, _)| nano));
            }
        }
        Job::EnsureWideIndex { .. } => metrics::schema::ensure_wide_index(conn)?,
        Job::Flush { reply } => {
            // The caller waits for this reply before exiting; checkpoint first so committed frames
            // are not left for a later connection.
            drain_wal(conn);
            let _ = reply.send(());
            return Ok(None);
        }
        Job::Call {
            session_id,
            lane,
            role,
            machine,
            entry,
            slow_index_call_ms: _,
        } => {
            crate::metrics::ingest::record_call_from(
                conn,
                session_id,
                lane.as_deref(),
                role.as_deref(),
                machine.as_deref(),
                entry,
            )?;
            let now_ms = chrono::Utc::now().timestamp_millis();
            if let Err(error) = refresh_day_spend_after_call(conn, path, entry, now_ms) {
                eprintln!("frank: daily spend: re-read after the call failed: {error:#}");
            }
        }
        Job::Quota {
            account_key,
            provider,
            windows,
            observed_at_ms,
        } => crate::metrics::quota::write_windows(
            conn,
            account_key,
            provider,
            windows,
            *observed_at_ms,
        )?,
        Job::Balance {
            account_key,
            provider,
            remaining,
            unit,
            observed_at_ms,
        } => crate::metrics::quota::write_balance(
            conn,
            account_key,
            provider,
            *remaining,
            unit,
            *observed_at_ms,
        )?,
    }
    Ok(None)
}

/// Whether a catch-up walked everything it needed to: nothing left unindexed or deferred, and no
/// database-lock warning. Only a complete step's day-spend total is cached as complete.
fn catch_up_complete(caught: &CatchUp) -> bool {
    caught.unindexed == 0
        && !caught.deferred
        && !caught.warnings.iter().any(|warning| {
            crate::session_archive::LostCause::of_text(warning)
                == Some(crate::session_archive::LostCause::DatabaseLock)
        })
}

/// One catch-up step on the writer's connection. It returns the step that follows when this one
/// stopped at its byte budget, whether the step was complete, and logs the walk's warnings, which
/// no caller of the step reads.
fn catch_up_step(
    conn: &Connection,
    root: &Path,
    parts: Parts,
    budget_bytes: u64,
    state: &Arc<CatchUpState>,
) -> anyhow::Result<(Option<Job>, bool)> {
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let caught = catch_up(conn, root, parts, now_ms, budget_bytes)?;
    let complete = catch_up_complete(&caught);
    if let Some(first) = caught.warnings.first() {
        eprintln!(
            "frank: index catch-up: {} warning(s), first: {first}",
            caught.warnings.len()
        );
    }
    eprintln!(
        "frank: index catch-up step: files_scanned={} deferred={} parsed_files={} parsed_bytes={}",
        caught.files_scanned, caught.deferred, caught.parsed.files, caught.parsed.bytes
    );
    state.behind.store(caught.deferred, Ordering::Release);
    state.failed.store(false, Ordering::Release);
    state.unindexed.store(caught.unindexed, Ordering::Release);
    let next = (caught.deferred && caught.resumable).then(|| Job::CatchUp {
        root: root.to_path_buf(),
        parts,
        budget_bytes,
        state: Arc::clone(state),
    });
    if next.is_none() {
        state.chain.store(false, Ordering::Release);
    }
    Ok((next, complete))
}

/// Whether `error` says the index file is damaged: sqlite reports a corrupt image or a file that is
/// not a database. An I/O failure is not damage, because a read that failed says nothing about the
/// bytes on disk.
pub fn is_damaged(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(failure, _))
                if matches!(
                    failure.code,
                    rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
                )
        )
    })
}

/// The sqlite extended result code of the first sqlite failure in `error`'s chain, if any.
pub fn sqlite_code(error: &anyhow::Error) -> Option<i32> {
    error
        .chain()
        .find_map(|cause| match cause.downcast_ref::<rusqlite::Error>() {
            Some(rusqlite::Error::SqliteFailure(failure, _)) => Some(failure.extended_code),
            _ => None,
        })
}

/// The damage `path` shows under `PRAGMA quick_check`: `None` when it passes, the cause when it
/// fails the way damage does. A check that fails for a reason other than damage is an error, so the
/// file is not moved.
fn damage(path: &Path) -> anyhow::Result<Option<anyhow::Error>> {
    let checked = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .and_then(|conn| conn.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0)));
    match checked {
        Ok(verdict) if verdict == "ok" => Ok(None),
        Ok(verdict) => Ok(Some(anyhow::anyhow!(
            "PRAGMA quick_check reports {verdict}"
        ))),
        Err(error) => {
            let error = anyhow::Error::from(error);
            if is_damaged(&error) {
                Ok(Some(error))
            } else {
                Err(error.context(format!(
                    "PRAGMA quick_check on {} failed, so it is not moved",
                    path.display()
                )))
            }
        }
    }
}

/// The prune cutoff stored in a damaged index, or 0 when the file cannot be read. A rebuilt
/// index is a new file, so without this copy `prune` would write the deleted days back.
fn retention_cutoff(path: &Path) -> i64 {
    let Ok(conn) = Connection::open(path) else {
        return 0;
    };
    conn.query_row("SELECT cutoff_ms FROM retention WHERE id = 1", [], |row| {
        row.get(0)
    })
    .unwrap_or(0)
}

/// `path` with `suffix` appended to its file name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn remove_if_present(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// The rest of a damaged copy's name after the database's name: a rebuild's `.corrupt-<ms>` copy, or the copy a
/// failed carry keeps as `.carry-failed-<ms>` (the quarantine sweep does not remove that one).
fn is_damaged_copy_suffix(rest: &str) -> bool {
    rest.starts_with(".corrupt-") || rest.starts_with(".carry-failed-")
}

/// Removes the `<name>.corrupt-<ms>` copies a rebuild leaves beside the index `db`. Returns the
/// files removed and the bytes they held.
pub fn remove_quarantine_copies(db: &Path) -> anyhow::Result<(usize, u64)> {
    let Some(dir) = db.parent() else {
        return Ok((0, 0));
    };
    let Some(name) = db.file_name() else {
        return Ok((0, 0));
    };
    let prefix = format!("{}.corrupt-", name.to_string_lossy());
    let mut files = 0;
    let mut bytes = 0;
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        // A concurrent sweep can unlink an entry, so both the size read and the unlink tolerate NotFound
        // and only a real unlink is counted.
        let len = match entry.metadata() {
            Ok(meta) => meta.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        match fs::remove_file(&path) {
            Ok(()) => {
                bytes += len;
                files += 1;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("removing {}", path.display()));
            }
        }
    }
    Ok((files, bytes))
}

/// The tables live polls write. The session files do not hold their rows, so a rebuild loses them unless
/// they are carried over.
const LIVE_TABLES: [&str; 3] = [
    "account_quota_windows",
    "account_quota_snapshots",
    "account_balance_readings",
];

/// The column names of `table` in `schema` (`main` or `damaged`).
fn table_columns(conn: &Connection, schema: &str, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA {schema}.table_info({table})"))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names)
}

/// Copies the rows of one live table from the damaged file into `tx`'s main schema, over the columns
/// both files have. Returns the rows copied.
fn carry_table(tx: &Connection, table: &str) -> anyhow::Result<u64> {
    let fresh_cols = table_columns(tx, "main", table)?;
    let damaged_cols = table_columns(tx, "damaged", table)?;
    let cols: Vec<String> = fresh_cols
        .into_iter()
        .filter(|col| damaged_cols.contains(col))
        .collect();
    if cols.is_empty() {
        anyhow::bail!("no table {table} with columns in both files");
    }
    let list = cols.join(", ");
    let copied = tx.execute(
        &format!("INSERT INTO main.{table} ({list}) SELECT {list} FROM damaged.{table}"),
        [],
    )?;
    Ok(u64::try_from(copied)?)
}

/// Copies the live rows of the damaged index `damaged` into the rebuilt index `fresh`, in one
/// transaction, so a failure leaves `fresh` with no partial copy. The damaged file is attached for the
/// copy only. Returns the rows copied.
fn carry_live_rows(fresh: &Connection, damaged: &Path) -> anyhow::Result<u64> {
    let damaged_str = damaged
        .to_str()
        .with_context(|| format!("{} is not UTF-8", damaged.display()))?;
    fresh
        .execute("ATTACH DATABASE ?1 AS damaged", [damaged_str])
        .with_context(|| format!("attaching {}", damaged.display()))?;
    let copied = (|| -> anyhow::Result<u64> {
        let tx = fresh.unchecked_transaction()?;
        let mut rows = 0;
        for table in LIVE_TABLES {
            rows += carry_table(&tx, table)
                .with_context(|| format!("carrying {table} from {}", damaged.display()))?;
        }
        tx.commit()?;
        Ok(rows)
    })();
    let detached = fresh.execute_batch("DETACH DATABASE damaged");
    let rows = copied?;
    detached.with_context(|| format!("detaching {}", damaged.display()))?;
    Ok(rows)
}

/// Replaces a damaged index with one rebuilt from the session files. It runs only from
/// `frank usage --rebuild`, refuses a file that passes `PRAGMA quick_check`, and prints its start
/// line before it rebuilds. The new index is built beside the old one and renamed over it only when
/// the walk finished, so a rebuild that fails (the disk is still full) leaves the old file where it
/// was and the next call tries again. The damaged file and its `-wal` and `-shm` are moved to
/// `<name>.corrupt-<ms>`. Their `quota` and `balance` rows are carried into the rebuilt file first, and the copies are
/// removed once the rebuilt file is installed and that carry succeeded. If the carry fails, the copy is kept and the
/// returned line names it; that copy is `<name>.carry-failed-<ms>`, which the quarantine sweep does not remove.
/// Returns the line to tell the user.
pub fn replace_damaged(
    path: &Path,
    root: &Path,
    parts: Parts,
    busy_timeout_ms: u64,
) -> anyhow::Result<String> {
    let Some(cause) = damage(path)? else {
        anyhow::bail!(
            "the call index {} passes PRAGMA quick_check, so it is not moved",
            path.display()
        );
    };
    let code = sqlite_code(&cause).map_or_else(
        || "no sqlite code".to_owned(),
        |code| format!("sqlite code {code}"),
    );
    let files: usize = session::session_dirs(root)?
        .iter()
        .map(|dir| crate::session_search::session_files(dir).len())
        .sum();
    eprintln!(
        "frank: rebuilding the call index {} after {cause:#} ({code}) from {} ({files} session files)",
        path.display(),
        root.display(),
    );
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        });
    let fresh = with_suffix(path, ".rebuilding");
    for suffix in ["", "-wal", "-shm"] {
        remove_if_present(&with_suffix(&fresh, suffix))?;
    }
    clear_generation();
    let cutoff = retention_cutoff(path);
    let (report, carried): (_, anyhow::Result<u64>) = {
        let conn = open(&fresh, busy_timeout_ms)?;
        if cutoff > 0 {
            conn.execute(
                "INSERT INTO retention (id, cutoff_ms) VALUES (1, ?1)",
                rusqlite::params![cutoff],
            )
            .with_context(|| "keeping the prune cutoff in the rebuilt index")?;
        }
        let report = catch_up(&conn, root, parts, now_ms, UNBOUNDED)?;
        // The damaged file is still at `path` here. A failed carry does not stop the rebuild: the
        // damaged copy is then kept and not removed.
        let carried = carry_live_rows(&conn, path);
        (report, carried)
    };
    // A failed carry keeps the copy under a name the quarantine sweep does not match: it holds the only copy of
    // the live rows, so the daemon's next archive pass must not delete it.
    let kept = match &carried {
        Ok(_) => with_suffix(path, &format!(".corrupt-{now_ms}")),
        Err(_) => with_suffix(path, &format!(".carry-failed-{now_ms}")),
    };
    for suffix in ["", "-wal", "-shm"] {
        let from = with_suffix(path, suffix);
        if from.exists() {
            fs::rename(&from, with_suffix(&kept, suffix))
                .with_context(|| format!("moving {} aside", from.display()))?;
        }
    }
    fs::rename(&fresh, path).with_context(|| format!("installing {}", path.display()))?;
    // A writer that opened the path between the two renames left a `-wal` and `-shm` for the empty
    // file it created there. They would pair with the rebuilt file, so they go.
    for suffix in ["-wal", "-shm"] {
        remove_if_present(&with_suffix(path, suffix))?;
    }
    let mut message = format!(
        "the call index {} was damaged; rebuilt it from {} session files ({} calls)",
        path.display(),
        report.sessions_ingested,
        report.calls_written
    );
    match &carried {
        Ok(rows) => {
            message.push_str(&format!(", carried {rows} live quota and balance rows"));
            match remove_quarantine_copies(path) {
                Ok((files, bytes)) => {
                    if files > 0 {
                        message.push_str(&format!(
                            ", removed quarantine copies: {files} ({bytes} bytes)"
                        ));
                    }
                }
                Err(error) => message.push_str(&format!(
                    ", but removing the quarantine copies failed: {error:#}"
                )),
            }
        }
        Err(error) => message.push_str(&format!(
            ", kept {} because its live quota and balance rows could not be carried: {error:#}",
            kept.display()
        )),
    }
    Ok(message)
}

/// Asks the writer thread of the index `conn` was opened on to catch `root` up in steps of at most
/// `budget_bytes`, and returns at once. The caller reads the index as it stands; the writer goes on
/// until the walk is whole. Returns whether the index is still behind: the writer's last step left
/// session files for a later pass. The first request starts the chain and reads behind; its reply
/// reads the chain's result. A failed step starts a chain again once `retry_secs` has passed since the
/// failure; `record_catch_up` clears the failure at once. A connection with no file
/// has no writer, so nothing is queued and nothing is reported behind.
///
/// At most one chain runs per index file: a request while one is queued or running queues nothing,
/// since that chain walks the same tree. The daemon reads one sessions root, so the first chain's root
/// serves every request.
///
/// A chain walks the whole tree, so a request starts one only when the index is not known to be whole:
/// the index is behind and either has not failed or its failure is at least `retry_secs` old. The
/// live window read covers the files in use. Returns what the steps have left, as the writer last recorded it.
pub fn request_catch_up(
    conn: &Connection,
    root: &Path,
    parts: Parts,
    budget_bytes: u64,
    retry_secs: u64,
) -> CatchUpStatus {
    let Some(path) = record_path(conn) else {
        return CatchUpStatus::default();
    };
    let (sender, state) = writer_entry(&path);
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let retry_ms = i64::try_from(retry_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
    // A clock stepped back past the failure would read the wait as negative and hold the retry until it
    // caught up, so a failure time ahead of the clock counts as elapsed.
    let failed_at_ms = state.failed_at_ms.load(Ordering::Acquire);
    let failed_long_ago = now_ms < failed_at_ms || now_ms.saturating_sub(failed_at_ms) >= retry_ms;
    let wanted = state.behind.load(Ordering::Acquire)
        && (!state.failed.load(Ordering::Acquire) || failed_long_ago);
    if wanted && !state.chain.swap(true, Ordering::AcqRel) {
        let job = Job::CatchUp {
            root: root.to_path_buf(),
            parts,
            budget_bytes,
            state: Arc::clone(&state),
        };
        if sender.send(job).is_err() {
            state.chain.store(false, Ordering::Release);
        }
    }
    CatchUpStatus {
        behind: state.behind.load(Ordering::Acquire),
        unindexed: state.unindexed.load(Ordering::Acquire),
    }
}

/// Sets the writer's catch-up state from the report and queues the wide-index build once per
/// database per process; it then waits for queued writer work (incl. the wide build) to finish.
pub fn record_catch_up(conn: &Connection, caught: &CatchUp) {
    let Some(path) = record_path(conn) else {
        return;
    };
    let (sender, state) = writer_entry(&path); // creates the writer on first contact
    state.behind.store(caught.deferred, Ordering::Release);
    state.failed.store(false, Ordering::Release);
    state.unindexed.store(caught.unindexed, Ordering::Release);
    if !state.wide_queued.swap(true, Ordering::AcqRel)
        && sender.send(Job::EnsureWideIndex { state: Arc::clone(&state) }).is_err() {
        state.wide_queued.store(false, Ordering::Release);
    }
    let (reply, done) = mpsc::channel();
    if sender.send(Job::Flush { reply }).is_ok() {
        let _ = done.recv();
    }
}

/// What the writer's catch-up has left, as a request reads it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CatchUpStatus {
    /// The last finished step left session files for a later step.
    pub behind: bool,
    /// Session files no step could index; see `CatchUp.unindexed`.
    pub unindexed: usize,
}

/// The session files under `root` that a running Frank may still be appending to: those modified
/// within the live window. They are the files `catch_up` reports as `live`. The walk stats every
/// session file under `root`, so a request reads them on the blocking pool, never on the daemon's thread.
pub fn live_files(root: &Path, parts: Parts, now_ms: i64) -> anyhow::Result<Vec<PathBuf>> {
    let Some(live_ms) = live_window_ms(parts) else {
        return Ok(Vec::new());
    };
    let mut live = Vec::new();
    for dir in session::session_dirs(root)? {
        for path in session_search::session_files(&dir) {
            if let Ok(meta) = fs::metadata(&path)
                && now_ms.saturating_sub(modified_ms(&meta)) < live_ms
            {
                live.push(path);
            }
        }
    }
    Ok(live)
}

/// Brings each derived view in `parts` up to date from the session files under `root`. When the
/// last settled catch-up of this root, parts and database still matches the disk, it returns that
/// catch-up's live files and reads nothing. Otherwise it reads only the files whose size or mtime
/// changed since then, plus the files whose outcome was not fixed by their bytes. A view skips a
/// file that matches its checkpoint. The metrics view reads a file that only grew from its checkpoint
/// offset, the appended bytes alone, unless the search reads the file in the same pass or the
/// checkpoint has no valid offset. A search checkpoint whose file is gone is dropped with its rows.
/// At most `budget_bytes` of session files are read by this call, newest first, and the rest wait
/// for the next call (`CatchUp.deferred`); the first file is always read, so every call makes progress.
pub fn catch_up(
    conn: &Connection,
    root: &Path,
    parts: Parts,
    now_ms: i64,
    budget_bytes: u64,
) -> anyhow::Result<CatchUp> {
    let key = snapshot_key(conn, root, parts);
    if let Some((live, unindexed)) = key.as_ref().and_then(|key| generation_matches(key, now_ms)) {
        return Ok(CatchUp {
            live,
            unindexed,
            ..CatchUp::default()
        });
    }
    let prev = key.as_ref().and_then(snapshot);
    let pass = Pass { budget_bytes };
    let report = walk(conn, root, parts, now_ms, key, prev, pass)?;
    move_wal(conn);
    Ok(report)
}

/// The snapshot key of `conn`'s database under `root` and `parts`; `None` when the connection has no path.
fn snapshot_key(conn: &Connection, root: &Path, parts: Parts) -> Option<SnapshotKey> {
    conn.path()
        .map(|path| (root.to_path_buf(), parts, PathBuf::from(path)))
}

/// Stats the session files directly in `dir` into `next`, as every directory of a walk does. Returns
/// false when a file's mtime cannot be read, so the snapshot is not kept.
fn walk_dir(
    dir: &Path,
    prev: Option<&Generation>,
    parts: Parts,
    now_ms: i64,
    next: &mut Generation,
    cache: &mut WalkCache,
    report: &mut CatchUp,
) -> bool {
    let live_ms = live_window_ms(parts);
    let mut recordable = true;
    for path in session_search::session_files(dir) {
        cache.present.insert(path.clone());
        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(error) => {
                report.warnings.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        let Ok(mtime) = meta.modified() else {
            recordable = false;
            continue;
        };
        let modified = modified_ms(&meta);
        let live = match live_ms {
            Some(ms) if now_ms.saturating_sub(modified) < ms => {
                next.live_until_ms = next.live_until_ms.min(modified.saturating_add(ms));
                true
            }
            _ => false,
        };
        let id = if parts.metrics {
            let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
            let mtime_ns = meta
                .mtime()
                .saturating_mul(1_000_000_000)
                .saturating_add(meta.mtime_nsec());
            let text = path.to_str();
            let stored = text
                .and_then(|text| cache.stored.get(text))
                .filter(|row| row.size == size && row.mtime_ns == mtime_ns);
            let id = match prev.and_then(|prev| prev.files.get(&path)) {
                Some(old) if old.mtime == mtime && old.size == meta.len() => old.id.clone(),
                _ => match stored {
                    Some(row) => Some(row.id.clone()),
                    None => session::store::read_header(&path).map(|header| header.id),
                },
            };
            // A missing id is not stored: the read may have failed for a passing reason.
            if let (Some(text), Some(id)) = (text, &id)
                && stored.is_none_or(|row| row.id != *id)
            {
                let row = WalkRow {
                    size,
                    mtime_ns,
                    id: id.clone(),
                };
                cache.fresh.push((text.to_owned(), row));
            }
            id
        } else {
            None
        };
        next.files.insert(
            path,
            Seen {
                mtime,
                size: meta.len(),
                id,
                live,
                settled: false,
                deferred: false,
                failed: false,
            },
        );
        report.files_scanned += 1;
    }
    recordable
}

/// One `session_walk` row: the header id of a session file at this size and mtime.
struct WalkRow {
    size: i64,
    mtime_ns: i64,
    id: String,
}

/// What a walk knows of `session_walk`: the rows as stored, the rows it has to write, and every
/// session file it listed, which keeps that file's row.
struct WalkCache {
    stored: HashMap<String, WalkRow>,
    fresh: Vec<(String, WalkRow)>,
    present: BTreeSet<PathBuf>,
}

fn load_walk(conn: &Connection) -> anyhow::Result<HashMap<String, WalkRow>> {
    let rows = conn
        .prepare("SELECT path, size, mtime_ns, session_id FROM session_walk")?
        .query_map([], |row| {
            let stored = WalkRow {
                size: row.get(1)?,
                mtime_ns: row.get(2)?,
                id: row.get(3)?,
            };
            Ok((row.get(0)?, stored))
        })?
        .collect::<rusqlite::Result<HashMap<String, WalkRow>>>()?;
    Ok(rows)
}

/// Writes the new and changed rows of a walk of `root` and prunes the rows of the files under it
/// that are gone. Rows of other roots stay.
fn save_walk(conn: &Connection, root: &Path, cache: &WalkCache) -> anyhow::Result<()> {
    let gone: Vec<&String> = cache
        .stored
        .keys()
        .filter(|path| {
            let path = Path::new(path);
            path.starts_with(root) && !cache.present.contains(path)
        })
        .collect();
    if cache.fresh.is_empty() && gone.is_empty() {
        return Ok(());
    }
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    {
        let mut write = transaction.prepare(
            "INSERT OR REPLACE INTO session_walk (path, size, mtime_ns, session_id) \
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (path, row) in &cache.fresh {
            write.execute(params![path, row.size, row.mtime_ns, row.id])?;
        }
        let mut prune = transaction.prepare("DELETE FROM session_walk WHERE path = ?1")?;
        for path in gone {
            prune.execute([path])?;
        }
    }
    transaction.commit()?;
    Ok(())
}

/// What one walk reads: `budget_bytes` bounds the session bytes its ingest reads.
#[derive(Clone, Copy)]
struct Pass {
    budget_bytes: u64,
}

/// The walk behind `catch_up`: every session file under `root` is statted, and `prev` supplies the
/// files a later pass finds vanished.
fn walk(
    conn: &Connection,
    root: &Path,
    parts: Parts,
    now_ms: i64,
    key: Option<SnapshotKey>,
    prev: Option<Arc<Generation>>,
    pass: Pass,
) -> anyhow::Result<CatchUp> {
    let mut report = CatchUp::default();
    let mut next = Generation {
        dirs: Vec::new(),
        files: BTreeMap::new(),
        live: Vec::new(),
        live_until_ms: i64::MAX,
        unindexed: 0,
    };
    if parts.search_live_secs.is_some() {
        conn.execute_batch(FAILED_FILE_DDL)?;
    }
    let mut recordable = true;
    let mut cache = WalkCache {
        stored: if parts.metrics {
            load_walk(conn)?
        } else {
            HashMap::new()
        },
        fresh: Vec::new(),
        present: BTreeSet::new(),
    };
    for dir in session::session_dirs(root)? {
        match fs::metadata(&dir).and_then(|meta| meta.modified()) {
            Ok(mtime) => next.dirs.push((dir.clone(), mtime)),
            Err(_) => recordable = false,
        }
        recordable &= walk_dir(
            &dir,
            prev.as_deref(),
            parts,
            now_ms,
            &mut next,
            &mut cache,
            &mut report,
        );
    }
    if parts.metrics {
        save_walk(conn, root, &cache)?;
    }
    let sessions: BTreeMap<PathBuf, metrics::ingest::SessionRef> = next
        .files
        .iter()
        .filter_map(|(path, seen)| {
            seen.id.as_ref().map(|id| {
                (
                    path.clone(),
                    metrics::ingest::SessionRef {
                        id: id.clone(),
                        path: path.clone(),
                    },
                )
            })
        })
        .collect();
    let vanished = prev
        .as_ref()
        .is_none_or(|prev| prev.files.keys().any(|path| !next.files.contains_key(path)));
    // Newest first, so a session written just now is indexed before the backlog. A live file is read on
    // every walk and is not counted against the budget. Any other file counts its size if it must be
    // read, and the first one read always goes, so a file over the budget still makes progress.
    let mut entries: Vec<(&PathBuf, &mut Seen)> = next.files.iter_mut().collect();
    entries.sort_by_key(|(_, seen)| std::cmp::Reverse(seen.mtime));
    let mut used = 0u64;
    let mut settled_now = false;
    for (path, seen) in entries {
        if let Some(old) = prev.as_ref().and_then(|prev| prev.files.get(path))
            && old.settled
            && old.mtime == seen.mtime
            && old.size == seen.size
        {
            // A settled file was past its live window when it was read. The window only grows, so
            // it is not live now and its rows are still the ones its bytes produced.
            seen.settled = true;
            seen.deferred = false;
            seen.failed = old.failed;
            continue;
        }
        let warnings = report.warnings.len();
        let admit = || {
            if !seen.live {
                if used > 0 && used.saturating_add(seen.size) > pass.budget_bytes {
                    return false;
                }
                used = used.saturating_add(seen.size);
            }
            true
        };
        let Some(read) = ingest_file(conn, path, &sessions, parts, now_ms, &mut report, admit)?
        else {
            seen.deferred = true;
            continue;
        };
        seen.failed =
            parts.search_live_secs.is_some() && !seen.live && report.warnings.len() != warnings;
        seen.settled = read && !seen.live && (report.warnings.len() == warnings || !vanished);
        settled_now |= seen.settled;
        seen.deferred = false;
    }
    report.deferred = next.files.values().any(|seen| seen.deferred);
    report.unindexed = next.files.values().filter(|seen| seen.failed).count();
    report.resumable = recordable && key.is_some() && settled_now;
    if parts.search_live_secs.is_some() {
        session_search::prune(conn, root, &cache.present, &mut report.warnings)?;
    }
    next.live = report.live.clone();
    next.unindexed = report.unindexed;
    if let Some(key) = key.filter(|_| recordable) {
        generation()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(key, Arc::new(next));
    }
    Ok(report)
}

/// The key of one snapshot: the root, the parts and the database path.
type SnapshotKey = (PathBuf, Parts, PathBuf);

/// What a settled catch-up saw under one root. The next catch-up of the same root, parts and
/// database compares the disk with it and skips the walk when nothing changed. `rebuild_search`
/// clears this: a dropped index must be filled again. A metrics-only pass is keyed apart from a
/// search pass, so it cannot satisfy a later search catch-up.
struct Generation {
    dirs: Vec<(PathBuf, SystemTime)>,
    files: BTreeMap<PathBuf, Seen>,
    /// The files a running Frank may still be appending to, which search reads directly, and the
    /// first instant one of them leaves the live window. Until then the snapshot returns `live` as
    /// it is; after it the walk runs again and reads the file, since its mtime never changes.
    live: Vec<PathBuf>,
    live_until_ms: i64,
    /// The files the walk could not index; see `CatchUp.unindexed`.
    unindexed: usize,
}

/// One session file as the walk that recorded this snapshot saw it.
#[derive(Clone)]
struct Seen {
    mtime: SystemTime,
    size: u64,
    /// The header's session id. `None` when the header is unreadable or metrics is off.
    id: Option<String>,
    /// Whether the file was in the live window at its walk.
    live: bool,
    /// Whether a later walk whose stat matches may skip this file. It was not live when processed,
    /// and its outcome is fixed by its bytes.
    settled: bool,
    /// Whether the byte budget of the walk that recorded this file left it for a later walk.
    deferred: bool,
    /// Whether indexing this non-live file failed, so it is missing from the search rows.
    failed: bool,
}

/// The snapshots, one per session root, parts and database. Parallel callers on different keys
/// must not evict each other.
fn generation() -> &'static Mutex<BTreeMap<SnapshotKey, Arc<Generation>>> {
    static GEN: OnceLock<Mutex<BTreeMap<SnapshotKey, Arc<Generation>>>> = OnceLock::new();
    GEN.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn clear_generation() {
    generation()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
}

/// The snapshot stored under `key`, if any. The lock is released before the caller reads it.
fn snapshot(key: &SnapshotKey) -> Option<Arc<Generation>> {
    generation()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(key)
        .cloned()
}

/// The live files of the snapshot under `key` when nothing has changed since it was taken and none
/// of them has aged out of the live window by `now_ms`; `None` when the walk must run.
fn generation_matches(key: &SnapshotKey, now_ms: i64) -> Option<(Vec<PathBuf>, usize)> {
    let snap = snapshot(key)?;
    // A walk that left files for a later pass is not the whole tree, so the next catch-up walks again.
    if snap.live_until_ms <= now_ms || snap.files.values().any(|seen| seen.deferred) {
        return None;
    }
    // A directory that gains or loses a child changes its own mtime, so the snapshot's directory mtimes
    // show whether the directory set moved; the set is not listed again.
    for (dir, mtime) in &snap.dirs {
        let meta = fs::metadata(dir).ok()?;
        if meta.modified().ok().as_ref() != Some(mtime) {
            return None;
        }
    }
    for (path, seen) in &snap.files {
        let meta = fs::metadata(path).ok()?;
        if meta.len() != seen.size || meta.modified().ok().as_ref() != Some(&seen.mtime) {
            return None;
        }
    }
    Some((snap.live.clone(), snap.unindexed))
}

/// The live window of `parts` in milliseconds: how long after its last write a session file stays
/// live. `None` when search is off, so no file is live.
fn live_window_ms(parts: Parts) -> Option<i64> {
    parts
        .search_live_secs
        .map(|secs| i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX))
}

/// Brings the views of one session file up to date. A file that is due is read only if `admit`
/// says so; `None` means it was refused. Otherwise the flag is false when the file is gone.
fn ingest_file(
    conn: &Connection,
    path: &Path,
    sessions: &BTreeMap<PathBuf, metrics::ingest::SessionRef>,
    parts: Parts,
    now_ms: i64,
    report: &mut CatchUp,
    admit: impl FnOnce() -> bool,
) -> anyhow::Result<Option<bool>> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        // The walk listed the file and it is gone now, so it was not read. The walk does not mark it
        // settled, and the next walk does not list it.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Some(false)),
        Err(error) => {
            report.warnings.push(format!("{}: {error}", path.display()));
            return Ok(Some(true));
        }
    };
    let modified = modified_ms(&meta);
    let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
    let live_ms = live_window_ms(parts);
    let live = live_ms.is_some_and(|live_ms| now_ms.saturating_sub(modified) < live_ms);
    if live {
        report.live.push(path.to_path_buf());
    }
    let searched = live_ms.is_some() && !live;
    let search_checkpoint = if searched {
        session_search::checkpoint(conn, path)?
    } else {
        None
    };
    let search_fresh = search_checkpoint
        .as_ref()
        .is_some_and(|c| c.mtime_ms == modified && c.size == size);
    // Freshness is the size and structure revision only (`is_current` skips last_entry_id), so a
    // same-size rewrite that keeps the size is skipped. A file that grew is not fresh: its appended
    // range is read from the checkpoint offset.
    let metrics_fresh = match sessions.get(path) {
        Some(s) => metrics::ingest::is_current(conn, &s.id, size)?,
        None => false,
    };
    let search_due = searched && !search_fresh;
    let metrics_due = parts.metrics && !metrics_fresh;
    if !search_due && !metrics_due {
        return Ok(Some(true));
    }
    // A file that could not be parsed at this size and mtime is not read again, so it takes none of
    // the byte budget from the files behind it. It stays reported.
    if search_due && let Some(warning) = failed_before(conn, path, modified, size)? {
        report.warnings.push(warning);
        return Ok(Some(true));
    }
    if !admit() {
        return Ok(None);
    }
    // A file the search does not read needs only its appended bytes for the metrics rows.
    if let Some(s) = sessions.get(path).filter(|_| metrics_due && !searched)
        && let Some(calls) = metrics::ingest::ingest_appended(
            conn,
            path,
            &s.id,
            size,
            parts.error_text_max_bytes,
            &mut report.parsed,
        )?
    {
        report.sessions_ingested += 1;
        report.calls_written += calls;
        return Ok(Some(true));
    }
    // A grown file is indexed from its offset even when the metrics view is also due. The
    // metrics append uses its own checkpoint; a miss there still reads the whole file, and the
    // search rows already written are left in place.
    if search_due {
        match session_search::try_index_appended(conn, path, modified, size, now_ms) {
            Ok(Some(consumed)) => {
                report.files_indexed += 1;
                report.parsed.record(consumed);
                if !metrics_due {
                    return Ok(Some(true));
                }
                if let Some(session) = sessions.get(path)
                    && let Some(calls) = metrics::ingest::ingest_appended(
                        conn,
                        path,
                        &session.id,
                        size,
                        parts.error_text_max_bytes,
                        &mut report.parsed,
                    )?
                {
                    report.sessions_ingested += 1;
                    report.calls_written += calls;
                    return Ok(Some(true));
                }
                let manager = match SessionManager::open_read_only(path) {
                    Ok(manager) => {
                        report.parsed.record(meta.len());
                        manager
                    }
                    Err(error) => {
                        report
                            .warnings
                            .push(format!("{}: {error:#}", path.display()));
                        return Ok(Some(true));
                    }
                };
                if let Some(calls) = metrics::ingest::ingest_session(
                    conn,
                    &manager,
                    path,
                    sessions,
                    size,
                    parts.error_text_max_bytes,
                    &mut report.parsed,
                )? {
                    report.sessions_ingested += 1;
                    report.calls_written += calls;
                }
                return Ok(Some(true));
            }
            Ok(None) => {}
            Err(error) => {
                session_search::delete_file(conn, path)?;
                report
                    .warnings
                    .push(format!("{}: {error:#}", path.display()));
                return Ok(Some(true));
            }
        }
    }
    let manager = match SessionManager::open_read_only(path) {
        Ok(manager) => {
            report.parsed.record(meta.len());
            manager
        }
        Err(error) => {
            let warning = format!("{}: {error:#}", path.display());
            if searched {
                session_search::delete_file(conn, path)?;
                remember_failed(conn, path, modified, size, &error, &warning)?;
            }
            report.warnings.push(warning);
            return Ok(Some(true));
        }
    };
    if metrics_due
        && let Some(calls) = metrics::ingest::ingest_session(
            conn,
            &manager,
            path,
            sessions,
            size,
            parts.error_text_max_bytes,
            &mut report.parsed,
        )?
    {
        report.sessions_ingested += 1;
        report.calls_written += calls;
    }
    if search_due {
        match session_search::index_file(conn, &manager, path, modified, size, now_ms) {
            Ok(()) => report.files_indexed += 1,
            Err(error) => {
                session_search::delete_file(conn, path)?;
                let warning = format!("{}: {error:#}", path.display());
                remember_failed(conn, path, modified, size, &error, &warning)?;
                report.warnings.push(warning);
            }
        }
    }
    Ok(Some(true))
}

/// The session files the search could not index, as they lay when it tried. A row is keyed by
/// `parser_build` too, so a build that reads more tries them again.
const FAILED_FILE_DDL: &str = "CREATE TABLE IF NOT EXISTS failed_file (path TEXT PRIMARY KEY, \
     mtime_ms INTEGER NOT NULL, size INTEGER NOT NULL, build TEXT NOT NULL, warning TEXT NOT NULL)";

/// The version and commit this binary was stamped with. The CLI and the daemon of one build install
/// the same pair.
fn parser_build() -> String {
    let id = frank_types::build_id();
    format!("{} {}", id.version, id.sha)
}

/// The warning of an earlier failure to index `path` as it lies now.
fn failed_before(
    conn: &Connection,
    path: &Path,
    mtime_ms: i64,
    size: i64,
) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached(
        "SELECT warning FROM failed_file \
         WHERE path = ?1 AND mtime_ms = ?2 AND size = ?3 AND build = ?4",
    )?
    .query_row(
        params![path.to_string_lossy(), mtime_ms, size, parser_build()],
        |row| row.get(0),
    )
    .optional()
}

/// Records that `path` cannot be indexed, unless the failure came from the system or the database:
/// those can pass while the file stays the same.
fn remember_failed(
    conn: &Connection,
    path: &Path,
    mtime_ms: i64,
    size: i64,
    error: &anyhow::Error,
    warning: &str,
) -> rusqlite::Result<()> {
    let passing = error.chain().any(|cause| {
        cause.is::<rusqlite::Error>()
            || cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.raw_os_error().is_some())
    });
    if !passing {
        conn.execute(
            "INSERT OR REPLACE INTO failed_file (path, mtime_ms, size, build, warning) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                path.to_string_lossy(),
                mtime_ms,
                size,
                parser_build(),
                warning
            ],
        )?;
    }
    Ok(())
}

/// Drops the search tables and writes every session file's rows again. The metrics tables are left
/// as they are.
pub fn rebuild_search(
    conn: &Connection,
    root: &Path,
    parts: Parts,
    now_ms: i64,
) -> anyhow::Result<CatchUp> {
    clear_generation();
    conn.execute_batch("DROP TABLE IF EXISTS failed_file")?;
    session_search::schema::drop_all(conn)?;
    // `apply` creates nothing while `meta` still names the current revision.
    conn.execute("DELETE FROM meta", [])?;
    session_search::schema::apply(conn)?;
    catch_up(conn, root, parts, now_ms, UNBOUNDED)
}

mod refusal; pub use refusal::{ArchiveLocation, IndexRefusal, LiveDatabase, mount_refusal, name_live};
