//! Compressed transcripts moved to a far host, or to a folder on another disk of this machine: the
//! manifest of checked far copies, the check of such a folder, which local files may go, their
//! removal and return under the write lease, and the answer for a session that was moved. Copying
//! and hashing on the far side are the caller's.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use frank_fs::durable_write::create_dir_all_private;
use serde::{Deserialize, Serialize};

use crate::session::store::{is_session_file_name, read_header, session_dirs};
use crate::session::store_caps::{
    COMPRESSED_SUFFIX, GIB, lease_held_elsewhere, lease_is_live, millis, plain_path,
    take_write_lease, take_write_lease_try, with_appended,
};

/// `<sessions root>/offloaded.ndjson`, one JSON row per checked far copy, append-only; the last row
/// for a path wins. The name must not end in `.jsonl`, or session walks read it as a transcript.
pub const MANIFEST_NAME: &str = "offloaded.ndjson";

const DAY_MS: u64 = 24 * 60 * 60 * 1_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OffloadRecord {
    pub session: String,
    /// Relative to the sessions root, compressed form.
    pub path: String,
    /// Empty for a folder on this machine.
    pub host: String,
    pub folder: String,
    pub bytes: u64,
    pub mtime_ms: u64,
    pub sha256: String,
    pub checked_ms: u64,
}

impl OffloadRecord {
    /// `<folder>/<path>`
    pub fn far_path(&self) -> String {
        format!("{}/{}", self.folder, self.path)
    }
}

/// `<host>:<path>`, or `path` alone when `host` is empty: a folder on this machine.
pub fn far_name(host: &str, path: &str) -> String {
    if host.is_empty() {
        path.to_owned()
    } else {
        format!("{host}:{path}")
    }
}

/// Where macOS mounts drives.
const VOLUMES: &str = "/Volumes";

/// Fails unless `folder` is a writable directory on another disk than `sessions_root`. Makes and
/// writes nothing.
pub fn check_folder(folder: &Path, sessions_root: &Path) -> Result<()> {
    let real = match fs::canonicalize(folder) {
        Ok(real) => real,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            refuse_unmounted(folder)?;
            bail!("offload folder {} does not exist", folder.display());
        }
        Err(error) => return Err(error).with_context(|| format!("open {}", folder.display())),
    };
    refuse_unmounted(&real)?;
    if !real.is_dir() {
        bail!("offload folder {} is not a directory", folder.display());
    }
    // A new home has no sessions directory yet; it will be made on its parent's disk.
    let sessions = sessions_root
        .ancestors()
        .find(|dir| dir.exists())
        .context("the sessions directory has no existing parent")?;
    if same_disk(&real, sessions)? {
        bail!(
            "offload folder {} is on the same disk as the sessions in {}, so moving them there frees nothing",
            folder.display(),
            sessions_root.display()
        );
    }
    let c_path = CString::new(real.as_os_str().as_bytes())?;
    // SAFETY: `c_path` is NUL-terminated and access only reads it.
    if unsafe { libc::access(c_path.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("offload folder {} is not writable", folder.display()));
    }
    Ok(())
}

/// Fails when `path` lies under `/Volumes/<name>` and no drive is mounted there: the name is
/// missing, or is an ordinary directory left on the startup disk.
fn refuse_unmounted(path: &Path) -> Result<()> {
    let Some(name) = path
        .strip_prefix(VOLUMES)
        .ok()
        .and_then(|rest| rest.components().next())
    else {
        return Ok(());
    };
    let mount = Path::new(VOLUMES).join(name);
    let device = |path: &Path| fs::metadata(path).ok().map(|meta| meta.dev());
    let mounted = device(&mount);
    if mounted.is_none() || mounted == device(Path::new(VOLUMES)) {
        bail!("no drive is mounted at {}", mount.display());
    }
    Ok(())
}

