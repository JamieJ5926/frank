//! The transcript codec boundary. A transcript is `<name>.jsonl`, or `<name>.jsonl.zst` once
//! [`sweep`] has aged it: a zstd stream of the same bytes. The suffix is the only record of the
//! encoding, so no index can disagree with the bytes on disk.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use frank_fs::durable_write::create_dir_all_private;

use crate::session::store::{WriteLease, is_session_file_name, session_dirs};
use crate::session::transcript_offload::refuse_moved;

pub const PLAIN_SUFFIX: &str = ".jsonl";
pub const COMPRESSED_SUFFIX: &str = ".jsonl.zst";

/// The zstd level `frank-archive` compresses its snapshots at.
const ZSTD_LEVEL: i32 = 3;
pub(super) const GIB: u64 = 1024 * 1024 * 1024;

pub struct CompressPolicy {
    /// Age threshold in days. `0` means a transcript of any age may be compressed, subject to
    /// `min_idle_secs`.
    pub after_days: u64,
    pub max_bytes_gb: u64,
    pub min_idle_secs: u64,
}

#[derive(Debug, Default)]
pub struct CompressReport {
    pub compressed: usize,
    pub skipped_busy: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub total_bytes: u64,
    /// Files whose compression failed. The pass goes on past them.
    pub failed: usize,
    /// The first failure's message, for the log line.
    pub first_error: Option<String>,
}

/// True for either transcript form.
pub fn is_transcript(name: &str) -> bool {
    name.ends_with(PLAIN_SUFFIX) || name.ends_with(COMPRESSED_SUFFIX)
}

/// The plain path for a transcript in either form (strips `.zst`).
pub fn plain_path(path: &Path) -> PathBuf {
    match path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".zst"))
    {
        Some(plain) => path.with_file_name(plain),
        None => path.to_path_buf(),
    }
}

/// Fails a read of the transcript at `path` with `error`; a missing file that was offloaded fails
/// with where it went instead.
fn read_failure<T>(path: &Path, error: io::Error, verb: &str) -> Result<T> {
    if error.kind() == io::ErrorKind::NotFound {
        refuse_moved(path)?;
    }
    Err(error).with_context(|| format!("{verb} {}", path.display()))
}

/// Opens a transcript, with its decoding reader and, when compressed, the file decoded. A missing
/// plain file falls back to its `.zst` sibling (`compress_one` renames that in, then unlinks the
/// plain file). A non-regular sibling is never opened: `File::open` on a FIFO blocks.
fn open_transcript_reader(path: &Path) -> Result<(Box<dyn Read>, Option<Cow<'_, Path>>)> {
    let (file, zst) = if path.extension().is_some_and(|ext| ext == "zst") {
        match File::open(path) {
            Ok(file) => (file, Cow::Borrowed(path)),
            Err(error) => return read_failure(path, error, "open"),
        }
    } else {
        match File::open(path) {
            Ok(file) => return Ok((Box::new(file), None)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let zst = with_appended(&plain_path(path), ".zst");
                match fs::metadata(&zst).is_ok_and(|m| m.is_file()).then(|| File::open(&zst)) {
                    Some(Ok(file)) => (file, Cow::Owned(zst)),
                    _ => return read_failure(path, error, "read"),
                }
            }
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        }
    };
    let decoder = zstd::stream::read::Decoder::new(file)
        .with_context(|| format!("decompress {}", zst.display()))?;
    Ok((Box::new(decoder), Some(zst)))
}

/// Reads a transcript, plain or zstd-compressed, into the same bytes.
pub fn read_transcript(path: &Path) -> Result<Vec<u8>> {
    let (mut reader, zst) = open_transcript_reader(path)?;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).with_context(|| match &zst {
        Some(zst) => format!("decompress {}", zst.display()),
        None => format!("read {}", path.display()),
    })?;
    Ok(bytes)
}

