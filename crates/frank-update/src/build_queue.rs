//! Shared build queue: identical builds in one scope share one run.
//!
//! The scope flock covers only the record decisions and the spawn. It is released before the
//! wait, so a duplicate of a running build polls the record instead of blocking the build.
//! A successful result is reused by any later identical request. A failed one is reused only by
//! the duplicates that waited on that run; a new request builds again.
//! A duplicate whose owner is still alive but whose build is not running is refused: that owner
//! has no child to wait on and no reason to publish Done. A `Running` record whose owner is
//! dead is taken over: its process group, if it is still the recorded one, is killed first, so
//! an orphaned build cannot write into the scope while the new one runs.

use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use frank_proc::process_groups::{Pgid, kill_group, start_time};
use frank_types::{Fnv1a64, fnv1a_64};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};

use frank_machine::host::shell::exit_code;
use frank_settings::build::BuildSettings;
use frank_fs::durable_write::durable_write;
use frank_fs::path_utils::resolve_under;

const POLL: Duration = Duration::from_millis(20);
const LIVE_OWNER_POLL: Duration = Duration::from_millis(200);

#[derive(Debug)]
pub struct BuildOutcome {
    pub exit: u8,
    pub log: PathBuf,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum BuildState {
    Running,
    Done,
}

#[derive(Debug, Deserialize, Serialize)]
struct BuildRecord {
    key: String,
    state: BuildState,
    pid: u32,
    pgid: Option<u32>,
    leader_start: Option<u64>,
    exit: Option<u8>,
}

pub fn request_build(
    agent_dir: &Path,
    settings: &BuildSettings,
    scope: &Path,
    argv: &[String],
) -> Result<BuildOutcome> {
    let (program, args) = argv.split_first().context("build command is empty")?;
    let canonical = fs::canonicalize(scope)
        .with_context(|| format!("scope {} does not exist", scope.display()))?;
    if !canonical.is_dir() {
        bail!("scope {} is not a directory", canonical.display());
    }
    let store = resolve_dir(agent_dir, &settings.store_dir, "build")?;
    let locks = resolve_dir(agent_dir, &settings.lock_dir, "build/locks")?;

    let scope_text = canonical.to_string_lossy();
    let fingerprint = fingerprint(&canonical)?;
    let encoded = serde_json::to_string(argv).context("encode build command")?;
    let key = format!("{scope_text}:{fingerprint}:{encoded}");
    let job = format!("job-{:016x}", fnv1a_64(key.as_bytes()));
    let record_path = store.join(format!("{job}.json"));
    let log_path = store.join(format!("{job}.log"));
    let lock_path = locks.join(format!(
        "scope-{:016x}.lock",
        fnv1a_64(scope_text.as_bytes())
    ));

    // A live owner pid is not a reason the record will become Done. Join only while that
    // owner's build process group is still running. A group that just exited gets one poll so
    // the owner can publish Done; a held record (no group, or still Running after that poll)
    // is refused. Polling the owner forever is the defect: the owner has nothing to wait on.
    let mut publishing = false;
    // Set once this call has waited on a live run, whose failure it then shares.
    let mut joined = false;
    loop {
        let lock = ScopeLock::acquire(&lock_path, Duration::from_secs(settings.lock_timeout_secs))?;
        match load_record(&record_path)? {
            Some(record)
                if record.state == BuildState::Done
                    && (joined || matches!(record.exit, Some(0) | None)) =>
            {
                let exit = record.exit.with_context(|| {
                    format!(
                        "build record {} is done without an exit code",
                        record_path.display()
                    )
                })?;
                return Ok(BuildOutcome {
                    exit,
                    log: log_path,
                });
            }
            Some(record) if record.state == BuildState::Running && pid_alive(record.pid) => {
                joined = true;
                let running = record.pgid.is_some_and(|pgid| !group_gone(pgid));
                if running {
                    publishing = false;
                    drop(lock);
                    thread::sleep(LIVE_OWNER_POLL);
                    continue;
                }
                // The group is gone (or was never started). One poll covers the owner writing
                // Done between wait() and the record write. A second look that is still held
                // means the owner will not finish this record.
                if record.pgid.is_some() && !publishing {
                    publishing = true;
                    drop(lock);
                    thread::sleep(LIVE_OWNER_POLL);
                    continue;
                }
                bail!(
                    "refusing duplicate build {job}: live owner {} holds the record and the build is not running",
                    record.pid
                );
            }
            previous => {
                // Only an unfinished run's group is killed: a finished one's pgid may have been
                // reused by an unrelated process.
                // A pid is never handed out while it names a live process group. So with no
                // process at `pgid`, the group is empty or holds the recorded leader's orphans;
                // a process there is that leader only if its start time matches.
                if let Some(record) = previous.filter(|record| record.state == BuildState::Running)
                    && let Some(pgid) = record.pgid
                    && let Some(group) = Pgid::new(pgid)
                    && leader_start_time(pgid).is_none_or(|now| record.leader_start == Some(now))
                {
                    kill_group(group);
                    wait_group_gone(pgid, Duration::from_secs(settings.group_wait_secs))?;
                }
                let mut record = BuildRecord {
                    key: key.clone(),
                    state: BuildState::Running,
                    pid: std::process::id(),
                    pgid: None,
                    leader_start: None,
                    exit: None,
                };
                write_record(&record_path, &record)?;
                let mut child = match spawn(&canonical, program, args, &log_path) {
                    Ok(child) => child,
                    Err(error) => {
                        return Err(with_cleanup(error, remove_record(&record_path)));
                    }
                };
                let child_pid = child.id();
                record.pgid = Some(child_pid);
                record.leader_start = leader_start_time(child_pid);
                if let Err(error) = write_record(&record_path, &record) {
                    if let Some(group) = Pgid::new(child_pid) {
                        kill_group(group);
                    }
                    let _ = child.wait();
                    return Err(with_cleanup(error, remove_record(&record_path)));
                }
                drop(lock);
                let status = child
                    .wait()
                    .with_context(|| format!("wait for build command {program}"))?;
                let exit = u8::try_from(exit_code(status)).with_context(|| {
                    format!("exit code of build command {program} does not fit in a byte")
                })?;
                record.state = BuildState::Done;
                record.exit = Some(exit);
                if let Err(error) = write_record(&record_path, &record) {
                    return Err(with_cleanup(error, remove_record(&record_path)));
                }
                return Ok(BuildOutcome {
                    exit,
                    log: log_path,
                });
            }
        }
    }
}

fn resolve_dir(agent_dir: &Path, configured: &str, default: &str) -> Result<PathBuf> {
    let path = resolve_under(agent_dir, configured, default, "build directory")?;
    fs::create_dir_all(&path)
        .with_context(|| format!("create build directory {}", path.display()))?;
    Ok(path)
}

/// Hashes every entry under `scope` in file-name order: a regular file by its bytes, a symlink
/// by its target path (never read through), and any other non-directory entry is skipped.
/// `.gitignore` and `.ignore` rules exclude files. The scope does not have to be a git repository.
fn fingerprint(scope: &Path) -> Result<String> {
    let walk = WalkBuilder::new(scope)
        .hidden(false)
        .parents(false)
        .git_global(false)
        .require_git(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .sort_by_file_name(|a, b| a.cmp(b))
        .build();
    let mut hash = Fnv1a64::new();
    for entry in walk {
        let entry = entry.with_context(|| format!("walk scope {}", scope.display()))?;
        if entry.file_type().is_some_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let relative = path
            .strip_prefix(scope)
            .with_context(|| format!("relative path of {}", path.display()))?;
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("stat {}", path.display()));
            }
        };
        let contents = if metadata.is_symlink() {
            fs::read_link(path)
                .with_context(|| format!("read link {}", path.display()))?
                .into_os_string()
                .into_encoded_bytes()
        } else if metadata.is_file() {
            fs::read(path).with_context(|| format!("read {}", path.display()))?
        } else {
            continue;
        };
        hash.field(relative.as_os_str().as_encoded_bytes());
        hash.field(&contents);
    }
    Ok(format!("{:016x}", hash.finish()))
}

