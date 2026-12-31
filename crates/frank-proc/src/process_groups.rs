//! Process groups the shell tools and the process supervisor start, so one kill reaches everything a
//! command or a supervised child spawned. Both register each group here through `GroupGuard::track`.
//! A child started in its own session leads its own group, so the child's pid is the group id.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use tokio::time::sleep;

#[cfg(unix)] mod lane_descendants;
mod record;
mod release;
pub use record::{Record, end_lane_groups, stopped_code};
pub use release::GroupRelease;
use release::{Hold, SharedHold};

#[cfg(windows)]
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, STILL_ACTIVE, WAIT_OBJECT_0};
#[cfg(windows)]
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JobObjectBasicAccountingInformation, OpenJobObjectW, QueryInformationJobObject,
    TerminateJobObject,
};
#[cfg(windows)]
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SET_QUOTA, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, WaitForSingleObject,
};

/// winnt.h `JOB_OBJECT_QUERY` and `JOB_OBJECT_TERMINATE`. windows-sys exports them only under a feature this crate does not enable.
#[cfg(windows)]
const JOB_OBJECT_QUERY: u32 = 0x0004;
#[cfg(windows)]
const JOB_OBJECT_TERMINATE: u32 = 0x0008;

/// Where `GroupGuard::track` records each group, set once by the process that owns the groups.
static RECORD_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Writes one file per tracked group into `dir`, named for the group id. The file holds this
/// process's pid and start time and the group leader's start time, so a reader can tell a record
/// whose pids the OS has since reused. A daemon that finds a record whose owner is gone kills the
/// group only while its leader still has the recorded start time, which covers the owner dying by
/// SIGKILL or a crash, the one death `kill_all` cannot answer. First call wins.
pub fn record_groups_in(dir: PathBuf) {
    let _ = RECORD_DIR.set(dir);
}

/// Whether the pid is a live process: it exists and, on Unix, its state is not a zombie, which has
/// exited and waits to be reaped (a `kill -0` still answers for it). A pid of 0 or less names no process.
pub fn process_alive(pid: i32) -> bool {
    pid > 0 && process_exists(pid) && !zombie(pid)
}

/// Whether the process is an exited-but-unreaped zombie, read without a child process. On macOS the
/// flag 1 read reports a zombie's state as SZOMB (the read `process_table::row` makes). A zombie that
/// reads as gone (ESRCH) counts as gone too. Another user's process fails with EPERM and is not a zombie.
#[cfg(target_os = "macos")]
fn zombie(pid: i32) -> bool {
    let mut bsd = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo writes at most `size` bytes into `bsd`.
    let written = unsafe {
        libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 1, bsd.as_mut_ptr().cast(), size)
    };
    if written == size {
        // SAFETY: the call wrote the whole struct when `written` is `size`.
        return unsafe { bsd.assume_init() }.pbi_status == libc::SZOMB;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// On Linux the state field of `/proc/<pid>/stat` names a zombie. The file is read as bytes: the
/// kernel's process name between the parentheses need not be UTF-8.
#[cfg(target_os = "linux")]
fn zombie(pid: i32) -> bool {
    let Ok(bytes) = proc_file(pid, "stat") else {
        return false;
    };
    let Some(after_comm) = bytes.iter().rposition(|&b| b == b')') else {
        return false;
    };
    bytes[after_comm + 1..]
        .iter()
        .find(|b| !b.is_ascii_whitespace())
        .is_some_and(|&state| state == b'Z')
}

/// Other platforms and Windows: no zombie state is read, as before.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn zombie(_pid: i32) -> bool {
    false
}

/// Whether a process with this pid exists. EPERM means one does, under another user.
#[cfg(unix)]
pub fn process_exists(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Whether a process with this pid exists. A pid this user may not open reads as gone.
#[cfg(windows)]
pub fn process_exists(pid: i32) -> bool {
    // SAFETY: OpenProcess takes no pointers; a null result is checked before use.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32) };
    if process.is_null() {
        return false;
    }
    let mut code = 0_u32;
    // SAFETY: `process` is a valid handle, and `code` is the one word the call writes.
    let alive =
        unsafe { GetExitCodeProcess(process, &mut code) } != 0 && code == STILL_ACTIVE as u32;
    // SAFETY: `process` is a valid handle, closed once.
    unsafe { CloseHandle(process) };
    alive
}

/// When the process with this pid started, as an opaque number that differs between two
/// processes that held the pid in turn. `None` when the process is gone or the platform gives no
/// way to ask.
pub fn start_time(pid: i32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: proc_pidinfo fills at most `size` bytes of `info` and reports how many it wrote.
        let written = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size)
        };
        if written != size {
            return None;
        }
        // SAFETY: the call wrote the whole struct.
        let info = unsafe { info.assume_init() };
        Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name may hold spaces, so count fields after its closing parenthesis.
        let after = &stat[stat.rfind(')')? + 1..];
        after.split_whitespace().nth(19)?.parse().ok()
    }
    // Windows returns the creation time in 100 ns ticks since 1601: an identity token, not seconds.
    // Callers compare two readings for equality only.
    #[cfg(windows)]
    {
        // SAFETY: OpenProcess takes no pointers; a null result is checked before use.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32) };
        if process.is_null() {
            return None;
        }
        let (mut created, mut exited, mut kernel, mut user): (FILETIME, FILETIME, FILETIME, FILETIME) =
            // SAFETY: an all-zero FILETIME is valid; GetProcessTimes overwrites each one it fills.
            unsafe { std::mem::zeroed() };
        // SAFETY: `process` is a valid handle, and each out pointer is a local FILETIME.
        let ok =
            unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }
                != 0;
        // SAFETY: `process` is a valid handle, closed once.
        unsafe { CloseHandle(process) };
        ok.then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = pid;
        None
    }
}

/// The process's physical footprint in bytes on macOS, resident set elsewhere; `None` when the read fails.
pub fn phys_footprint(pid: u32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::rusage_info_v0>::zeroed();
        // SAFETY: proc_pid_rusage fills at most one `rusage_info_v0`, the size of the struct `info` holds.
        let status = unsafe {
            libc::proc_pid_rusage(
                pid as libc::c_int,
                libc::RUSAGE_INFO_V0,
                info.as_mut_ptr().cast(),
            )
        };
        if status != 0 {
            return None;
        }
        // SAFETY: a zero return means the call wrote the whole struct.
        let info = unsafe { info.assume_init() };
        Some(info.ri_phys_footprint)
    }
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let kib: u64 = status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()?;
        Some(kib * 1024)
    }
    #[cfg(windows)]
    {
        // SAFETY: OpenProcess takes no pointers; a null result is checked before use.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return None;
        }
        // SAFETY: an all-zero counters struct is valid, and `cb` tells the call its size.
        let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        // SAFETY: `process` is a valid handle; the call writes at most `size` bytes into `counters`.
        let ok = unsafe {
            GetProcessMemoryInfo(
                process,
                (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                size,
            )
        } != 0;
        // SAFETY: `process` is a valid handle, closed once.
        unsafe { CloseHandle(process) };
        // PrivateUsage is the committed private bytes of the process, the nearest Windows gives to a physical footprint.
        ok.then_some(counters.PrivateUsage as u64)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = pid;
        None
    }
}

type Job = Box<dyn FnOnce() + Send + 'static>;

/// One FIFO writer thread for record writes and removals, started lazily on first use.
static RECORD_WRITER: OnceLock<Option<mpsc::Sender<Job>>> = OnceLock::new();