/// Whether `a` and `b` share a disk. Volumes of one APFS container have their own device numbers
/// but share the container's free space, so on macOS the disk under each volume is compared too.
fn same_disk(a: &Path, b: &Path) -> Result<bool> {
    let device = |path: &Path| {
        fs::metadata(path)
            .map(|meta| meta.dev())
            .with_context(|| format!("stat {}", path.display()))
    };
    if device(a)? == device(b)? {
        return Ok(true);
    }
    #[cfg(target_os = "macos")]
    if let (Some(a), Some(b)) = (whole_disk(a)?, whole_disk(b)?) {
        return Ok(a == b);
    }
    Ok(false)
}

/// The number N of the `/dev/diskNsM` that holds `path`; `None` for a network mount.
#[cfg(target_os = "macos")]
fn whole_disk(path: &Path) -> Result<Option<String>> {
    let c_path = CString::new(path.as_os_str().as_bytes())?;
    let mut buf = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `buf` is a valid out-pointer for statfs.
    if unsafe { libc::statfs(c_path.as_ptr(), buf.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("statfs {}", path.display()));
    }
    // SAFETY: statfs returned 0, so it initialised `buf`.
    let stat = unsafe { buf.assume_init() };
    // SAFETY: the kernel writes a NUL-terminated name into `f_mntfromname`.
    let source = unsafe { std::ffi::CStr::from_ptr(stat.f_mntfromname.as_ptr()) }.to_string_lossy();
    Ok(source
        .strip_prefix("/dev/disk")
        .map(|rest| rest.chars().take_while(char::is_ascii_digit).collect()))
}

/// The manifest's rows, one per path, the last row winning. A missing file is empty. A line that
/// does not parse is skipped: it is a torn append, and its local file was never removed, since
/// removal follows the fsync.
pub fn read_manifest(sessions_root: &Path) -> Result<Vec<OffloadRecord>> {
    let path = sessions_root.join(MANIFEST_NAME);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    Ok(last_rows(bytes.split(|byte| *byte == b'\n')))
}

/// The rows of `lines`, one per path, the last one winning; a line that does not parse is skipped.
fn last_rows<L: AsRef<[u8]>>(lines: impl Iterator<Item = L>) -> Vec<OffloadRecord> {
    let mut records: Vec<OffloadRecord> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for line in lines {
        let Ok(record) = serde_json::from_slice::<OffloadRecord>(line.as_ref()) else {
            continue;
        };
        match at.get(&record.path) {
            Some(&index) => records[index] = record,
            None => {
                at.insert(record.path.clone(), records.len());
                records.push(record);
            }
        }
    }
    records
}

/// One manifest row as the moved-session lookups read it.
#[derive(Clone)]
struct MovedRow {
    session: String,
    /// Relative to the sessions root, compressed form.
    path: String,
    /// Where the far copy is: [`far_name`] of the row's host and far path.
    far: String,
    /// Empty for a folder on this machine.
    host: String,
}

/// The rows of one manifest.
#[derive(Default)]
struct MovedRows {
    /// In manifest order.
    rows: Vec<MovedRow>,
    /// The position in `rows` of each row's `path`.
    by_path: HashMap<String, usize>,
}

/// The rows read from one manifest, and the length and modification time they were read at.
struct MemoRows {
    len: u64,
    mtime: SystemTime,
    moved: Arc<MovedRows>,
}

/// The rows last read from each manifest. Every lookup of a missing transcript asks the manifest, and
/// the manifest is append-only, so it is read again only when its length or modification time changes.
static MOVED_MEMO: Mutex<BTreeMap<PathBuf, MemoRows>> = Mutex::new(BTreeMap::new());

/// The manifest's rows under `sessions_root` as the moved-session lookups read them: one per path,
/// the last row winning, as [`read_manifest`] folds them. A missing manifest is empty.
fn moved_rows(sessions_root: &Path) -> Result<Arc<MovedRows>> {
    let path = sessions_root.join(MANIFEST_NAME);
    // The stat comes before the read: an append after it changes the length, so the next lookup reads again.
    let (len, mtime) = match fs::metadata(&path)
        .and_then(|meta| Ok((meta.len(), meta.modified()?)))
    {
        Ok(seen) => seen,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Arc::default()),
        Err(error) => return Err(error).with_context(|| format!("stat {}", path.display())),
    };
    let mut memo = MOVED_MEMO.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = memo.get(&path).filter(|known| known.len == len && known.mtime == mtime) {
        return Ok(Arc::clone(&known.moved));
    }
    let rows: Vec<MovedRow> = read_manifest(sessions_root)?
        .into_iter()
        .map(|record| MovedRow {
            far: far_name(&record.host, &record.far_path()),
            session: record.session,
            path: record.path,
            host: record.host,
        })
        .collect();
    let by_path = rows.iter().enumerate().map(|(at, row)| (row.path.clone(), at)).collect();
    let moved = Arc::new(MovedRows { rows, by_path });
    memo.insert(path, MemoRows { len, mtime, moved: Arc::clone(&moved) });
    Ok(moved)
}