struct ScopeLock {
    file: File,
}

impl ScopeLock {
    fn acquire(path: &Path, timeout: Duration) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("open scope lock {}", path.display()))?;
        let started = Instant::now();
        loop {
            // SAFETY: flock reads no memory, and the fd stays open for the life of the lock.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self { file });
            }
            let error = std::io::Error::last_os_error();
            match error.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock => {}
                _ => {
                    return Err(error).with_context(|| format!("lock scope {}", path.display()));
                }
            }
            if started.elapsed() >= timeout {
                bail!("timed out waiting for scope lock {}", path.display());
            }
            thread::sleep(POLL);
        }
    }
}

impl Drop for ScopeLock {
    fn drop(&mut self) {
        // SAFETY: unlock reads no memory.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn load_record(path: &Path) -> Result<Option<BuildRecord>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("corrupt build record {}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read build record {}", path.display())),
    }
}

fn write_record(path: &Path, record: &BuildRecord) -> Result<()> {
    let bytes = serde_json::to_vec(record).context("encode build record")?;
    durable_write(path, &bytes)
}

fn remove_record(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove build record {}", path.display())),
    }
}

fn with_cleanup(error: anyhow::Error, cleanup: Result<()>) -> anyhow::Error {
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => anyhow!("{error:#}; {cleanup:#}"),
    }
}