/// Reads at most `max_bytes` of a transcript, plain or zstd-compressed; a compressed transcript
/// is decompressed only as far as the prefix reaches.
pub fn read_transcript_prefix(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let (mut reader, _) = open_transcript_reader(path)?;
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(max_bytes)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    Ok(bytes)
}

/// Records this holder's pid, and on the second line its build, in an already-flocked lock file,
/// best-effort. Writes over the previous record in place, then truncates the tail a longer one
/// left behind, so a reader never sees an empty or truncated pid while the flock is held.
fn record_lease_pid(file: &mut File) {
    let pid = format!("{}\n{}\n", std::process::id(), frank_types::build_id().sha);
    let _ = file
        .seek(SeekFrom::Start(0))
        .and_then(|_| file.write_all(pid.as_bytes()))
        .and_then(|_| file.set_len(pid.len() as u64));
}

/// Clears the pid in a lock file, best-effort. Callers clear while still holding the flock,
/// before unlocking, so no reader can see a stale pid beside a free lock.
pub(super) fn clear_lease_pid(file: &mut File) {
    let _ = file
        .seek(SeekFrom::Start(0))
        .and_then(|_| file.set_len(0));
}

/// The readable form of the transcript at `path`: `path` itself when it opens as a plain file,
/// else its `.jsonl.zst` when that exists, else `None`. [`sweep`] renames a plain transcript to
/// its compressed form in place, so either form can be the one on disk.
pub fn resolve_transcript(path: &Path) -> Option<PathBuf> {
    if File::open(path).is_ok() {
        return Some(path.to_path_buf());
    }
    // A `.zst` name whose plain file was rehydrated: the plain form is the one on disk.
    let plain = plain_path(path);
    if File::open(&plain).is_ok() {
        return Some(plain);
    }
    let zst = with_appended(&plain, ".zst");
    zst.is_file().then_some(zst)
}

/// Live write leases in this process, keyed by canonicalized lock path. A Lease is held only
/// while a clone is live; the `Weak` upgrades to that clone, so a reopen joins the holder's
/// flock instead of refusing itself, and the entry goes dead when the last clone drops.
static LIVE_LEASES: OnceLock<Mutex<HashMap<PathBuf, Weak<crate::session::store::WriteLeaseInner>>>> =
    OnceLock::new();

fn live_leases() -> &'static Mutex<HashMap<PathBuf, Weak<crate::session::store::WriteLeaseInner>>> {
    LIVE_LEASES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The live in-process lease on `key`, when its last clone has not dropped.
fn joined_lease(key: &Path) -> Option<Arc<crate::session::store::WriteLeaseInner>> {
    joined_in(&mut *live_leases().lock().ok()?, key)
}

fn joined_in(map: &mut HashMap<PathBuf, Weak<crate::session::store::WriteLeaseInner>>, key: &Path) -> Option<Arc<crate::session::store::WriteLeaseInner>> {
    map.retain(|_, weak| weak.upgrade().is_some());
    map.get(key).and_then(Weak::upgrade)
}

/// The lease map, held from lookup to insert across a non-blocking flock, so a second thread of this
/// process joins the lease instead of being refused by it. `None` for a flock that waits.
fn hold_leases(operation: libc::c_int) -> Option<std::sync::MutexGuard<'static, HashMap<PathBuf, Weak<crate::session::store::WriteLeaseInner>>>> {
    if operation & libc::LOCK_NB == 0 { return None; }
    live_leases().lock().ok()
}

/// The write lease on a transcript, held for a session not yet built on it. Dropping it releases
/// the lease, unless a clone in this process still holds it.
pub struct TranscriptHold {
    _lease: WriteLease,
}

/// Takes the write lease on the transcript at `path` without waiting and claims no owner
/// generation: a later leased open in this process joins the lease and owns it as a first opener.
/// Another process's writer is refused while it is held.
pub fn hold_transcript(path: &Path) -> Result<TranscriptHold> {
    take_write_lease(path, libc::LOCK_EX | libc::LOCK_NB).map(|_lease| TranscriptHold { _lease })
}