/// The single writer of the manifest, holding its flock until dropped.
pub struct Manifest {
    file: File,
    path: PathBuf,
}

impl Manifest {
    pub fn open(sessions_root: &Path) -> Result<Self> {
        create_dir_all_private(sessions_root)
            .with_context(|| format!("creating session directory {}", sessions_root.display()))?;
        let path = sessions_root.join(MANIFEST_NAME);
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        // SAFETY: flock reads no memory; `file` keeps the descriptor open as long as the lock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                bail!("another offload is running");
            }
            return Err(error).with_context(|| format!("lock {}", path.display()));
        }
        // The new file's directory entry must be durable before any row in it counts.
        File::open(sessions_root)?.sync_all()?;
        if file.seek(SeekFrom::End(0))? > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0u8];
            file.read_exact(&mut last)?;
            if last != *b"\n" {
                file.write_all(b"\n")
                    .with_context(|| format!("write {}", path.display()))?;
            }
        }
        Ok(Self { file, path })
    }

    /// Appends `records` in one write and syncs the file.
    pub fn append(&mut self, records: &[OffloadRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let mut lines = Vec::new();
        for record in records {
            serde_json::to_writer(&mut lines, record)?;
            lines.push(b'\n');
        }
        self.file
            .write_all(&lines)
            .with_context(|| format!("write {}", self.path.display()))?;
        self.file
            .sync_all()
            .with_context(|| format!("sync {}", self.path.display()))
    }
}

pub struct OffloadPolicy<'a> {
    pub older_than_days: Option<u64>,
    pub keep: &'a [String],
    /// Plain transcript file names of lanes that are running or revivable.
    pub held_lanes: &'a HashSet<String>,
    pub now_ms: u64,
}

/// Why a compressed transcript stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Held {
    RootChat,
    Leased,
    Lane,
    KeepList,
    TooNew,
    PlainBeside,
    Unreadable,
}

impl Held {
    pub fn label(self) -> &'static str {
        match self {
            Held::RootChat => "root chat",
            Held::Leased => "live lease",
            Held::Lane => "running or revivable lane",
            Held::KeepList => "keep list",
            Held::TooNew => "newer than --older-than",
            Held::PlainBeside => "plain copy beside it",
            Held::Unreadable => "unreadable header",
        }
    }
}

#[derive(Debug, Clone)]
pub struct StoredTranscript {
    pub path: PathBuf,
    pub relative: String,
    pub session: String,
    pub bytes: u64,
    pub mtime_ms: u64,
}

#[derive(Debug, Default)]
pub struct Scan {
    pub total_files: usize,
    /// Every session file, plain and compressed.
    pub total_bytes: u64,
    pub compressed_files: usize,
    pub compressed_bytes: u64,
    /// Oldest first.
    pub take: Vec<StoredTranscript>,
    pub held: BTreeMap<Held, usize>,
}