fn spawn(scope: &Path, program: &str, args: &[String], log_path: &Path) -> Result<Child> {
    let log = File::create(log_path)
        .with_context(|| format!("create build log {}", log_path.display()))?;
    let stderr = log
        .try_clone()
        .with_context(|| format!("clone build log {}", log_path.display()))?;
    Command::new(program)
        .args(args)
        .current_dir(scope)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(stderr)
        .process_group(0)
        .spawn()
        .with_context(|| format!("run build command {program} in {}", scope.display()))
}

/// Signal 0 probes the pid. EPERM means it exists under another user. A zombie still
/// answers signal 0, so a zombie owner counts as dead: whoever spawned it reaps it, and
/// the record's takeover path kills its process group and starts the build again.
fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only probes for the process; it delivers nothing.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    }
    !is_zombie(pid)
}

/// True when the process is an exited-but-unreaped zombie. On macOS `proc_pidinfo`
/// returns 0 for a zombie while signal 0 still answers, so an unreadable entry means
/// the process is on its way out, not a live owner. On Linux the state field of
/// `/proc/<pid>/stat` names the zombie. Unknown on Linux keeps the old answer.
#[cfg(target_os = "macos")]
fn is_zombie(pid: i32) -> bool {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    // SAFETY: the buffer and its size describe one proc_bsdinfo that proc_pidinfo fills.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
            std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
        )
    };
    let expected = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // A zombie answers signal 0 yet proc_pidinfo returns 0 for it, so an unreadable
    // entry here means the process is on its way out, not a live owner.
    read != expected || info.pbi_status == libc::SZOMB
}

#[cfg(target_os = "linux")]
fn is_zombie(pid: i32) -> bool {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(after_comm) = text.rfind(')') else {
        return false;
    };
    text[after_comm + 1..]
        .split_whitespace()
        .next()
        .is_some_and(|state| state == "Z")
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn is_zombie(_pid: i32) -> bool {
    false
}

fn leader_start_time(pid: u32) -> Option<u64> {
    i32::try_from(pid).ok().and_then(start_time)
}

fn group_gone(pgid: u32) -> bool {
    let Ok(pgid) = i32::try_from(pgid) else {
        return true;
    };
    // SAFETY: signal 0 only probes for the group; it delivers nothing.
    let rc = unsafe { libc::killpg(pgid, 0) };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn wait_group_gone(pgid: u32, wait: Duration) -> Result<()> {
    let deadline = Instant::now() + wait;
    while !group_gone(pgid) {
        if Instant::now() >= deadline {
            bail!("build process group {pgid} did not exit");
        }
        thread::sleep(POLL);
    }
    Ok(())
}