/// Whether this process currently holds a write lease on `path`'s transcript (a live clone exists).
pub fn lease_is_live(path: &Path) -> bool {
    let lock = plain_path(path).with_extension("jsonl.lock");
    let key = std::fs::canonicalize(&lock).unwrap_or_else(|_| lock);
    joined_lease(&key).is_some()
}

/// Takes the flock on the lock file beside the transcript at `path`: `LOCK_EX | LOCK_NB` refuses a
/// held lease, `LOCK_EX` waits for it. The lock sits on the plain form, the one `sweep` takes too.
/// A lease this process already holds (a surviving journal clone after its registry entry left)
/// is joined without a new flock: flock is per open-file-description, so it would refuse this
/// process's own pid. Exactly one `LOCK_EX` holder per path per process stands.
pub(super) fn take_write_lease(path: &Path, operation: libc::c_int) -> Result<WriteLease> {
    let lock_path = plain_path(path).with_extension("jsonl.lock");
    if let Some(parent) = lock_path.parent() {
        create_dir_all_private(parent)
            .with_context(|| format!("creating session directory {}", parent.display()))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("opening session write lease {}", lock_path.display()))?;
    // After the file exists, so canonicalize resolves the same key for every acquirer.
    let key = std::fs::canonicalize(&lock_path).unwrap_or_else(|_| lock_path.clone());
    let mut held = hold_leases(operation);
    let joined = |held: &mut Option<std::sync::MutexGuard<'static, _>>| match held {
        Some(map) => joined_in(map, &key),
        None => joined_lease(&key),
    };
    if let Some(inner) = joined(&mut held) {
        // Drop the just-opened duplicate fd: closing a different description does not touch the holder's.
        return Ok(WriteLease(inner));
    }
    let result = unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&file), operation) };
    if result != 0 {
        // A concurrent same-process acquirer may have inserted its lease after our lookup.
        if let Some(inner) = joined(&mut held) {
            return Ok(WriteLease(inner));
        }
        match lease_holder(path) {
            Some(pid) => bail!(
                "session is already being written: {} (held by pid {pid})",
                path.display()
            ),
            None => bail!("session is already being written: {}", path.display()),
        }
    }
    // Clear any stale pid from a crashed predecessor before publishing ours: between the flock
    // above and `record_lease_pid`, a `lease_holder` reader would otherwise see the old pid.
    clear_lease_pid(&mut file);
    // Record this holder's pid for `lease_holder`. Best-effort: a failed write only leaves a refusal without it.
    record_lease_pid(&mut file);
    let lease = WriteLease::direct(file);
    if let Some(mut map) = held.or_else(|| live_leases().lock().ok()) {
        map.insert(key, Arc::downgrade(&lease.0));
    }
    Ok(lease)
}

/// `take_write_lease` that reports a held lease as `Ok(None)` instead of bailing: for a poll that drops its id lock and retries, so a live holder never gates the id lock.
pub(super) fn take_write_lease_try(path: &Path, operation: libc::c_int) -> Result<Option<WriteLease>> {
    let lock_path = plain_path(path).with_extension("jsonl.lock");
    if let Some(parent) = lock_path.parent() { create_dir_all_private(parent).with_context(|| format!("creating session directory {}", parent.display()))?; }
    let mut file = OpenOptions::new().create(true).truncate(false).read(true).write(true).mode(0o600).open(&lock_path).with_context(|| format!("opening session write lease {}", lock_path.display()))?;
    let key = std::fs::canonicalize(&lock_path).unwrap_or_else(|_| lock_path.clone());
    let mut held = hold_leases(operation);
    let joined = |held: &mut Option<std::sync::MutexGuard<'static, _>>| match held { Some(map) => joined_in(map, &key), None => joined_lease(&key) };
    if let Some(inner) = joined(&mut held) { return Ok(Some(WriteLease(inner))); }
    let result = unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&file), operation) };
    if result != 0 {
        if let Some(inner) = joined(&mut held) { return Ok(Some(WriteLease(inner))); }
        if io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock { return Ok(None); }
        match lease_holder(path) { Some(pid) => bail!("session is already being written: {} (held by pid {pid})", path.display()), None => bail!("session is already being written: {}", path.display()) }
    }
    record_lease_pid(&mut file); let lease = WriteLease::direct(file); if let Some(mut map) = held.or_else(|| live_leases().lock().ok()) { map.insert(key, Arc::downgrade(&lease.0)); } Ok(Some(lease))
}