/// Sorts every compressed transcript under `sessions_root` into those that may move and those held,
/// the first reason that applies. A file that vanishes during the walk is skipped.
pub fn scan(sessions_root: &Path, policy: &OffloadPolicy<'_>) -> Result<Scan> {
    let mut scan = Scan::default();
    for dir in session_dirs(sessions_root)? {
        for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !is_session_file_name(name) {
                continue;
            }
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| format!("stat {}", entry.path().display()));
                }
            };
            if !meta.is_file() {
                continue;
            }
            scan.total_files += 1;
            scan.total_bytes += meta.len();
            if !name.ends_with(COMPRESSED_SUFFIX) {
                continue;
            }
            scan.compressed_files += 1;
            scan.compressed_bytes += meta.len();
            let mtime_ms = millis(meta.modified()?);
            let path = entry.path();
            match judge(sessions_root, &path, mtime_ms, policy) {
                Ok((relative, session)) => scan.take.push(StoredTranscript {
                    path,
                    relative,
                    session,
                    bytes: meta.len(),
                    mtime_ms,
                }),
                Err(Held::Unreadable)
                    if fs::symlink_metadata(&path)
                        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound) => {}
                Err(held) => *scan.held.entry(held).or_default() += 1,
            }
        }
    }
    scan.take.sort_by_key(|file| file.mtime_ms);
    Ok(scan)
}

/// The relative path and session id of the compressed transcript at `path`, or why it stays.
fn judge(
    sessions_root: &Path,
    path: &Path,
    mtime_ms: u64,
    policy: &OffloadPolicy<'_>,
) -> std::result::Result<(String, String), Held> {
    let plain = plain_path(path);
    if fs::symlink_metadata(&plain).is_ok() {
        return Err(Held::PlainBeside);
    }
    if lease_held_elsewhere(path) || lease_is_live(path) {
        return Err(Held::Leased);
    }
    let header = read_header(path).ok_or(Held::Unreadable)?;
    let relative = path
        .strip_prefix(sessions_root)
        .ok()
        .and_then(Path::to_str)
        .filter(|relative| !relative.contains('\n'))
        .ok_or(Held::Unreadable)?;
    // Every lane header carries childComposition; a root chat made by an older `/new` can
    // carry a `lane` label alone, as `SessionManager::continue_target` (store.rs) also allows.
    if header.child_composition.is_none() {
        return Err(Held::RootChat);
    }
    if policy
        .keep
        .iter()
        .any(|keep| !keep.is_empty() && header.id.starts_with(keep.as_str()))
    {
        return Err(Held::KeepList);
    }
    if plain
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| policy.held_lanes.contains(name))
    {
        return Err(Held::Lane);
    }
    if policy
        .older_than_days
        .is_some_and(|days| mtime_ms > policy.now_ms.saturating_sub(days.saturating_mul(DAY_MS)))
    {
        return Err(Held::TooNew);
    }
    Ok((relative.to_owned(), header.id))
}

/// Whether `--remove-local` goes on removing: always with no cap (0), else while the tree is over
/// `sessions.maxBytesGb`.
pub fn over_cap(total_bytes: u64, max_bytes_gb: u64) -> bool {
    max_bytes_gb == 0 || total_bytes > max_bytes_gb.saturating_mul(GIB)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removal {
    Removed,
    Changed,
    Leased,
}

/// Unlinks a transcript whose far copy was checked, under its write lease, only while it still has
/// the length and mtime it was hashed with and no plain sibling exists.
pub fn remove_checked(file: &StoredTranscript) -> Result<Removal> {
    let path = &file.path;
    // A lease of this process would be joined below, so it is asked for first.
    if lease_is_live(path) {
        return Ok(Removal::Leased);
    }
    let Some(_lease) = take_write_lease_try(path, libc::LOCK_EX | libc::LOCK_NB)? else {
        return Ok(Removal::Leased);
    };
    if fs::symlink_metadata(plain_path(path)).is_ok() {
        return Ok(Removal::Changed);
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Removal::Changed),
        Err(error) => return Err(error).with_context(|| format!("stat {}", path.display())),
    };
    if !meta.is_file() || meta.len() != file.bytes || millis(meta.modified()?) != file.mtime_ms {
        return Ok(Removal::Changed);
    }
    let dir = path.parent().context("transcript has no directory")?;
    fs::remove_file(path).with_context(|| format!("remove {}", path.display()))?;
    File::open(dir)?.sync_all()?;
    Ok(Removal::Removed)
}

