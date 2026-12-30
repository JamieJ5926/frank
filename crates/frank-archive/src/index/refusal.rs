use super::*;
use frank_settings::session_search::SessionSearchSettings;
use std::collections::HashSet;
use std::ffi::OsString;

/// The coarsest timestamp granularity of a filesystem (FAT's 2 seconds). A directory changed more
/// recently than this can change again without its stamp moving, so its snapshot is not stored.
const TIMESTAMP_GRANULARITY_SECS: u64 = 2;

/// What every create, delete and rename of a name in a directory changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirStamp {
    dev: u64,
    ino: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl DirStamp {
    /// The stamp of `db`'s directory, and whether its last change was already older than the
    /// timestamp granularity when it was read. A time in the future is not.
    fn of(db: &Path) -> Option<(Self, bool)> {
        let now = SystemTime::now();
        let meta = fs::metadata(db.parent()?).ok()?;
        let stamp = Self {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        };
        let (secs, nanos) = stamp.mtime.max(stamp.ctime);
        let settled = u64::try_from(secs).is_ok_and(|secs| {
            let changed = SystemTime::UNIX_EPOCH + Duration::new(secs, nanos as u32);
            now.duration_since(changed)
                .is_ok_and(|age| age >= Duration::from_secs(TIMESTAMP_GRANULARITY_SECS))
        });
        Some((stamp, settled))
    }
}

/// Where the sessions archive database lives: `sessionSearch.archivePath` resolved against the
/// agent directory, else `<agent_dir>/data/sessions.sqlite`. `sessionSearch.archivePath` is
/// global-layer only, like `metrics.dbPath`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveLocation {
    pub agent_dir: PathBuf,
    pub archive_path: Option<String>,
}

impl ArchiveLocation {
    /// `sessionSearch.archivePath` is global-layer only, so `global` is the global layer's settings.
    pub fn of(agent_dir: &Path, global: &Settings) -> Self {
        Self {
            agent_dir: agent_dir.to_path_buf(),
            archive_path: global.get::<SessionSearchSettings>().archive_path.clone(),
        }
    }

    /// `sessionSearch.archivePath` when set (`~` expands to HOME, a relative path resolves against
    /// the agent directory), else `<agent_dir>/data/sessions.sqlite`.
    pub fn path(&self) -> anyhow::Result<PathBuf> {
        crate::session_archive::archive_path(&self.agent_dir, self.archive_path.as_deref())
    }
}

/// One live SQLite database whose files no tool may open: the session index or the sessions
/// archive. `path()` resolves the database file the way the process that opened it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveDatabase {
    Index(Location),
    Archive(ArchiveLocation),
}

impl LiveDatabase {
    pub fn path(&self) -> anyhow::Result<PathBuf> {
        match self {
            Self::Index(location) => location.path(),
            Self::Archive(location) => location.path(),
        }
    }
}

/// One live database and the last snapshot of its files that may be reused.
struct Guarded {
    database: LiveDatabase,
    snapshot: Mutex<Option<(DirStamp, Arc<IndexFiles>)>>,
}