/// The pid the holder of the write lease on the transcript at `path` wrote into the lock file, when
/// one is recorded. Gated on the flock itself, probed on the same open file: a pid left in the
/// lock file by a holder that released the lease (or crashed) is not observable here. The probe
/// takes a shared lock, not an exclusive one: a writer holds `LOCK_EX`, so a held lease refuses the
/// shared probe, while concurrent readers never refuse each other — an exclusive probe would let
/// one reader's probe make a second reader observe a stale pid as if a writer held the lease.
pub fn lease_holder(path: &Path) -> Option<String> {
    let mut file = File::open(plain_path(path).with_extension("jsonl.lock")).ok()?;
    // SAFETY: flock reads no memory; `file` stays open for both calls.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        if io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock {
            return None;
        }
        file.seek(SeekFrom::Start(0)).ok()?;
        let mut text = String::new();
        file.read_to_string(&mut text).ok()?;
        return text
            .lines()
            .next()
            .map(str::trim)
            .filter(|pid| !pid.is_empty())
            .map(str::to_owned);
    }
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    None
}

/// The build the other process holding the write lease on the transcript at `path` recorded:
/// `None` when no other process holds it, `Some(None)` when its holder recorded no build. The file
/// is read first, so a released lease (an empty file) takes no flock probe, which would for a
/// moment refuse a writer's `LOCK_NB`.
pub fn foreign_lease_build(path: &Path) -> Option<Option<String>> {
    let text = std::fs::read_to_string(plain_path(path).with_extension("jsonl.lock")).ok()?;
    let mut lines = text.lines().map(str::trim);
    let pid = lines.next().filter(|pid| !pid.is_empty())?;
    if pid == std::process::id().to_string() || !lease_held_elsewhere(path) {
        return None;
    }
    Some(lines.next().filter(|build| !build.is_empty()).map(str::to_owned))
}

/// True when another process holds the write lease on the transcript at `path`: a shared flock probe
/// on its lock file fails `EWOULDBLOCK` (the writer holds `LOCK_EX`; shared probes never refuse each
/// other). No lock file, or any other error, reads as not held.
pub fn lease_held_elsewhere(path: &Path) -> bool {
    let Ok(file) = File::open(plain_path(path).with_extension("jsonl.lock")) else {
        return false;
    };
    // SAFETY: flock reads no memory; `file` stays open for both calls.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        return false;
    }
    io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
}

/// Makes `path`, a plain transcript about to be appended to, readable as a plain file. When it
/// exists, touches nothing and returns `Ok(false)`. When only `<name>.jsonl.zst` exists, writes its
/// decompressed bytes to a sibling temporary, syncs it, renames it onto `path`, and removes the
/// `.zst` only after the rename is durable, so a crash at any step leaves a complete copy on disk.
/// Returns `Ok(true)` when it rehydrated. The caller holds the write lease, so [`sweep`] cannot
/// compress the file meanwhile.
pub fn rehydrate(path: &Path) -> Result<bool> {
    let path = &plain_path(path);
    if path.exists() {
        return Ok(false);
    }
    let Some(zst) = resolve_transcript(path) else {
        refuse_moved(path)?;
        bail!(
            "no transcript at {} or {}",
            path.display(),
            with_appended(&plain_path(path), ".zst").display()
        );
    };
    let dir = path.parent().context("transcript has no directory")?;
    let part = with_appended(path, ".part");
    let input = File::open(&zst).with_context(|| format!("open {}", zst.display()))?;
    let mut output = File::create(&part).with_context(|| format!("create {}", part.display()))?;
    zstd::stream::copy_decode(input, &mut output)
        .with_context(|| format!("decompress {} to {}", zst.display(), part.display()))?;
    output
        .sync_all()
        .with_context(|| format!("sync {}", part.display()))?;
    File::open(dir)?.sync_all()?;
    fs::rename(&part, path).with_context(|| format!("rename {}", part.display()))?;
    File::open(dir)?.sync_all()?;
    fs::remove_file(&zst).with_context(|| format!("remove {}", zst.display()))?;
    Ok(true)
}