/// Puts a fetched and hash-checked `part` file (same directory as `path`) at `path` under the write
/// lease, with `mtime_ms`; refuses when either form already exists.
pub fn restore(part: &Path, path: &Path, mtime_ms: u64) -> Result<()> {
    let dir = path.parent().context("transcript has no directory")?;
    create_dir_all_private(dir)
        .with_context(|| format!("creating session directory {}", dir.display()))?;
    let _lease = take_write_lease(path, libc::LOCK_EX | libc::LOCK_NB)?;
    let plain = plain_path(path);
    let compressed = with_appended(&plain, ".zst");
    for form in [&plain, &compressed] {
        if fs::symlink_metadata(form).is_ok() {
            bail!("session file already exists: {}", form.display());
        }
    }
    let file = OpenOptions::new()
        .write(true)
        .open(part)
        .with_context(|| format!("open {}", part.display()))?;
    file.set_modified(UNIX_EPOCH + Duration::from_millis(mtime_ms))?;
    file.sync_all()
        .with_context(|| format!("sync {}", part.display()))?;
    fs::rename(part, path).with_context(|| format!("rename {}", part.display()))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Whether either form of the transcript whose plain path is `plain` is on disk. Stats only: it
/// opens nothing, so a FIFO at the path cannot block.
fn on_disk(plain: &Path) -> bool {
    plain.exists() || with_appended(plain, ".zst").is_file()
}

/// The first of `start` and its ancestors that holds a manifest.
fn manifest_root<'a>(mut start: impl Iterator<Item = &'a Path>) -> Option<&'a Path> {
    start.find(|dir| dir.join(MANIFEST_NAME).is_file())
}

/// The row the manifest above the transcript at `path` has for it, whether or not a form of it is on
/// disk. Fails when that manifest cannot be read.
fn moved_row(path: &Path) -> Result<Option<MovedRow>> {
    let Ok(absolute) = std::path::absolute(path) else {
        return Ok(None);
    };
    let compressed = with_appended(&plain_path(&absolute), ".zst");
    let Some(root) = manifest_root(compressed.ancestors().skip(1)) else {
        return Ok(None);
    };
    let Some(relative) = compressed.strip_prefix(root).ok().and_then(Path::to_str) else {
        return Ok(None);
    };
    let moved = moved_rows(root)?;
    Ok(moved.by_path.get(relative).map(|&at| moved.rows[at].clone()))
}

/// The host the manifest above the transcript at `path` names for it, empty for a folder on this
/// machine; `None` when it names none. Does not look at the disk: a caller asks once it has found
/// neither form there. Fails when that manifest cannot be read, so a moved transcript is never taken
/// for a lost one.
pub fn moved_host(path: &Path) -> Result<Option<String>> {
    Ok(moved_row(path)?.map(|row| row.host))
}

/// Fails with where the session went when neither form of the transcript at `path` is on disk and
/// the manifest above it names it; Ok otherwise. A manifest that cannot be read is Ok, so the
/// caller's own error stands.
pub fn refuse_moved(path: &Path) -> Result<()> {
    if on_disk(&plain_path(path)) {
        return Ok(());
    }
    if let Ok(Some(row)) = moved_row(path) {
        bail!(
            "session {id} was moved to {far}; run `frank sessions fetch {id}` to bring it back",
            id = row.session,
            far = row.far,
        );
    }
    Ok(())
}

/// The moved sessions (manifest rows whose local file is gone) whose transcript lies under `dir`
/// and whose id equals or starts with a non-empty `target`: (id, local compressed path).
pub fn moved_matching(dir: &Path, target: &str) -> Vec<(String, PathBuf)> {
    if target.is_empty() {
        return Vec::new();
    }
    let Ok(dir) = std::path::absolute(dir) else {
        return Vec::new();
    };
    let Some(root) = manifest_root(dir.ancestors()) else {
        return Vec::new();
    };
    let moved = moved_rows(root).unwrap_or_default();
    moved
        .rows
        .iter()
        .filter(|row| row.session.starts_with(target))
        .filter_map(|row| {
            let local = root.join(&row.path);
            (local.starts_with(&dir) && !on_disk(&plain_path(&local)))
                .then(|| (row.session.clone(), local))
        })
        .collect()
}