fn record_writer() -> Option<&'static mpsc::Sender<Job>> {
    RECORD_WRITER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel();
            std::thread::Builder::new()
                .name("frank-proc-record-writer".to_owned())
                .spawn(move || record_writer_loop(rx))
                .ok()
                .map(|_| tx)
        })
        .as_ref()
}

fn record_writer_loop(rx: mpsc::Receiver<Job>) {
    while let Ok(job) = rx.recv() {
        if std::panic::catch_unwind(AssertUnwindSafe(job)).is_err() {
            eprintln!("frank-proc: record writer job panicked");
        }
    }
}

fn submit_record_job(job: impl FnOnce() + Send + 'static) {
    let job: Job = Box::new(job);
    match record_writer() {
        Some(tx) => {
            if let Err(failed) = tx.send(job) {
                (failed.0)();
            }
        }
        None => job(),
    }
}

/// Blocks until every record write and removal submitted before this call has run. A no-op when
/// the writer thread was never started.
pub fn flush_records() {
    let Some(Some(tx)) = RECORD_WRITER.get() else {
        return;
    };
    let (done, wait) = mpsc::channel();
    if tx
        .send(Box::new(move || {
            let _ = done.send(());
        }))
        .is_ok()
    {
        let _ = wait.recv();
    }
}

// A record is a backup for the owner dying. Failing to write or remove one must not fail the
// command it describes, so these ignore their errors.
fn write_record(pgid: i32, lane: bool) {
    let Some(dir) = RECORD_DIR.get() else {
        return;
    };
    // The reap signals a group only when its leader still has the recorded start time, so a group
    // without a readable one could never be proven and gets no record.
    let Some(leader_start) = start_time(pgid).filter(|&start| pgid > 1 && start > 0) else {
        return;
    };
    let dir = dir.clone();
    let temp = dir.join(format!(".{pgid}.tmp"));
    let target = record_path(&dir, pgid);
    let owner = std::process::id() as i32;
    // The fourth field marks a lane's group, the only kind a forced stop ends (`end_lane_groups`).
    let mark = if lane { " lane" } else { "" };
    let text = format!(
        "{owner} {} {leader_start}{mark}\n",
        start_time(owner).unwrap_or(0)
    );
    // Renamed into place so a reader never sees a half-written record.
    submit_record_job(move || {
        let _ = std::fs::create_dir_all(&dir);
        // A daemon that re-adopts the group while the forced stop ends it keeps the stop's mark.
        if !Record::holds_stop(&target, leader_start) && std::fs::write(&temp, text).is_ok() {
            let _ = std::fs::rename(&temp, &target);
        }
    });
}

fn remove_record(pgid: i32) {
    if let Some(dir) = RECORD_DIR.get() {
        let path = record_path(dir, pgid);
        submit_record_job(move || {
            let _ = std::fs::remove_file(path);
        });
    }
}

fn record_path(dir: &Path, pgid: i32) -> PathBuf {
    dir.join(pgid.to_string())
}

/// Groups started and not yet stopped. `kill_all` kills them before the process exits.
static TRACKED: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());

/// Groups `term_group` has SIGTERMed since they were last tracked. `stop_stragglers` does not
/// SIGTERM such a group again: a second SIGTERM ends a member inside its EXIT trap.
static TERMED: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());

fn termed() -> MutexGuard<'static, BTreeSet<i32>> {
    TERMED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The kill runs on the way out of a failed run too, so a poisoned lock still holds valid ids.
fn tracked() -> MutexGuard<'static, BTreeSet<i32>> {
    TRACKED.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
struct Owner {
    scope: String,
    lane: String,
}

tokio::task_local! {
    /// The daemon scope and lane the current task runs, set by `owned`.
    static OWNER: Owner;
}

/// Who started each group, kept for as long as the group may live: a released group leaves TRACKED
/// and keeps its entry. A reader must still match pgids against a fresh ps before trusting one.
static GROUP_OWNERS: Mutex<BTreeMap<i32, Started>> = Mutex::new(BTreeMap::new());

struct Started {
    /// None for a group tracked outside any lane's task.
    lane: Option<String>,
    /// Set once the group is released: its leader's start time then, which tells a reused id apart.
    released: Option<Option<u64>>,
}

fn owners() -> MutexGuard<'static, BTreeMap<i32, Started>> {
    GROUP_OWNERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The entry of the group `pgid` as `Some(lane)`, `None` when there is none or its id was reused.
fn recorded(pgid: i32) -> Option<Option<String>> {
    let (lane, released) = {
        let owners = owners();
        let entry = owners.get(&pgid)?;
        (entry.lane.clone(), entry.released)
    };
    let reused = released.is_some_and(|then| start_time(pgid).is_some_and(|now| Some(now) != then));
    (!reused).then_some(lane)
}

/// Who started the group `pgid`, which the process `pid` is in, released groups included:
/// `Some(Some(lane))` a lane, `Some(None)` a shell started outside any lane, `None` when this
/// process cannot tell. A group tracked outside a lane's task counts only when it is a session of
/// its own, as `new_session` and a pty make one: a supervised child, such as a kernel or a server,
/// is spawned by the supervisor's own task whichever lane asked for it, and leads no session.
pub fn started_by(pid: i32, pgid: i32) -> Option<Option<String>> {
    let lane = recorded(pgid)?;
    #[cfg(unix)]
    // SAFETY: getsid reads no memory.
    if lane.is_none() && unsafe { libc::getsid(pid) } != pgid {
        return None;
    }
    #[cfg(not(unix))]
    let _ = pid;
    Some(lane)
}

/// A task announces the daemon scope and lane it runs by scoping its future through this, and
/// every process group it tracks is attributed to that lane. The scope keeps two daemons' lanes
/// of the same name apart.
pub fn owned<T, F>(scope: String, owner: String, fut: F) -> impl Future<Output = T>
where
    F: Future<Output = T>,
{
    OWNER.scope(Owner { scope, lane: owner }, fut)
}

/// Whether the calling task runs inside an `owned` scope, that is, for a lane.
pub fn in_lane() -> bool {
    OWNER.try_with(|_| ()).is_ok()
}

/// Runs `work` on the blocking pool under the calling task's lane. A task-local does not follow a
/// `spawn_blocking` closure, so a group tracked there would have no owner, and a forced exit would
/// not reach it.
pub fn spawn_blocking_owned<T, F>(work: F) -> tokio::task::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    match OWNER.try_with(|o| o.clone()) {
        Ok(owner) => tokio::task::spawn_blocking(move || OWNER.sync_scope(owner, work)),
        Err(_) => tokio::task::spawn_blocking(work),
    }
}

/// Spawns `command` on the blocking pool and tracks its group there. In a process with no exec
/// helper (`exec_helper::init`), a `new_session` command has a `pre_exec` step and forks the whole
/// process on the spawning thread, which on a current-thread runtime stalls every task for the length
/// of the fork. Build the command with `new_session` first, on the calling task, since it reads the
/// task's lane. Dropping this future does not stop the spawn: the guard in
/// the discarded output drops and kills the group, so the closure never returns a child alone.
pub async fn spawn_tracked(
    mut command: tokio::process::Command,
) -> std::io::Result<(tokio::process::Child, GroupGuard)> {
    spawn_blocking_owned(move || {
        let child = command.spawn()?;
        let pgid = child
            .id()
            .and_then(Pgid::new)
            .ok_or_else(|| std::io::Error::other("shell has no process id"))?;
        Ok((child, GroupGuard::track(pgid)))
    })
    .await
    .map_err(std::io::Error::other)?
}