/// [`rehydrate`] for a caller about to append to `path`, with the append error context.
pub fn rehydrate_for_append(path: &Path) -> Result<()> {
    rehydrate(path).with_context(|| format!("appending to session file {}", path.display()))?;
    Ok(())
}

/// The first non-blank line of a transcript, plain or compressed, read as a stream so only the
/// prefix is decompressed. `None` when there is no such line.
pub fn read_transcript_head(path: &Path) -> Result<Option<String>> {
    let (reader, _) = open_transcript_reader(path)?;
    first_line(BufReader::new(reader)).with_context(|| format!("read {}", path.display()))
}

fn first_line(mut reader: impl BufRead) -> io::Result<Option<String>> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        if !line.trim().is_empty() {
            return Ok(Some(line.trim_end_matches(['\n', '\r']).to_owned()));
        }
    }
}

/// Ages plain transcripts into `<name>.jsonl.zst` in place, then, if the tree is
/// over `max_bytes_gb`, compresses the oldest remaining ones until it fits.
/// A transcript is aged when it is older than `after_days` (`0` means any age) and untouched for
/// `min_idle_secs`. Never deletes a transcript and never touches a `.jsonl.zst`. The walk is
/// [`session_dirs`]: the project directories and the child transcript directories beneath them.
pub fn sweep(sessions_root: &Path, policy: &CompressPolicy, now_ms: u64) -> Result<CompressReport> {
    let mut report = CompressReport::default();
    let mut total = 0u64;
    let mut plain = Vec::new();
    for dir in session_dirs(sessions_root)? {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_session_file_name(&name) || !entry.file_type()?.is_file() {
                continue;
            }
            let meta = entry.metadata()?;
            total += meta.len();
            if name.ends_with(PLAIN_SUFFIX) {
                plain.push(Candidate {
                    path,
                    mtime_ms: millis(meta.modified()?),
                });
            }
        }
    }
    // Oldest first, so the size pass takes the oldest plain file.
    plain.sort_by_key(|candidate| candidate.mtime_ms);

    let idle_ok = now_ms.saturating_sub(policy.min_idle_secs.saturating_mul(1000));
    let age_ok = now_ms.saturating_sub(policy.after_days.saturating_mul(24 * 60 * 60 * 1_000));
    let newest_ok = idle_ok.min(age_ok);
    let mut attempted = vec![false; plain.len()];
    for (index, candidate) in plain.iter().enumerate() {
        if candidate.mtime_ms > newest_ok {
            continue;
        }
        attempted[index] = true;
        let outcome = compress_one(&candidate.path, newest_ok);
        record(&mut report, &mut total, outcome);
    }

    if policy.max_bytes_gb > 0 {
        let cap = policy.max_bytes_gb.saturating_mul(GIB);
        for (index, candidate) in plain.iter().enumerate() {
            if total <= cap {
                break;
            }
            if attempted[index] || candidate.mtime_ms > idle_ok {
                continue;
            }
            let outcome = compress_one(&candidate.path, idle_ok);
            record(&mut report, &mut total, outcome);
        }
    }
    report.total_bytes = total;
    Ok(report)
}

struct Candidate {
    path: PathBuf,
    mtime_ms: u64,
}