impl Guarded {
    /// The stored snapshot while the database's path and directory stamp are unchanged, else a new
    /// one. No database file is read when the stored one is used.
    fn files(&self) -> anyhow::Result<Arc<IndexFiles>> {
        let path = self.database.path()?;
        // Read before the listing, so a change during the listing moves the stamp.
        let stamp = DirStamp::of(&path);
        let lock = || {
            self.snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if let Some((stamp, _)) = stamp
            && let Some((stored, files)) = lock().as_ref()
            && *stored == stamp
            && files.db == path
        {
            return Ok(Arc::clone(files));
        }
        let files = Arc::new(IndexFiles::of(&path));
        if let Some((stamp, true)) = stamp
            && files.reusable
        {
            *lock() = Some((stamp, Arc::clone(&files)));
        }
        Ok(files)
    }
}

/// Every live database any caller in this process has named. It only grows: after a settings change
/// moves a database, a connection made before the change can still be open on the old file.
static LIVE: Mutex<Vec<Arc<Guarded>>> = Mutex::new(Vec::new());

fn live() -> std::sync::MutexGuard<'static, Vec<Arc<Guarded>>> {
    LIVE.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Adds each database not yet listed to the process's live databases, which every mounted
/// refusal checks.
pub fn name_live(databases: Vec<LiveDatabase>) {
    let mut live = live();
    for database in databases {
        if !live.iter().any(|guarded| guarded.database == database) {
            live.push(Arc::new(Guarded {
                database,
                snapshot: Mutex::new(None),
            }));
        }
    }
}

/// The names of the files that are mount points on this machine. A directory entry that is a
/// mount point names the inode it covers, not the one mounted there. `None` when they cannot be
/// read.
#[cfg(target_os = "linux")]
fn mount_point_names() -> Option<HashSet<OsString>> {
    use std::os::unix::ffi::OsStringExt;

    let table = fs::read("/proc/self/mountinfo").ok()?;
    let names = table
        .split(|&byte| byte == b'\n')
        .filter_map(|line| line.split(|&byte| byte == b' ').nth(4))
        .filter_map(|field| {
            // The table writes space, tab, newline and backslash as `\ooo`.
            let mut path = Vec::with_capacity(field.len());
            let mut rest = field;
            while let Some((&byte, tail)) = rest.split_first() {
                match (byte, tail) {
                    (b'\\', [a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', tail @ ..]) => {
                        path.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
                        rest = tail;
                    }
                    _ => {
                        path.push(byte);
                        rest = tail;
                    }
                }
            }
            let path = PathBuf::from(OsString::from_vec(path));
            path.file_name().map(OsString::from)
        })
        .collect();
    Some(names)
}

/// macOS mounts only directories, and no live database is a directory.
#[cfg(not(target_os = "linux"))]
fn mount_point_names() -> Option<HashSet<OsString>> {
    Some(HashSet::new())
}

/// One live database as one walk knows it.
struct Walked {
    /// The stamp of the database's directory when `files` last took a listing.
    stamp: Option<DirStamp>,
    /// The database's files, keeping every identity an earlier listing of this walk saw.
    files: IndexFiles,
}

impl Walked {
    /// Lists the database's files again when its directory changed, so a database, sidecar or
    /// copy created during the walk is known by inode. One metadata read when nothing changed.
    fn refresh(&mut self) {
        let stamp = DirStamp::of(&self.files.db).map(|(stamp, _)| stamp);
        if stamp == self.stamp {
            return;
        }
        let mut files = IndexFiles::of(&self.files.db);
        for id in &self.files.ids {
            if !files.ids.contains(id) {
                files.ids.push(*id);
            }
        }
        files.reusable &= self.files.reusable;
        self.stamp = stamp;
        self.files = files;
    }
}

/// What one walk knows of the live databases.
struct Walk {
    databases: Vec<Walked>,
    started: bool,
}

impl Walk {
    fn refuses(&mut self, entry: WalkEntry<'_>, mounts: Option<&HashSet<OsString>>) -> bool {
        let is_dir = entry.file_type.is_some_and(|kind| kind.is_dir());
        // The walker lists a directory before it asks about it, so a refresh here covers every
        // name in that listing. The first call covers the root's listing.
        if is_dir || !self.started {
            self.started = true;
            self.databases.iter_mut().for_each(Walked::refresh);
        }
        let databases = &self.databases;
        if databases
            .iter()
            .any(|database| database.files.is_named(entry.path))
        {
            return true;
        }
        // An entry whose inode is no database's is none of them, whatever its device, unless it
        // points elsewhere (a symlink, a mount point) or a listing cannot be trusted to hold
        // every identity (a symlinked database, a failed read).
        let needs_metadata = entry.file_type.is_none_or(|kind| kind.is_symlink())
            || entry.ino.is_none_or(|ino| {
                databases.iter().any(|database| {
                    !database.files.reusable
                        || database.files.ids.iter().any(|&(_, known)| known == ino)
                })
            })
            || (!is_dir
                && mounts.is_none_or(|names| {
                    entry
                        .path
                        .file_name()
                        .is_some_and(|name| names.contains(name))
                }));
        if !needs_metadata {
            return false;
        }
        // One metadata read answers the identity check for every database in the walk.
        let Ok(meta) = std::fs::metadata(entry.path) else {
            return false;
        };
        databases
            .iter()
            .any(|database| database.files.holds_meta(&meta))
    }
}

/// The live databases' refusal as the tool seam's `PathRefusal`, over every database the process
/// has named (the metrics index and the sessions archive). A file tool asks it before it opens,
/// reads or walks a path.
pub struct IndexRefusal;

impl IndexRefusal {
    /// The files of every live database for a tool call. A `path()` error is an error, not a pass:
    /// the call stops rather than skip the check.
    fn files(&self) -> anyhow::Result<Vec<Arc<IndexFiles>>> {
        // Copied out so the filesystem reads run without the process-wide lock.
        let databases = live().clone();
        databases.iter().map(|database| database.files()).collect()
    }
}

impl PathRefusal for IndexRefusal {
    /// Refuses `path` when it is any of the live databases, one of its sidecars or a rebuilt copy,
    /// by name or by identity. A tool calls this on the exact path it is about to open, read or
    /// walk, so the check tests the path the open uses.
    fn refuse(&self, path: &Path) -> anyhow::Result<()> {
        if self.files()?.iter().any(|files| files.holds(path)) {
            anyhow::bail!(
                "`{}` is a live database, which no tool reads or writes",
                path.display()
            );
        }
        Ok(())
    }

    fn walk_refusal(&self) -> WalkRefusal {
        let databases = live().clone();
        let walked = databases
            .iter()
            .map(|database| {
                // Read before the listing, so a change during the listing is seen as one.
                let stamp = DirStamp::of(&database.database.path()?).map(|(stamp, _)| stamp);
                let files = IndexFiles::clone(&*database.files()?);
                Ok(Walked { stamp, files })
            })
            .collect::<anyhow::Result<Vec<_>>>();
        match walked {
            Ok(databases) => {
                let walk = Mutex::new(Walk {
                    databases,
                    started: false,
                });
                let mounts = mount_point_names();
                Box::new(move |entry| {
                    walk.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .refuses(entry, mounts.as_ref())
                })
            }
            // `refuse` errors for every path when a database cannot be located; `holds` reads that as refused.
            Err(_) => Box::new(|_| true),
        }
    }
}

/// Names `databases` as live and mounts the live-database refusal into a run's tool handles. A host
/// that opens an index or the sessions archive calls this once; a host that mounts nothing passes
/// every path.
pub fn mount_refusal(handles: &mut Handles, databases: Vec<LiveDatabase>) {
    name_live(databases);
    let refusal: Arc<dyn PathRefusal + Send + Sync> = Arc::new(IndexRefusal);
    handles.put(Arc::new(refusal));
}