/// The nice level a spawn gets: `level` for a lane's spawn when it is 1 to 19, otherwise 0, which
/// sets no priority.
pub fn tool_nice_for(level: u8, in_lane: bool) -> u8 {
    if in_lane && (1..=19).contains(&level) {
        level
    } else {
        0
    }
}

/// Snapshot of the group-to-lane attribution of the groups this process still ends and measures: a
/// released group is left out. Entries may name groups that have already exited.
pub fn group_owners() -> BTreeMap<i32, String> {
    owners()
        .iter()
        .filter(|(_, entry)| entry.released.is_none())
        .filter_map(|(&pgid, entry)| Some((pgid, entry.lane.clone()?)))
        .collect()
}

#[derive(Debug, Clone, Copy)]
pub struct Pgid(i32);

impl Pgid {
    /// The group id a leader `pid` gives its group. None for 0, 1 and any pid above `i32::MAX`:
    /// killpg with pgid 0 or -1 signals the caller's own group or every process it may signal.
    pub fn new(pid: u32) -> Option<Self> {
        match i32::try_from(pid) {
            Ok(pid) if pid > 1 => Some(Self(pid)),
            _ => None,
        }
    }

    /// The group id as killpg and the guest shell take it.
    pub fn get(self) -> i32 {
        self.0
    }
}

/// On Windows a process group is a named Job Object, `Local\frank-pgid-<pgid>`, where pgid is the
/// leader's pid. Children inherit job membership, so the group is the job's member set. `track`
/// assigns only the leader, so a leader that already exited, or one in a job that forbids breakaway,
/// leaves the group with fewer members. The job does not kill on close, as killpg does not kill on
/// exit either. Windows has no graceful group signal, so `signal_group` ends the job for any signal
/// but 0, and SIGTERM also ends the group on Windows, a difference from Unix.
#[cfg(windows)]
fn job_name(pgid: Pgid) -> Vec<u16> {
    format!(r"Local\frank-pgid-{}", pgid.0)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// Opens a group's job by name with `access`. Null when the group has no job.
#[cfg(windows)]
fn open_job(pgid: Pgid, access: u32) -> HANDLE {
    let name = job_name(pgid);
    // SAFETY: `name` is nul-terminated and outlives the call.
    unsafe { OpenJobObjectW(access, 0, name.as_ptr()) }
}

/// Creates the group's job, or opens it when it exists, and puts the leader in it. Failures are
/// ignored, as the group model above allows.
#[cfg(windows)]
fn assign_to_job(pgid: Pgid) {
    let name = job_name(pgid);
    // SAFETY: null attributes, and `name` is nul-terminated and outlives the call.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), name.as_ptr()) };
    if job.is_null() {
        return;
    }
    // SAFETY: OpenProcess takes no pointers; a null result is checked before use.
    let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pgid.0 as u32) };
    if !process.is_null() {
        // SAFETY: both handles are valid, and each is closed once below.
        unsafe {
            AssignProcessToJobObject(job, process);
            CloseHandle(process);
        }
    }
    // SAFETY: `job` is a valid handle, closed once.
    unsafe { CloseHandle(job) };
}

/// SIGKILLs every process in the group. A group that already exited (ESRCH) is the normal
/// case after a clean exit, so the result is ignored.
#[cfg(unix)]
pub fn kill_group(pgid: Pgid) {
    // SAFETY: killpg sends a signal and reads no memory.
    unsafe {
        libc::killpg(pgid.0, libc::SIGKILL);
    }
}

/// Terminates every process in the group's job. A group with no job is the normal case after a clean
/// exit, so the result is ignored.
#[cfg(windows)]
pub fn kill_group(pgid: Pgid) {
    let job = open_job(pgid, JOB_OBJECT_TERMINATE | JOB_OBJECT_QUERY);
    if job.is_null() {
        return;
    }
    // SAFETY: `job` is a valid handle, closed once.
    unsafe {
        TerminateJobObject(job, 1);
        CloseHandle(job);
    }
}

/// SIGTERM to one process: a stop for a process that has no group of its own.
#[cfg(unix)]
pub fn term_pid(pid: i32) {
    // SAFETY: kill sends a signal and reads no memory.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
}

/// SIGTERM to one process: a stop for a process that has no group of its own. Not sent off unix.
#[cfg(not(unix))]
pub fn term_pid(_pid: i32) {}

/// What one bounded wait on a group leader found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaderReap {
    /// This process waited the leader and it is gone. On Windows the leader has exited, or no
    /// process with its pid answers any more, which the old bool counted as reaped too.
    Reaped,
    /// The leader is not this process's child (ECHILD on Unix), so nothing here can wait it;
    /// whoever parented it owns the wait, and it is left alone.
    NotOurChild,
    /// The leader is this process's child and still running past the grace: SIGKILL is in
    /// flight but it has not exited yet. The caller registers it pending
    /// (`register_pending_leader`) so a later `drain_pending_leaders` waits it instead of the
    /// caller forgetting it as a zombie.
    StillRunning,
}

/// Leaders this process killed that outlived their reap grace. Registering is the whole
/// obligation: the set owns the wait from then on, so a caller may delete its record, untrack
/// its group, or drop its guard without losing the leader. `drain_pending_leaders` waits them.
static PENDING_LEADERS: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());

fn pending_leaders() -> MutexGuard<'static, BTreeSet<i32>> {
    PENDING_LEADERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Queues a killed leader that outlived its reap grace for a later drain. Safe to call from a
/// `Drop`: it only records the pid, never waits.
pub fn register_pending_leader(pgid: Pgid) {
    pending_leaders().insert(pgid.0);
}

/// Waits each pending leader that has exited, without blocking, and forgets it once it is reaped
/// or is no longer this process's child. Returns how many it forgot. Waits only named pids,
/// never `waitpid(-1)`, which would take the exit of a child another part of the process owns.
/// The daemon calls it at the start of every group reap pass (the daemon's
/// `group_reaper::reap`); a process with no reap pass lets its exit reparent the leaders to
/// init, which waits them there. On Windows there is no zombie state once handles close, so
/// the drain only confirms each exit before forgetting the pid.
pub fn drain_pending_leaders() -> usize {
    let mut pending = pending_leaders();
    let before = pending.len();
    pending.retain(|&pid| {
        Pgid::new(pid as u32).is_some_and(|pgid| try_reap_leader(pgid) == LeaderReap::StillRunning)
    });
    before - pending.len()
}

/// One non-blocking wait on a named leader.
#[cfg(unix)]
fn try_reap_leader(pgid: Pgid) -> LeaderReap {
    let mut status = 0;
    // SAFETY: waitpid reads only the pid and writes one status word.
    let reaped = unsafe { libc::waitpid(pgid.0, &mut status, libc::WNOHANG) };
    if reaped == pgid.0 {
        return LeaderReap::Reaped;
    }
    if reaped < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
        return LeaderReap::NotOurChild;
    }
    LeaderReap::StillRunning
}