enum Outcome {
    Compressed { before: u64, after: u64 },
    Skipped,
    Failed(String),
}

/// Counts one candidate's outcome. A candidate that failed is counted and the pass goes on.
fn record(report: &mut CompressReport, total: &mut u64, outcome: Result<Outcome>) {
    match outcome.unwrap_or_else(|error| Outcome::Failed(format!("{error:#}"))) {
        Outcome::Compressed { before, after } => {
            report.compressed += 1;
            report.bytes_before += before;
            report.bytes_after += after;
            *total = total.saturating_sub(before).saturating_add(after);
        }
        Outcome::Skipped => report.skipped_busy += 1,
        Outcome::Failed(error) => {
            report.failed += 1;
            report.first_error.get_or_insert(error);
        }
    }
}

/// Compresses the plain transcript `plain` under its write lease, when it is no newer than
/// `newest_ok_ms`. A held lease, or a file written since the scan, is skipped.
fn compress_one(plain: &Path, newest_ok_ms: u64) -> Result<Outcome> {
    let lock_path = plain.with_extension("jsonl.lock");
    let mut lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;
    // SAFETY: flock reads no memory; `lock` stays open until this function returns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            return Ok(Outcome::Skipped);
        }
        return Err(error).with_context(|| format!("lock {}", lock_path.display()));
    }
    // Clear any stale pid from a crashed predecessor before publishing ours (see `take_write_lease`).
    clear_lease_pid(&mut lock);
    record_lease_pid(&mut lock);
    // From here the lock file carries this process's pid; every exit clears it while the flock
    // is still held, including the `?` returns in the compression body below.
    let meta = match fs::metadata(plain) {
        Ok(meta) => meta,
        Err(error) => {
            clear_lease_pid(&mut lock);
            return Err(error).with_context(|| format!("stat {}", plain.display()));
        }
    };
    let mtime = match meta.modified() {
        Ok(mtime) => mtime,
        Err(error) => {
            clear_lease_pid(&mut lock);
            return Err(error.into());
        }
    };
    if millis(mtime) > newest_ok_ms {
        clear_lease_pid(&mut lock);
        return Ok(Outcome::Skipped);
    }
    let zst = with_appended(plain, ".zst");
    let part = with_appended(&zst, ".part");
    let dir = match plain.parent() {
        Some(dir) => dir,
        None => {
            clear_lease_pid(&mut lock);
            bail!("transcript has no directory");
        }
    };
    let outcome = (|| {
        let mut input =
            File::open(plain).with_context(|| format!("open {}", plain.display()))?;
        let output = File::create(&part).with_context(|| format!("create {}", part.display()))?;
        let mut encoder = zstd::stream::write::Encoder::new(output, ZSTD_LEVEL)
            .with_context(|| format!("start zstd for {}", part.display()))?;
        // The `.zst` becomes the only copy; without the checksum a damaged byte can decode as other text.
        encoder.include_checksum(true)?;
        io::copy(&mut input, &mut encoder)
            .with_context(|| format!("compress {} to {}", plain.display(), part.display()))?;
        let output = encoder
            .finish()
            .with_context(|| format!("finish {}", part.display()))?;
        output.set_modified(mtime)?;
        output
            .sync_all()
            .with_context(|| format!("sync {}", part.display()))?;
        File::open(dir)?.sync_all()?;
        fs::rename(&part, &zst).with_context(|| format!("rename {}", part.display()))?;
        // The rename must be durable before the plain file is unlinked, or a crash could keep the
        // unlink and lose the transcript.
        File::open(dir)?.sync_all()?;
        let after = fs::metadata(&zst)?.len();
        fs::remove_file(plain).with_context(|| format!("remove {}", plain.display()))?;
        Ok(Outcome::Compressed {
            before: meta.len(),
            after,
        })
    })();
    clear_lease_pid(&mut lock);
    drop(lock);
    outcome
}

pub(super) fn with_appended(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

pub(super) fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}