/// One non-blocking check that a named leader has exited.
#[cfg(windows)]
fn try_reap_leader(pgid: Pgid) -> LeaderReap {
    // SAFETY: OpenProcess takes no pointers; a null result is checked before use.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pgid.0 as u32) };
    if process.is_null() {
        return LeaderReap::Reaped;
    }
    // SAFETY: `process` is a valid handle, closed once below.
    let exited = unsafe { WaitForSingleObject(process, 0) } == WAIT_OBJECT_0;
    // SAFETY: `process` is a valid handle, closed once.
    unsafe { CloseHandle(process) };
    if exited {
        LeaderReap::Reaped
    } else {
        LeaderReap::StillRunning
    }
}

/// Reaps a group leader this process spawned, poll-waiting at most `grace`. A tracked group's
/// leader is the process that started it, so the pid to wait on is the group id. A leader this
/// process did not parent answers ECHILD and is left alone. A live leader that ignores the
/// SIGKILL past the grace comes back `StillRunning`: the caller registers it pending
/// (`register_pending_leader`) and a later `drain_pending_leaders` waits it, so deleting its
/// record in the same pass no longer strands it as a zombie. Never called on a group whose
/// tokio `Child` handle is still alive and waiting, since its own `wait` is the reap.
#[cfg(unix)]
pub fn reap_leader(pgid: Pgid, grace: Duration) -> LeaderReap {
    let deadline = Instant::now() + grace;
    loop {
        match try_reap_leader(pgid) {
            LeaderReap::StillRunning if Instant::now() < deadline => {}
            outcome => return outcome,
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Waits at most `grace` for the group leader to exit. A leader already gone counts as reaped.
/// A leader still running past the grace comes back `StillRunning`, and the caller registers it
/// pending as on Unix, though Windows leaves no zombie once handles close, so the pending drain
/// there only confirms the exit before forgetting the pid.
#[cfg(windows)]
pub fn reap_leader(pgid: Pgid, grace: Duration) -> LeaderReap {
    // SAFETY: OpenProcess takes no pointers; a null result is checked before use.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pgid.0 as u32) };
    if process.is_null() {
        return LeaderReap::Reaped;
    }
    let millis = u32::try_from(grace.as_millis()).unwrap_or(u32::MAX);
    // SAFETY: `process` is a valid handle, closed once below.
    let exited = unsafe { WaitForSingleObject(process, millis) } == WAIT_OBJECT_0;
    // SAFETY: `process` is a valid handle, closed once.
    unsafe { CloseHandle(process) };
    if exited {
        LeaderReap::Reaped
    } else {
        LeaderReap::StillRunning
    }
}

/// SIGTERMs every process in the group, so each one's exit traps run. A group that already exited
/// is ignored, as in `kill_group`.
pub fn term_group(pgid: Pgid) {
    termed().insert(pgid.0);
    signal_group(pgid, libc::SIGTERM);
}

/// Owns a group's registry entry. Drop kills the group while the guard is armed.
pub struct GroupGuard {
    pgid: Pgid,
    hold: SharedHold,
    /// Who started the group, as `Started::lane`, kept so a re-track records the same. None when
    /// this process cannot tell.
    starter: Option<Option<String>>,
}

impl GroupGuard {
    pub fn track(pgid: Pgid) -> Self {
        Self::with_starter(pgid, Some(OWNER.try_with(|o| o.lane.clone()).ok()))
    }

    /// `track` for a group an earlier session or daemon image started. Who started it is what the
    /// table still holds, or else the lane adopting it, and is otherwise unknown: it is never
    /// recorded as a shell started outside a lane.
    pub fn adopt(pgid: Pgid) -> Self {
        let starter = recorded(pgid.0).or_else(|| OWNER.try_with(|o| Some(o.lane.clone())).ok());
        Self::with_starter(pgid, starter)
    }

    fn with_starter(pgid: Pgid, starter: Option<Option<String>>) -> Self {
        // A TERM sent to an earlier group that already ended leaves its id here; the id is new to
        // this guard, so the stale mark must not stop this group's stragglers from getting a TERM.
        termed().remove(&pgid.0);
        #[cfg(windows)]
        assign_to_job(pgid);
        register(pgid.0, starter.as_ref());
        Self { pgid, hold: SharedHold::default(), starter }
    }

    /// Ends the group. SIGTERM goes to every member, and any still alive after `grace` get
    /// SIGKILL. A child that outlives the shell keeps the group id alive, so this runs on every
    /// exit path, clean ones included. The id leaves the registry only once the group is gone,
    /// because after that the OS may reuse it.
    pub async fn stop_stragglers(&mut self, grace: Duration) {
        if self.end_if_released() {
            return;
        }
        // A group `term_group` already SIGTERMed gets only the grace before SIGKILL.
        let termed_already = termed().remove(&self.pgid.0);
        if group_alive(self.pgid) {
            if !termed_already {
                signal_group(self.pgid, libc::SIGTERM);
            }
            let step = poll_step(grace);
            let deadline = Instant::now() + grace;
            while group_alive(self.pgid) && Instant::now() < deadline {
                sleep(step).await;
            }
            if group_alive(self.pgid) && *self.hold() == Hold::Armed {
                kill_group(self.pgid);
            }
        }
        if self.end_if_released() {
            return;
        }
        // Nothing drives the leader's `wait` from here: it runs on whatever tokio task held the
        // guard. Reap only a leader nothing else owns: ECHILD falls through for one that does. A
        // leader still running past the grace registers pending, so the daemon's next reap pass
        // waits it. The reap polls with a blocking sleep, so it runs on the blocking pool.
        let pgid = self.pgid;
        let _ = tokio::task::spawn_blocking(move || {
            if reap_leader(pgid, Duration::from_millis(100)) == LeaderReap::StillRunning {
                register_pending_leader(pgid);
            }
        })
        .await;
        // Ended and untracked under one hold, so a concurrent re-track cannot outlast this.
        let mut hold = self.hold();
        *hold = Hold::Ended;
        untrack(self.pgid.0);
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        let was = std::mem::replace(&mut *self.hold(), Hold::Ended);
        if was == Hold::Armed {
            kill_group(self.pgid);
            // The SIGKILLed leader is our child; without the reap it is a Zombie holding a pid.
            // Drop cannot block past the grace, so a leader still running registers pending.
            if reap_leader(self.pgid, Duration::from_millis(100)) == LeaderReap::StillRunning {
                register_pending_leader(self.pgid);
            }
            untrack(self.pgid.0);
        }
    }
}

/// Enters a live group in the registry, its starter's attribution and the on-disk record.
fn register(pgid: i32, starter: Option<&Option<String>>) {
    release::released().remove(&pgid);
    tracked().insert(pgid);
    {
        let mut owners = owners();
        // Nothing reports the end of a released group, so its entry goes at a later start.
        owners.retain(|&id, entry| entry.released.is_none() || group_alive(Pgid(id)));
        match starter {
            Some(lane) => {
                owners.insert(pgid, Started { lane: lane.clone(), released: None });
            }
            None => {
                owners.remove(&pgid);
            }
        }
    }
    write_record(pgid, starter.is_some_and(Option::is_some));
}

/// Forgets a group once it is gone. The OS may reuse its id after this.
fn untrack(pgid: i32) {
    tracked().remove(&pgid);
    termed().remove(&pgid);
    owners().remove(&pgid);
    remove_record(pgid);
}

/// Whether any process still belongs to the group. EPERM means one does, under another user.
#[cfg(unix)]
fn group_alive(pgid: Pgid) -> bool {
    // SAFETY: signal 0 only checks that the group exists.
    if unsafe { libc::killpg(pgid.0, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(unix)]
fn signal_group(pgid: Pgid, signal: libc::c_int) {
    // SAFETY: killpg sends a signal and reads no memory.
    unsafe {
        libc::killpg(pgid.0, signal);
    }
}

/// Whether the group's job still has a live member. A group with no job has none.
#[cfg(windows)]
fn group_alive(pgid: Pgid) -> bool {
    let job = open_job(pgid, JOB_OBJECT_QUERY);
    if job.is_null() {
        return false;
    }
    // SAFETY: an all-zero accounting struct is valid, and the size passed is its own.
    let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `job` is a valid handle; the call writes at most the struct whose size it is given.
    let queried = unsafe {
        QueryInformationJobObject(
            job,
            JobObjectBasicAccountingInformation,
            (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            std::ptr::null_mut(),
        )
    } != 0;
    // SAFETY: `job` is a valid handle, closed once.
    unsafe { CloseHandle(job) };
    queried && info.ActiveProcesses > 0
}

/// Windows has no graceful group signal. Signal 0 is only a liveness probe, and any other signal ends
/// the group's job, so SIGTERM also ends the group here.
#[cfg(windows)]
fn signal_group(pgid: Pgid, signal: libc::c_int) {
    if signal != 0 {
        kill_group(pgid);
    }
}

/// SIGKILLs every group still tracked. Called before the process exits on a signal.
pub fn kill_all() {
    let pgids: Vec<i32> = tracked().iter().copied().collect();
    for pgid in pgids {
        kill_group(Pgid(pgid));
        remove_record(pgid);
    }
    flush_records();
}

/// SIGKILLs every tracked group that a lane owns (one tracked inside an `owned` scope) and removes
/// its record. The drain calls it after it cancels the lanes, before the forced exit: the drops that
/// would otherwise end these groups do not run there.
pub fn kill_lane_groups() {
    let pgids: Vec<i32> = group_owners().into_keys().collect();
    for pgid in pgids {
        kill_group(Pgid(pgid));
        remove_record(pgid);
    }
    flush_records();
}

/// The legacy marker older daemons set on a lane's shells and match on stop. New daemons no longer
/// export it to lanes because an older daemon's stop matches it alone and would stop another
/// daemon's lane of the same name; it is still read where sender identity comes from an older
/// daemon's lane.
pub const LANE_MARKER: &str = "FRANK_LANE_ID";

/// The environment name a new daemon's lane shells carry. A process that leaves its group (setsid)
/// keeps the environment it was started with, so this marker still finds it after the group kill
/// misses it. `stop_lane_processes` matches it together with `LANE_SCOPE_MARKER`.
pub const LANE_OWNER_MARKER: &str = "FRANK_LANE_OWNER";

/// The environment name carrying the owning daemon's scope. A lane's processes match only when
/// both this and `LANE_OWNER_MARKER` are present, so one daemon's stop cannot reach another
/// daemon's lane of the same name.
pub const LANE_SCOPE_MARKER: &str = "FRANK_LANE_SCOPE";

/// The environment name a lane's processes keep when a script drops every `FRANK_` variable so that a
/// `frank` it starts does not speak for the lane, which takes the two markers above with them. Its one
/// value holds both the lane and the daemon scope (`process_mark`). A process meant to outlive its
/// lane removes it.
pub const LANE_PROCESS_MARKER: &str = "LANE_PROCESS_OWNER";

/// The value of `LANE_PROCESS_MARKER`. A lane id has no `@`, so no two lanes share a value.
#[cfg(unix)]
fn process_mark(scope: &str, lane: &str) -> String {
    format!("{lane}@{scope}")
}

/// The directory, under the daemon's agent dir, that holds one owner token per lane.
const OWNER_DIR: &str = "frank-lane-owners";

/// The descriptor a lane's shells receive their owner token on. A child keeps an inherited
/// descriptor across exec, so every process the lane starts holds the token.
#[cfg(unix)]
const OWNER_FD: i32 = 63;

/// How often a stop checks whether its processes are gone: a twentieth of the grace, at least 1 ms
/// and at most 50 ms.
fn poll_step(grace: Duration) -> Duration {
    (grace / 20).clamp(Duration::from_millis(1), Duration::from_millis(50))
}

/// Why a process belongs to the lane.
#[derive(Clone, Copy)]
pub enum Rule {
    /// Its environment holds the lane's `LANE_PROCESS_OWNER=<lane>@<scope>` mark, or both its
    /// `FRANK_LANE_OWNER=<lane>` marker and its daemon scope's `FRANK_LANE_SCOPE=<scope>` marker.
    EnvMarker,
    /// It holds the lane's owner token open, the descriptor its shells inherit (`OWNER_FD`).
    OwnerToken,
    /// It descends, in the same process-table snapshot, from a process the lane matched.
    Descendant,
}

/// A process a stop signalled: who it was and which rule matched it. It holds no command line.
pub struct Stopped {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    pub rule: Rule,
}

impl Stopped {
    /// The daemon-log line for this process: one physical line, paths escaped with `{:?}`.
    pub fn log_line(&self, lane: &str) -> String {
        let (pid, ppid, pgid) = (self.pid, self.ppid, self.pgid);
        match &self.rule {
            Rule::EnvMarker => format!("lane {lane} stopped pid {pid} ppid {ppid} pgid {pgid} rule env-marker"),
            Rule::OwnerToken => format!("lane {lane} stopped pid {pid} ppid {ppid} pgid {pgid} rule owner-token"),
            Rule::Descendant => format!("lane {lane} stopped pid {pid} ppid {ppid} pgid {pgid} rule lane-child"),
        }
    }
}

/// Stops every live process a lane started: one whose environment carries its
/// `LANE_PROCESS_OWNER=<lane>@<scope>` mark, or both its `FRANK_LANE_OWNER=<lane>` marker and its
/// `FRANK_LANE_SCOPE=<scope>` daemon scope marker (all that a shell started before the mark has), or
/// that holds its owner token open (the token lives under the scope's own dir), and every descendant
/// of those in the same process-table snapshot. A released group (a `persist` service) and its
/// descendants are left running.
/// Descendants are included because a nested daemon's inner lane shells re-own their own token
/// (`FRANK_LANE_OWNER=lane-1`, their own owner file), so the outer lane's marker or token does not
/// match them. SIGTERM, then after `grace`, SIGKILL for any still alive. Returns the processes it
/// signalled with the rule that matched each, and whether every listing included the sweeping
/// process. An empty stop without that observation is not proof that nothing remains, so the owner
/// token is removed only with it.
#[cfg(unix)]
pub fn stop_lane_processes(scope: &str, lane: &str, grace: Duration) -> (Vec<Stopped>, bool) {
    let marker = format!("{LANE_OWNER_MARKER}={lane}");
    let scope_marker = format!("{LANE_SCOPE_MARKER}={scope}");
    let process_marker = format!("{LANE_PROCESS_MARKER}={}", process_mark(scope, lane));
    let token = owner_token_path(scope, lane);
    let (stopped, table_complete) =
        lane_descendants::collect(scope, lane, &marker, &scope_marker, &process_marker, &token);
    if stopped.is_empty() {
        if table_complete {
            remove_owner_token(scope, lane);
        }
        return (stopped, table_complete);
    }
    for signal in [libc::SIGTERM, libc::SIGCONT] {
        for s in &stopped {
            // SAFETY: kill sends a signal to one pid and reads no memory; SIGCONT delivers pending SIGTERM.
            unsafe { libc::kill(s.pid, signal); }
        }
    }
    let step = poll_step(grace);
    let deadline = Instant::now() + grace;
    while stopped.iter().any(|s| process_alive(s.pid)) && Instant::now() < deadline {
        std::thread::sleep(step);
    }
    for s in &stopped {
        if process_alive(s.pid) {
            // SAFETY: kill sends a signal to one pid and reads no memory.
            unsafe {
                libc::kill(s.pid, libc::SIGKILL);
            }
        }
    }
    if table_complete {
        remove_owner_token(scope, lane);
    }
    (stopped, table_complete)
}

/// Windows keeps lane processes in their group's job, which `kill_lane_groups` ends.
#[cfg(not(unix))]
pub fn stop_lane_processes(_scope: &str, _lane: &str, _grace: Duration) -> (Vec<Stopped>, bool) {
    (Vec::new(), true)
}

/// The lanes whose owner token in the daemon `scope` no live process needs: not in `busy`, and
/// `lane_rule` matches no process in one process-table snapshot. Empty when that snapshot misses this
/// process, since such a listing is not proof that nothing holds a token. It signals and removes nothing.
#[cfg(unix)]
pub fn unheld_owner_tokens(scope: &str, busy: &HashSet<String>) -> Vec<String> {
    let dir = Path::new(scope).join(OWNER_DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            eprintln!("frank-proc: reading {}: {error}", dir.display());
            return Vec::new();
        }
    };
    let mut lanes: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|lane| !busy.contains(lane))
        .collect();
    if lanes.is_empty() {
        return lanes;
    }
    let me = std::process::id() as i32;
    let table = crate::process_table::process_table();
    if !table.iter().any(|entry| entry.pid == me) {
        return Vec::new();
    }
    let scope_marker = format!("{LANE_SCOPE_MARKER}={scope}");
    lanes.retain(|lane| {
        let marker = format!("{LANE_OWNER_MARKER}={lane}");
        let process_marker = format!("{LANE_PROCESS_MARKER}={}", process_mark(scope, lane));
        let token = owner_token_path(scope, lane);
        !table.iter().any(|entry| {
            lane_rule(
                entry.pid,
                marker.as_bytes(),
                scope_marker.as_bytes(),
                process_marker.as_bytes(),
                &token,
            )
            .is_some()
        })
    });
    lanes
}

/// Windows lanes have no owner token.
#[cfg(not(unix))]
pub fn unheld_owner_tokens(_scope: &str, _busy: &HashSet<String>) -> Vec<String> {
    Vec::new()
}

/// The rule that puts the process in the lane, `None` when it does not belong: its environment
/// holds the lane's `LANE_PROCESS_OWNER=<lane>@<scope>` mark, or both the lane's
/// `FRANK_LANE_OWNER=<lane>` marker and its daemon scope's `FRANK_LANE_SCOPE=<scope>` marker, or it
/// holds the lane's owner token open. The old markers are required as a pair, and the mark names both,
/// because every daemon names its first lane `lane-1`, so a lane name alone would match another
/// daemon's lane. Entries are compared whole, so `lane-example` never matches `lane-example`. The token
/// covers macOS, where a system binary such as `/bin/sleep` hides its environment, and a process a
/// stranger started cannot hold a token the daemon opened for the lane.
fn lane_rule(
    pid: i32,
    marker: &[u8],
    scope_marker: &[u8],
    process_marker: &[u8],
    token: &std::path::Path,
) -> Option<Rule> {
    let (mut owner, mut scope) = (false, false);
    let marked = environ_any(pid, |entry| {
        owner |= entry == marker;
        scope |= entry == scope_marker;
        entry == process_marker || (owner && scope)
    });
    if marked {
        Some(Rule::EnvMarker)
    } else {
        holds_token(pid, token).then_some(Rule::OwnerToken)
    }
}

/// The owner token of `lane` in the daemon `scope`: a file the daemon opens for the lane and its
/// shells inherit. The scope is the daemon's agent dir and the token lives under it, because each
/// daemon names its first lane `lane-1`, so a token in a shared dir would collide across daemons.
/// The scope is already canonical, so this path equals the resolved path the kernel gives for a
/// holder's descriptor.
fn owner_token_path(scope: &str, lane: &str) -> PathBuf {
    Path::new(scope).join(OWNER_DIR).join(lane)
}

/// Opens the lane's owner token, creating it when the lane has none yet.
#[cfg(unix)]
fn owner_token_file(scope: &str, lane: &str) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(Path::new(scope).join(OWNER_DIR))?;
    std::fs::OpenOptions::new().create(true).append(true).open(owner_token_path(scope, lane))
}

/// Removes the owner token of `lane` in the daemon `scope` once no process needs it. A token that is
/// already gone is fine.
pub fn remove_owner_token(scope: &str, lane: &str) {
    let token = owner_token_path(scope, lane);
    match std::fs::remove_file(&token) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => eprintln!("frank-proc: removing {}: {error}", token.display()),
    }
}

/// Every process's command line followed by its environment, space separated, the text
/// `ps -axww -E -o command=` prints, read from the OS with no child process. A process whose
/// arguments may not be read (another user's, a zombie, a kernel thread) has no line, and a
/// process whose environment is hidden (macOS: an Apple-signed system program) has arguments only.
/// `None` when the listing fails or does not show this process, so a short listing never reads as
/// idle.
#[cfg(unix)]
pub fn command_lines() -> Option<Vec<String>> {
    let me = std::process::id() as i32;
    let mut saw_self = false;
    let lines: Vec<String> = crate::process_table::pids()
        .into_iter()
        .filter_map(|pid| {
            let mut line = crate::signal_sender::process_argv(pid)?.join(" ");
            environ_any(pid, |entry| {
                if !entry.is_empty() {
                    line.push(' ');
                    line.push_str(&String::from_utf8_lossy(entry));
                }
                false
            });
            saw_self |= pid == me;
            Some(line)
        })
        .collect();
    saw_self.then_some(lines)
}

/// Whether `hit` accepts any NUL-terminated string of the process's environment.
#[cfg(target_os = "linux")]
fn environ_any(pid: i32, hit: impl FnMut(&[u8]) -> bool) -> bool {
    proc_file(pid, "environ").is_ok_and(|bytes| bytes.split(|&b| b == 0).any(hit))
}

/// Whether the process holds `token` open, by its descriptors' links under `/proc/<pid>/fd`.
#[cfg(target_os = "linux")]
fn holds_token(pid: i32, token: &std::path::Path) -> bool {
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .is_ok_and(|fds| fds.flatten().any(|fd| std::fs::read_link(fd.path()).is_ok_and(|path| path == token)))
}

/// Reads one file under `/proc/<pid>/`.
#[cfg(target_os = "linux")]
pub fn proc_file(pid: i32, leaf: &str) -> std::io::Result<Vec<u8>> {
    std::fs::read(format!("/proc/{pid}/{leaf}"))
}

/// Whether `hit` accepts any NUL-terminated string of the process's environment. macOS reads the
/// KERN_PROCARGS2 block, whose environment follows the arguments. An Apple-signed system binary such
/// as `/bin/sleep` shows no environment there, so its block ends after argv and this reads false.
#[cfg(target_os = "macos")]
fn environ_any(pid: i32, hit: impl FnMut(&[u8]) -> bool) -> bool {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut len: libc::size_t = 0;
    // SAFETY: a null buffer asks sysctl only for the size it needs.
    if unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0)
    } != 0
    {
        return false;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` holds `len` bytes, the size sysctl reported.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || len < 4
    {
        return false;
    }
    buf.truncate(len);
    // Layout: argc (i32), the executable path, NUL padding, argc argument strings, then the environment.
    let argc = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]).max(0) as usize;
    let mut parts = buf[4..].split(|&b| b == 0);
    parts.next();
    parts
        .skip_while(|part| part.is_empty())
        .skip(argc)
        .any(hit)
}

/// Whether the process holds `token` open. proc_pidinfo lists its descriptors, and proc_pidfdinfo
/// with PROC_PIDFDVNODEPATHINFO names each vnode's path. That flavor is not in the libc crate, so its
/// layout is written here: `struct vnode_fdinfowithpath` is a 24-byte proc_fileinfo, then a 152-byte
/// vnode_info, then the MAXPATHLEN path.
#[cfg(target_os = "macos")]
fn holds_token(pid: i32, token: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
    const FILE_INFO_BYTES: usize = 24;
    const VNODE_INFO_BYTES: usize = 152;
    const MAXPATHLEN: usize = 1024;
    const INFO_BYTES: usize = FILE_INFO_BYTES + VNODE_INFO_BYTES + MAXPATHLEN;
    let size = std::mem::size_of::<libc::proc_fdinfo>();
    // SAFETY: a null buffer asks proc_pidinfo only for the descriptor count it needs.
    let need = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if need <= 0 {
        return false;
    }
    let mut fds = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; need as usize / size];
    // SAFETY: `fds` holds `need` bytes, the size proc_pidinfo reported.
    let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), need) };
    if got <= 0 {
        return false;
    }
    fds.truncate(got as usize / size);
    let mut buf = vec![0u8; INFO_BYTES];
    fds.iter().filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32).any(|fd| {
        // SAFETY: `buf` holds INFO_BYTES bytes, the size PROC_PIDFDVNODEPATHINFO fills.
        let got = unsafe {
            libc::proc_pidfdinfo(pid, fd.proc_fd, PROC_PIDFDVNODEPATHINFO, buf.as_mut_ptr().cast(), INFO_BYTES as libc::c_int)
        };
        if got as usize != INFO_BYTES {
            return false;
        }
        let path = buf[FILE_INFO_BYTES + VNODE_INFO_BYTES..].split(|&b| b == 0).next().unwrap_or_default();
        std::path::Path::new(std::ffi::OsStr::from_bytes(path)) == token
    })
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn environ_any(_pid: i32, _hit: impl FnMut(&[u8]) -> bool) -> bool {
    false
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn holds_token(_pid: i32, _token: &std::path::Path) -> bool {
    false
}

/// Starts the shell in a session of its own, so it leads the process group `kill_group` reaches.
/// This matches Node's `detached: true`. A non-zero `proc_headroom` caps the shell's soft process
/// limit at the hard limit less that many, so a runaway fork loop fails while that many processes
/// are still free below the hard limit. Zero sets no cap. Only the soft limit moves; the hard
/// limit is kept as the parent has it, so a detached process started from the shell does not
/// inherit a lowered hard limit.
/// The child could raise the soft limit again, so this guards against runaway loops, not a sandbox.
/// A non-zero `tool_nice` sets the child's nice level, and on macOS also the Darwin background
/// policy, which is what `taskpolicy -b` sets; without the policy a macOS nice level does not slow
/// a busy machine. Only a lane's spawns get either: `tool_nice_for` turns the level into 0 for any
/// other caller.
///
/// `spec` carries the program, arguments, environment changes and working directory only: stdio set
/// on it is lost and `env_clear` cannot be read back. Set those and everything else on the returned
/// command. With an exec helper (`exec_helper::init`) the command posix_spawns the helper in a group
/// of its own, and the helper makes the session before it execs the program under the same pid;
/// without one it forks with a `pre_exec` step. A program that is missing returns ENOENT here, and
/// one that cannot be executed EACCES, when the helper is used; otherwise the spawn returns them.
#[cfg(unix)]
pub fn new_session(
    mut spec: std::process::Command,
    proc_headroom: u64,
    tool_nice: u8,
) -> std::io::Result<tokio::process::Command> {
    let limit = proc_limit(proc_headroom);
    let nice = tool_nice_for(tool_nice, in_lane());
    let mut token = None;
    if let Ok(owner) = OWNER.try_with(|o| o.clone()) {
        spec.env(LANE_OWNER_MARKER, &owner.lane);
        spec.env(LANE_SCOPE_MARKER, &owner.scope);
        spec.env(LANE_PROCESS_MARKER, process_mark(&owner.scope, &owner.lane));
        match owner_token_file(&owner.scope, &owner.lane) {
            Ok(file) => token = Some((file, owner_token_path(&owner.scope, &owner.lane))),
            Err(error) => eprintln!("frank-proc: lane {} owner token: {error}", owner.lane),
        }
    }
    if let Some(helper) = crate::exec_helper::helper() {
        // The helper opens the token by path, so no descriptor here can leak into another child.
        return helper_command(helper, &spec, limit, nice, token.map(|(_, path)| path));
    }
    let token = token.map(|(file, _)| file);
    let mut command = tokio::process::Command::from(spec);
    // SAFETY: `lead_session` and `set_up_child` run in the forked child before exec, touch only that
    // child's state, are async-signal-safe and allocate nothing.
    unsafe {
        command.pre_exec(move || {
            use std::os::fd::AsRawFd;
            lead_session()?;
            set_up_child(token.as_ref().map(AsRawFd::as_raw_fd), limit, nice)
        });
    }
    Ok(command)
}

/// Sets close-on-exec on every descriptor from 3 up except `OWNER_FD`, so exec drops what this
/// process inherited or holds. It marks and does not close, since std reports a failed exec through
/// a pipe that must stay open until then. Async-signal-safe and allocation free.
#[cfg(unix)]
fn mark_close_on_exec() {
    // One system call per range; a kernel without it, or without its flag, fails and gets the loop.
    #[cfg(target_os = "linux")]
    {
        let owner = OWNER_FD as libc::c_uint;
        let marked = [(3, owner - 1), (owner + 1, libc::c_uint::MAX)].into_iter().all(|(first, last)| {
            // SAFETY: close_range reads no memory, and with this flag it only sets descriptor flags.
            unsafe { libc::syscall(libc::SYS_close_range, first, last, libc::CLOSE_RANGE_CLOEXEC) == 0 }
        });
        if marked {
            return;
        }
    }
    // macOS has no close_range, so it lists its own descriptors. A full buffer may have cut the list.
    #[cfg(target_os = "macos")]
    {
        let mut fds = [libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; 4096];
        let size = std::mem::size_of_val(&fds) as libc::c_int;
        // SAFETY: proc_pidinfo writes at most `size` bytes into `fds`.
        let got = unsafe {
            libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), size)
        };
        if got > 0 && got < size {
            let count = got as usize / std::mem::size_of::<libc::proc_fdinfo>();
            fds.iter().take(count).for_each(|fd| mark_fd_close_on_exec(fd.proc_fd));
            return;
        }
    }
    // SAFETY: getdtablesize takes no arguments and reads no memory.
    let end = unsafe { libc::getdtablesize() };
    (3..end).for_each(mark_fd_close_on_exec);
}

/// Sets close-on-exec on one descriptor, leaving stdio and `OWNER_FD` alone. A number that names no
/// open descriptor fails with EBADF, which is ignored.
#[cfg(unix)]
fn mark_fd_close_on_exec(fd: std::os::fd::RawFd) {
    if fd >= 3 && fd != OWNER_FD {
        // SAFETY: F_SETFD only sets the descriptor's flags.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
}

/// What a new child does to itself before it execs: it marks every descriptor from 3 up except
/// `OWNER_FD` close-on-exec, copies the lane's owner token to `OWNER_FD` and takes its process limit
/// and priority. An `OWNER_FD` it already holds reaches the program even with no token.
/// Async-signal-safe and allocation free, since the `pre_exec` path runs it in a forked child.
#[cfg(unix)]
pub(crate) fn set_up_child(
    token: Option<std::os::fd::RawFd>,
    limit: Option<libc::rlimit>,
    nice: u8,
) -> std::io::Result<()> {
    mark_close_on_exec();
    // SAFETY: every call changes only the calling process and reads at most `rlimit`, a local.
    unsafe {
        if let Some(token) = token {
            // The copy has no close-on-exec flag, so the shell and everything it starts keep it. A
            // token already on that descriptor has the flag, which dup2 onto itself would not clear.
            let kept = if token == OWNER_FD {
                libc::fcntl(OWNER_FD, libc::F_SETFD, 0)
            } else {
                libc::dup2(token, OWNER_FD)
            };
            if kept == -1 {
                return Err(std::io::Error::last_os_error());
            }
        }
        if let Some(rlimit) = limit
            && libc::setrlimit(libc::RLIMIT_NPROC, &rlimit) == -1
        {
            return Err(std::io::Error::last_os_error());
        }
        if nice > 0 {
            if libc::setpriority(libc::PRIO_PROCESS, 0, i32::from(nice)) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            #[cfg(target_os = "macos")]
            if libc::setpriority(libc::PRIO_DARWIN_PROCESS, 0, libc::PRIO_DARWIN_BG) == -1 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// The command that runs `spec` through the exec helper. `process_group(0)` makes std posix_spawn the
/// helper as a group leader, so `kill(-pid)` reaches it as soon as the spawn returns.
#[cfg(unix)]
fn helper_command(
    helper: &Path,
    spec: &std::process::Command,
    limit: Option<libc::rlimit>,
    nice: u8,
    token: Option<PathBuf>,
) -> std::io::Result<tokio::process::Command> {
    use std::os::unix::process::CommandExt;

    check_program(spec)?;
    let mut command = std::process::Command::new(helper);
    command.arg(crate::exec_helper::MARKER);
    match limit {
        Some(limit) => command.arg(limit.rlim_cur.to_string()).arg(limit.rlim_max.to_string()),
        None => command.args(["-", "-"]),
    };
    command
        .arg(nice.to_string())
        .arg(token.unwrap_or_default())
        .arg(spec.get_program())
        .args(spec.get_args())
        .process_group(0);
    for (name, value) in spec.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    if let Some(dir) = spec.get_current_dir() {
        command.current_dir(dir);
    }
    Ok(command.into())
}

/// Fails as exec would for `spec`'s program, which the helper could only report as an exit code. A
/// name with a `/` is taken from the child's working directory, any other from the child's `PATH`.
/// A missing program is ENOENT; one that is a directory or not executable is EACCES.
#[cfg(unix)]
fn check_program(spec: &std::process::Command) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let program = spec.get_program();
    let cwd = spec.get_current_dir().unwrap_or(Path::new(""));
    if program.as_bytes().contains(&b'/') {
        return check_executable(&cwd.join(program));
    }
    let missing = || std::io::Error::from_raw_os_error(libc::ENOENT);
    if program.is_empty() {
        return Err(missing());
    }
    let path = match spec.get_envs().find(|(name, _)| *name == "PATH") {
        Some((_, value)) => value.map(std::ffi::OsStr::to_os_string),
        None => std::env::var_os("PATH"),
    };
    let path = path.unwrap_or_else(|| "/usr/bin:/bin".into());
    let mut denied = false;
    for dir in std::env::split_paths(&path) {
        match check_executable(&cwd.join(dir).join(program)) {
            Ok(()) => return Ok(()),
            Err(error) => denied |= error.raw_os_error() == Some(libc::EACCES),
        }
    }
    Err(if denied { std::io::Error::from_raw_os_error(libc::EACCES) } else { missing() })
}

#[cfg(unix)]
fn check_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    if std::fs::metadata(path)?.is_dir() {
        return Err(std::io::Error::from_raw_os_error(libc::EACCES));
    }
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `path` is nul-terminated and outlives the call.
    if unsafe { libc::access(path.as_ptr(), libc::X_OK) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Makes the calling process a session leader. Only for a child before it execs: a `pre_exec`
/// closure, or the exec helper.
#[cfg(unix)]
pub fn lead_session() -> std::io::Result<()> {
    // SAFETY: `setsid` takes no arguments and touches only the calling child's session.
    if unsafe { libc::setsid() } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// `winbase.h` CREATE_NEW_PROCESS_GROUP: the child starts a process group of its own.
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Starts the command in a process group of its own, which is what `new_session` gives a Unix
/// shell. Windows has no RLIMIT_NPROC, so `_proc_headroom` sets no cap here.
#[cfg(windows)]
pub fn new_session(
    spec: std::process::Command,
    _proc_headroom: u64,
    _tool_nice: u8,
) -> std::io::Result<tokio::process::Command> {
    let mut command = tokio::process::Command::from(spec);
    command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    Ok(command)
}

/// Windows has no session leader. The group's job is assigned by `GroupGuard::track`.
#[cfg(windows)]
pub fn lead_session() -> std::io::Result<()> {
    Ok(())
}

/// Lowers a spawned child's priority the way `new_session`'s child does: nice `level` when it is
/// above 0, and on macOS the Darwin background policy too. It runs after spawn because portable_pty
/// has no pre_exec hook, so the child runs at normal priority for the instant between spawn and this
/// call. Errors are ignored: a child that cannot be reniced still runs.
#[cfg(unix)]
pub fn lower_child_priority(pid: u32, level: u8) {
    if level == 0 {
        return;
    }
    // SAFETY: setpriority reads no memory; it changes the scheduling of one process.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, i32::from(level));
        #[cfg(target_os = "macos")]
        libc::setpriority(
            libc::PRIO_DARWIN_PROCESS,
            pid as libc::id_t,
            libc::PRIO_DARWIN_BG,
        );
    }
}

/// Windows has no nice level here, so a lane's pty child keeps normal priority.
#[cfg(windows)]
pub fn lower_child_priority(_pid: u32, _level: u8) {}

/// The RLIMIT_NPROC a shell gets: the hard limit less `headroom` as the soft limit, never above
/// the soft limit already in force. The hard limit is carried over unchanged. It does not depend
/// on how many processes run when the shell starts, so growth elsewhere cannot strand a shell
/// below that limit. `None` when `headroom` is 0, when it is not below the hard limit, or when
/// the limit cannot be read.
#[cfg(unix)]
fn proc_limit(headroom: u64) -> Option<libc::rlimit> {
    if headroom == 0 {
        return None;
    }
    let mut current = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes only into the struct passed to it.
    if unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut current) } != 0 {
        return None;
    }
    let soft = current
        .rlim_max
        .checked_sub(headroom)
        .filter(|value| *value > 0)?;
    Some(libc::rlimit {
        rlim_cur: soft.min(current.rlim_cur),
        rlim_max: current.rlim_max,
    })
}

