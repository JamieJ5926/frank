//! Spawning the daemon and waiting until it is ready.
//!
//! One definition for every caller: `frank daemon start` now, chat, the task tool and the panel in
//! later PRs. The spawner takes the startup lock, so two starts at the same instant leave one
//! daemon, starts it detached from the caller (double fork), and never stops a daemon that already serves: it adopts the daemon that answers whatever build it runs, and `frank daemon restart` is the only command that replaces one.
//!
//! Source: old Frank `crates/frank_chat/src/daemon_spawn.rs` (137 lines) and `daemon_child.rs`
//! (111) for the startup lock, the `setsid` detach, the ready poll and the build comparison.
//! Reshaped: the sibling `frank-daemon` binary is spawned with flags, not a `frank __daemon-run`
//! re-exec v2 does not have, and the socket, lock and log paths come from `daemon.dir`.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use frank_fs::durable_write::durable_write;
use frank_rpc::client::{ClientError, UnixClient};
use frank_rpc::daemon::{DaemonPaths, FileLock, Limits, StateWord, read_record, stop_marker};
use frank_rpc::protocol::{DaemonStatus, ErrorCode};

use crate::daemon_stop;

/// Why a start failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    Failed(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self::Failed(reason) = self;
        f.write_str(reason)
    }
}

impl std::error::Error for StartError {}

impl From<String> for StartError {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

/// What a start found or left behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub pid: u32,
    pub socket: PathBuf,
    pub build: String,
    /// True when a daemon was already serving and nothing was spawned.
    pub already: bool,
}

/// What a foreground start found or started.
pub enum ForegroundStart {
    /// A daemon already serves; nothing was spawned.
    AlreadyRunning { pid: u32, build: String },
    /// The child is the daemon, with this process's stdio.
    Started {
        pid: u32,
        socket: PathBuf,
        child: Child,
    },
}

/// What a stop left behind. The pid it stopped is always named. A client with `daemon.autoStart`
/// on starts a daemon the moment none answers, so a stop can find a different daemon already
/// serving, and it says so instead of waiting out the drain for a lock that daemon holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stopped {
    /// The lock was free on a poll. A client may have taken it again in the gap before the
    /// next one; the line this prints still names the pid that stopped.
    Gone { pid: u32 },
    /// A daemon other than the one this stop ended now holds the lock and answers.
    Serving {
        stopped: u32,
        pid: u32,
        build: String,
    },
}

impl Stopped {
    /// The pid this stop ended, whichever way the directory was left.
    pub fn stopped(&self) -> u32 {
        match self {
            Self::Gone { pid } | Self::Serving { stopped: pid, .. } => *pid,
        }
    }
}

/// How a stop ends the work the daemon holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// Let the admitted work finish, for at most `daemon.drainSecs`, then cancel what is left.
    /// `frank daemon stop` and `/daemon stop` promise this, so a plain stop drains.
    Drain,
    /// Leave the running lanes to the daemon the caller starts next: refuse new work and exit at
    /// once, so every lane keeps its `Running` row and the next daemon continues it from its
    /// transcript. A restart is this, because a lane is a model API loop and outlives the daemon.
    Handover,
}

const POLL_MS: u64 = 25;

/// How often the ready poll and the lock retry look again.
pub(crate) const POLL: Duration = Duration::from_millis(POLL_MS);

/// How many milliseconds one connect-and-status probe may take before it counts as no answer.
const PROBE_TIMEOUT_MS: u64 = 500;

/// How long one connect-and-status probe may take before it counts as no answer.
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(PROBE_TIMEOUT_MS);
/// The words a start's error carries when its daemon is alive but has not answered within the
/// start timeout. The daemon keeps starting, so a caller may wait for it instead of failing.
pub(crate) const NOT_READY: &str = "did not become ready";
/// The start of `lock_startup`'s timeout error: another launcher still holds the startup lock.
pub(crate) const STARTUP_LOCK_BUSY: &str = "daemon startup lock ";

/// How long a handover ask may take before the caller drains the daemon instead. The ask is two
/// records on a local socket, so a daemon that has not answered by now is not going to.
const HANDOVER_ASK: Duration = Duration::from_secs(2);

/// The daemon's status, or `None` when nothing answers on `socket`.
pub async fn probe(socket: &Path) -> Option<DaemonStatus> {
    let future = async {
        let mut client = UnixClient::connect(socket).await.ok()?;
        client.status().await.ok()
    };
    tokio::time::timeout(PROBE_TIMEOUT, future)
        .await
        .ok()
        .flatten()
}

/// True when a client that needs a daemon must start one: nothing answers. A daemon that answers is
/// used as it stands whatever build it runs; only `frank daemon restart` replaces one. The panel
/// feed asks the same question when it keeps a daemon running.
pub fn start_due(answering: Option<&DaemonStatus>) -> bool {
    answering.is_none()
}

/// A daemon that holds the lifetime lock, whatever protocol or build it speaks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    pub build: String,
    /// A stop is finishing its running work; it admits no new connection and exits when done.
    pub draining: bool,
}

/// The daemon holding the lifetime lock, found without a socket call: a daemon built on another
/// protocol refuses this client's hello, so neither a probe nor a stop can reach it. The lock
/// proves a daemon is alive and the activation record names its pid and build, and both formats
/// predate every protocol bump.
pub fn holder(paths: &DaemonPaths) -> Option<Holder> {
    let record = read_record(paths)?;
    if record.state == StateWord::Stopped || !pid_alive(record.pid) || !lock_held(paths) {
        return None;
    }
    Some(Holder {
        pid: record.pid,
        build: record.build,
        draining: record.state == StateWord::Draining,
    })
}

/// The installed-binary check. The binary registers it once, before any command, with
/// `set_installed_check`; the old installed-binary check is not lifted into this crate.
pub type InstalledCheck = fn(action: &str, build: &str, twin: &str, agent_dir: &Path) -> Result<(), String>;

static INSTALLED_CHECK: OnceLock<InstalledCheck> = OnceLock::new();

pub fn set_installed_check(check: InstalledCheck) -> bool {
    INSTALLED_CHECK.set(check).is_ok()
}

/// The installed-binary guard for a command this process runs against its own agent dir.
fn guard_installed(action: &str, twin: &str) -> Result<(), String> {
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)
        .map_err(|error| format!("load config: {error:#}"))?;
    let agent_dir =
        frank_config::app::process_agent_dir(&app).map_err(|error| format!("{error:#}"))?;
    let Some(check) = INSTALLED_CHECK.get() else {
        return Err("the installed-binary check is not registered; call daemon_spawn::set_installed_check before any daemon command".to_string());
    };
    check(action, frank_rpc::daemon::build_id().sha, twin, &agent_dir)
}

/// Refuses a stop or a session command from a binary that is not the installed one at the same
/// build, and names the daemon dir it would act on.
pub fn ensure_installed(action: &str, paths: &DaemonPaths) -> Result<(), String> {
    guard_installed(action, "frank").map_err(|error| {
        format!(
            "{error}\n  daemon dir: {}\n  to act on a scratch daemon, set FRANK_CODING_AGENT_DIR and HOME to a scratch agent dir and home with no installed binary",
            paths.dir().display()
        )
    })
}

fn lock_held(paths: &DaemonPaths) -> bool {
    matches!(
        FileLock::try_exclusive(&paths.lock()),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    )
}

/// True while a daemon is reloading itself: its record is `Pending` and the pid it names runs. A
/// lane verb rides out a connection cut for as long as this holds.
pub fn reload_in_flight(paths: &DaemonPaths) -> bool {
    read_record(paths)
        .is_some_and(|record| record.state == StateWord::Pending && pid_alive(record.pid))
}

fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists; it delivers nothing.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Stop the daemon `pid` with SIGTERM, then wait up to `timeout` for it to release the lifetime
/// lock. The daemon drains itself on SIGTERM and refuses new connections at once, so a start during
/// the drain waits for it and does not adopt it. A pid this process may not signal (`EPERM`, as
/// for a daemon run by another user) is asked over its socket instead: the wire `stop` op drives
/// the same drain. The wire `stop` op cut running turns off on builds before they drained, so a
/// replacement still asks for a handover over the socket rather than a stop.
pub(crate) async fn stop_pid(
    paths: &DaemonPaths,
    pid: u32,
    timeout: Duration,
) -> Result<Stopped, String> {
    match daemon_stop::kill_pid(pid, libc::SIGTERM) {
        daemon_stop::Signal::Sent => {}
        daemon_stop::Signal::Denied(error) => {
            daemon_stop::ask_stop(&paths.socket(), pid)
                .await
                .map_err(|reason| format!("{error}; {reason}"))?;
        }
        daemon_stop::Signal::Failed(error) => return Err(error),
    }
    wait_released(paths, pid, timeout).await
}

/// How often a waiting foreground start looks again. It can wait for days, so it reacts to a stop,
/// a crash or a successor up to this much late.
const EXIT_POLL: Duration = Duration::from_secs(1);

/// Wait while the daemon `pid` that a foreground start found running holds the lifetime lock or is
/// reloading (a reload drops the lock across its exec and keeps the pid), then
/// say whether it stopped on request: its activation record reads `stopped` under its own pid. The
/// lock is released when the process dies, so the wait ends on a reused pid too. A record that names
/// another pid means a successor took over, and the caller exits non-zero to re-adopt it. A kill or
/// a crash leaves the record at its last state, so the caller exits non-zero and a service manager restarts.
pub(crate) async fn wait_for_exit(paths: &DaemonPaths, pid: u32) -> bool {
    while lock_held(paths) || reload_in_flight(paths) {
        if read_record(paths).is_some_and(|record| record.pid != pid) {
            return false;
        }
        tokio::time::sleep(EXIT_POLL).await;
    }
    read_record(paths).is_some_and(|record| record.pid == pid && record.state == StateWord::Stopped)
}

/// Wait up to `timeout` for `pid` to release the lifetime lock. A different daemon that takes the
/// lock in that gap is reported as serving: a chat with `daemon.autoStart` on starts one the
/// moment this one stops answering, and that daemon's lock is not the one this stop is waiting on.
pub(crate) async fn wait_released(
    paths: &DaemonPaths,
    pid: u32,
    timeout: Duration,
) -> Result<Stopped, String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !lock_held(paths) {
            return Ok(Stopped::Gone { pid });
        }
        if let Some(holder) = holder(paths)
            && holder.pid != pid
            && !holder.draining
        {
            let serving = probe(&paths.socket())
                .await
                .filter(|status| status.pid == holder.pid);
            if let Some(status) = serving {
                return Ok(Stopped::Serving {
                    stopped: pid,
                    pid: status.pid,
                    build: status.build,
                });
            }
        }
        tokio::time::sleep(POLL).await;
    }
    Err(format!(
        "daemon pid {pid} still holds {} after {}s",
        paths.lock().display(),
        timeout.as_secs()
    ))
}

/// Wait up to `timeout` for the draining daemon `pid` to finish its work and exit. A start in the
/// meantime finds the lock held and cannot serve, so the wait is bounded like the start's other
/// waits: a handover successor exits at once, and a drain that outlives the budget is reported
/// rather than waited out for `daemon.drainSecs`.
pub(crate) async fn wait_drained(
    paths: &DaemonPaths,
    pid: u32,
    timeout: Duration,
) -> Result<(), String> {
    frank_runtime::runtime::setup::emit_warning(&format!(
        "frank: daemon pid {pid} is draining its running work; waiting up to {}s for it to exit",
        timeout.as_secs()
    ));
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match holder(paths) {
            Some(holder) if holder.draining && holder.pid == pid => {}
            _ => return Ok(()),
        }
        tokio::time::sleep(POLL).await;
    }
    Err(format!(
        "daemon pid {pid} was still draining after {}s",
        timeout.as_secs()
    ))
}

/// What the handover ask found on the socket.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HandoverAsk {
    /// The daemon names the `handover` capability and took it.
    Took,
    /// The daemon answered but names no `handover` capability, which is every build before
    /// minor 2: the caller drains it with SIGTERM instead.
    NoCapability,
    /// The socket serves another pid than the one this stop is ending. A successor took over in
    /// the gap between the probe and the ask, and this stop must neither ask it nor signal it:
    /// a stop targets the pid it found, never the successor.
    NotTarget,
    /// Nothing answered a step of the ask in time.
    NoAnswer,
    /// The daemon refused the ask; the caller must not retry or signal it.
    Refused(String),
}

/// Ask the daemon on `socket` to hand its running lanes to the daemon that starts next and exit at
/// once. The ask is bound to `pid`: the connection reads the daemon's status first, and a daemon
/// that answers under another pid is never asked.
async fn ask_handover(socket: &Path, pid: u32) -> HandoverAsk {
    let Ok(mut client) = UnixClient::connect(socket).await else {
        return HandoverAsk::NoAnswer;
    };
    let status = match tokio::time::timeout(PROBE_TIMEOUT, client.status()).await {
        Ok(Ok(status)) => status,
        Ok(Err(ClientError::Daemon {
            code: Some(ErrorCode::VersionMismatch),
            ..
        })) => {
            // A daemon on another protocol major refuses every hello and can never answer the
            // ask, so the caller drains it at once instead of retrying to the budget.
            return HandoverAsk::NoCapability;
        }
        _ => return HandoverAsk::NoAnswer,
    };
    if status.pid != pid {
        return HandoverAsk::NotTarget;
    }
    let build = frank_rpc::daemon::build_id().sha;
    match tokio::time::timeout(HANDOVER_ASK, client.handover(build)).await {
        Ok(Ok(true)) => HandoverAsk::Took,
        Ok(Ok(false)) => HandoverAsk::NoCapability,
        Ok(Err(ClientError::Daemon { message, .. })) => HandoverAsk::Refused(message),
        _ => HandoverAsk::NoAnswer,
    }
}

/// Stop `pid`, handing its lanes to the daemon that follows whenever it takes the handover op, and
/// draining it otherwise. The ask is retried while `pid` lives and holds the lock: a daemon that
/// just took a handover, or is loading the sessions and lanes it resumed, can stay silent for
/// seconds, and the SIGTERM fallback sets it draining for `daemon.drainSecs` while every
/// reconnecting client waits the drain out. A stop signals `pid` only when the daemon names no
/// `handover` capability, or when the whole budget is out with the daemon still unresponsive. A
/// refused ask ends the stop at once with the daemon's refusal, without a retry or a signal.
async fn stop_handover_or_drain(
    paths: &DaemonPaths,
    pid: u32,
    timeout: Duration,
) -> Result<Stopped, String> {
    let deadline = Instant::now() + timeout;
    let mut said_retry = false;
    loop {
        match ask_handover(&paths.socket(), pid).await {
            HandoverAsk::Took => return wait_released(paths, pid, timeout).await,
            HandoverAsk::NoCapability => return stop_pid(paths, pid, timeout).await,
            HandoverAsk::Refused(message) => return Err(message),
            HandoverAsk::NotTarget | HandoverAsk::NoAnswer => {}
        }
        if !pid_alive(pid) || !lock_held(paths) {
            // The pid is gone or has let the lock go, and a successor may serve the socket
            // already. Signaling a gone pid is a no-op, and wait_released names whoever holds the
            // lock now.
            return stop_pid(paths, pid, timeout).await;
        }
        if !said_retry {
            said_retry = true;
            frank_runtime::runtime::setup::emit_warning(&format!(
                "frank: daemon pid {pid} did not answer the handover ask; retrying while it lives"
            ));
        }
        if Instant::now() >= deadline {
            return stop_pid(paths, pid, timeout).await;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Drain the daemon on `paths` and wait up to `timeout` for it to go. The daemon is found by its
/// answer on the socket, or by the lock and activation record when it does not answer, on another
/// protocol or hung. The daemon drains itself on SIGTERM and refuses new connections at once, so a
/// start during the drain waits for it and does not adopt it. Returns what the stop left, or
/// `None` when nothing ran.
pub async fn stop_running(
    paths: &DaemonPaths,
    stop: Stop,
    timeout: Duration,
) -> Result<Option<Stopped>, String> {
    if let Some(refusal) = scratch_refusal(std::env::var_os(SCRATCH_ENV).as_deref(), paths.dir()) {
        return Err(refusal);
    }
    let stopped = match stop {
        Stop::Drain => {
            ensure_installed("stop the daemon", paths)?;
            let Some(pid) = serving_pid(paths).await else {
                return Ok(None);
            };
            stop_pid(paths, pid, timeout).await
        }
        Stop::Handover => {
            guard_installed("hand over the daemon", "frank")?;
            let Some(pid) = serving_pid(paths).await else {
                return Ok(None);
            };
            stop_handover_or_drain(paths, pid, timeout).await
        }
    };
    stopped.map(Some)
}

/// The pid of the daemon that serves `paths`, answering on the socket or holding the lock. `None`
/// when no daemon runs.
async fn serving_pid(paths: &DaemonPaths) -> Option<u32> {
    match probe(&paths.socket()).await {
        Some(status) => Some(status.pid),
        None => holder(paths).map(|holder| holder.pid),
    }
}

/// A daemon that holds the lifetime lock but missed the probe: it is serving on a slow loop or
/// still starting. Waiting for its ready record adopts it instead of spawning a second daemon
/// that can only exit `another daemon already serves`. `Ok(None)` when the holder was draining
/// and is gone now, so the caller spawns its own daemon.
async fn adopt_or_wait(paths: &DaemonPaths, timeout: Duration) -> Result<Option<Holder>, String> {
    let Some(holder) = holder(paths) else {
        return Ok(None);
    };
    if holder.draining {
        wait_drained(paths, holder.pid, timeout).await?;
        return Ok(None);
    }
    wait_ready(paths, holder.pid, timeout, &mut Liveness::Pid, false).await?;
    Ok(Some(holder))
}

/// What a start finds on the socket before it runs a daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Existing {
    /// Nothing serves the socket.
    None,
    /// A daemon serves the socket, whatever its build.
    Running { pid: u32, build: String },
}

/// Settle whatever serves the directory: adopt the daemon that answers or holds the lifetime lock,
/// whatever build it runs. A start never stops a running daemon; `frank daemon restart` is the
/// explicit way to replace one.
pub async fn settle_existing(
    paths: &DaemonPaths,
    timeout: Duration,
) -> Result<Existing, StartError> {
    let status = probe(&paths.socket()).await;
    if let Some(holder) = holder(paths)
        && holder.draining
    {
        wait_drained(paths, holder.pid, timeout).await?;
        return Ok(Existing::None);
    }
    Ok(match status {
        Some(status) => Existing::Running {
            pid: status.pid,
            build: status.build,
        },
        None => Existing::None,
    })
}

/// Rolls back a reload whose new build did not reach ready by its deadline and then exited, or
/// never came up. Under the startup lock, and only when all of these hold: the record is `Pending`
/// or `Failed` with a `ready_by_ms` that `now_ms` has passed; its pid is dead and the lifetime lock
/// is free; the reload did not replace the same build (a same-build reload keeps starting, see
/// `expire_stuck_reload`); and `bin_dir/frank-daemon` still reports the `reload_build` the record
/// names, so an update that already replaced the failed build is never reverted. The failed binary is kept as
/// `frank-daemon.failed`, the previous build from `frank-daemon.prev` is put in its place, and one
/// line goes to the daemon log. The record is removed before that line, so it is the once-only guard:
/// a later call finds no record and does nothing. A starter that finds the startup lock held does not
/// wait for it: it returns `None` and the holder decides. Returns the rolled-back build, `None` when nothing ran, and `Err` when a
/// step that must run cannot (a missing `frank-daemon.prev` is one).
pub fn roll_back_stuck_reload(
    paths: &DaemonPaths,
    bin_dir: &Path,
    now_ms: u64,
) -> Result<Option<String>, String> {
    let _startup = match FileLock::try_exclusive(&paths.startup_lock()) {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot lock daemon startup at {}: {error}",
                paths.startup_lock().display()
            ));
        }
    };
    let Some(record) = read_record(paths) else {
        return Ok(None);
    };
    let (Some(ready_by_ms), Some(reload_build)) = (record.ready_by_ms, record.reload_build) else {
        return Ok(None);
    };
    if !matches!(record.state, StateWord::Pending | StateWord::Failed)
        || now_ms <= ready_by_ms
        || pid_alive(record.pid)
        || lock_held(paths)
        || same_build_reload(record.replaced_build.as_deref(), &reload_build)
    {
        return Ok(None);
    }
    let daemon = bin_dir.join("frank-daemon");
    if binary_version_line(&daemon)? != reload_build {
        return Ok(None);
    }
    match restore_previous_build(
        paths,
        bin_dir,
        &reload_build,
        record.replaced_build.as_deref(),
    )? {
        RestoreOutcome::Restored => Ok(Some(reload_build)),
        RestoreOutcome::PairKept { installed_build, .. } => {
            // Pid dead: clear the record and name the kept pair truly; the caller starts it.
            clear_activation_record(paths)?;
            append_daemon_log_line(paths, &format!("frank: rollback withheld: build {reload_build} did not reach ready by its deadline and its process is gone; the installed pair is kept (build {}), so no build was restored and no frank-daemon.failed was written; cleared the reload record so the next start runs the installed build", installed_build.as_deref().unwrap_or("(none)")));
            Ok(Some(reload_build))
        }
    }
}

/// A deadline passed with the build restored, or the pair kept because `frank` beside the daemon
/// reports a build other than the one a restore would put back.
enum RestoreOutcome {
    Restored,
    PairKept { installed_build: Option<String>, installed_frank: std::path::PathBuf, previous_build: String },
}

fn clear_activation_record(paths: &DaemonPaths) -> Result<(), String> {
    match std::fs::remove_file(paths.activation()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("remove {}: {error}", paths.activation().display())),
    }
}

fn append_daemon_log_line(paths: &DaemonPaths, line: &str) {
    let logged = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log())
        .and_then(|mut log| writeln!(log, "{line}"));
    if let Err(error) = logged {
        eprintln!("frank: rollback: write daemon log {}: {error}", paths.log().display());
    }
}

/// Arms the reload deadline of the image this process runs, so a reloaded build that stays alive
/// and never reaches Ready is rolled back when its deadline passes, with no command run unless the
/// reload ran the build it replaced, which keeps starting. An exec keeps the pid, so the pending
/// record this image starts with names its own pid and deadline; a record another pid wrote is not
/// this image's to expire. `frank-daemon` calls this once, before
/// the daemon starts.
pub fn arm_reload_deadline(paths: &DaemonPaths) {
    let Some(record) = read_record(paths) else {
        return;
    };
    let (Some(ready_by_ms), Some(reload_build)) = (record.ready_by_ms, record.reload_build) else {
        return;
    };
    if record.state != StateWord::Pending || record.pid != std::process::id() {
        return;
    }
    let bin_dir = match std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        Some(bin_dir) => bin_dir,
        None => {
            eprintln!("frank: reload deadline not armed: resolve the running executable");
            return;
        }
    };
    let paths = paths.clone();
    let armed = std::thread::Builder::new()
        .name("reload-deadline".to_string())
        .spawn(move || {
            let wait = ready_by_ms.saturating_sub(frank_types::now_ms());
            std::thread::sleep(Duration::from_millis(wait));
            expire_stuck_reload(&paths, &bin_dir, ready_by_ms, &reload_build);
        });
    if let Err(error) = armed {
        eprintln!("frank: reload deadline not armed: {error}");
    }
}

/// Runs at a reload's deadline, on a thread of the image that reloaded. The record still `Pending`
/// with this pid and this deadline means the image never reached Ready: it restores the previous
/// build and exits, so the next start runs the old build and nothing stays holding the socket. A
/// same-build reload keeps starting, with no restore and no exit. A refused restore (see
/// `restore_previous_build`) still exits, leaving the record in place. A same-build image that
/// truly hangs holds the lock until `frank daemon stop --force`. A record that reached Ready, or a
/// binary that a later install replaced, is left alone.
fn expire_stuck_reload(paths: &DaemonPaths, bin_dir: &Path, ready_by_ms: u64, reload_build: &str) {
    expire_stuck_reload_then(paths, bin_dir, ready_by_ms, reload_build, || {
        std::process::exit(1)
    });
}

/// The deadline's decision and rollback. `exit` runs under the record lock right after the
/// previous build is restored, so a Ready publish waits for the exit and cannot land in between.
fn expire_stuck_reload_then(
    paths: &DaemonPaths,
    bin_dir: &Path,
    ready_by_ms: u64,
    reload_build: &str,
    exit: impl FnOnce(),
) {
    let still_stuck = || {
        read_record(paths).is_some_and(|record| {
            record.state == StateWord::Pending
                && record.pid == std::process::id()
                && record.ready_by_ms == Some(ready_by_ms)
        })
    };
    if !still_stuck() {
        return;
    }
    let daemon = bin_dir.join("frank-daemon");
    match binary_version_line(&daemon) {
        Ok(line) if line == reload_build => {}
        Ok(line) => {
            eprintln!(
                "frank: rollback not run: {} reports {line}, not {reload_build}",
                daemon.display()
            );
            return;
        }
        Err(error) => {
            eprintln!("frank: rollback not run: {error}");
            return;
        }
    }
    // The probe runs a whole process, so Ready can be published while it runs: check again
    // after it, under the record lock, so a daemon that reached Ready is never restored over.
    frank_rpc::daemon::with_record_lock(|| {
        if !still_stuck() {
            return;
        }
        let replaced_build = read_record(paths).and_then(|record| record.replaced_build);
        if same_build_reload(replaced_build.as_deref(), reload_build) {
            append_daemon_log_line(paths, &format!("frank-daemon: build {reload_build} has not reached Ready past its reload deadline; still starting; no rollback because the reload ran the same build"));
            return;
        }
        match restore_previous_build(paths, bin_dir, reload_build, replaced_build.as_deref()) {
            Ok(RestoreOutcome::Restored) => exit(),
            Ok(RestoreOutcome::PairKept { installed_build, installed_frank, previous_build }) => {
                // Pair kept: the next start runs this same build, so keep starting in place.
                eprintln!("frank-daemon: build {reload_build} has not reached Ready past its reload deadline; still starting; no rollback because {} reports build {}; build {previous_build} stays at {}; no frank-daemon.failed was written", installed_frank.display(), installed_build.as_deref().unwrap_or("(none)"), bin_dir.join("frank-daemon.prev").display());
            }
            Err(error) => {
                // Refused: the record stays for the next start, but the stuck image must still exit
                // so it stops holding the lifetime lock and the socket.
                append_daemon_log_line(paths, &format!("frank: rollback not run: {error}; exiting"));
                exit();
            }
        }
    });
}

/// Puts `frank-daemon.prev` in place of `frank-daemon`, keeps the failed binary as
/// `frank-daemon.failed`, removes the activation record and writes one line to the daemon log.
/// A `.prev` that is not the `replaced_build` is refused before anything is copied. A rollback
/// moves `frank-daemon` alone, so it is withheld when `frank` beside it reports another build
/// (restoring would split the pair). A withheld outcome writes no `.failed` and
/// removes no record; the deadline caller keeps starting, the dead-pid caller clears for a start.
fn restore_previous_build(
    paths: &DaemonPaths,
    bin_dir: &Path,
    reload_build: &str,
    replaced_build: Option<&str>,
) -> Result<RestoreOutcome, String> {
    let daemon = bin_dir.join("frank-daemon");
    let previous = bin_dir.join("frank-daemon.prev");
    let previous_build = binary_build(&previous)?;
    if replaced_build != Some(previous_build.as_str()) {
        let error = format!(
            "rollback refused: {} is build {previous_build}, but the reload replaced build {}",
            previous.display(),
            replaced_build.unwrap_or("(not recorded)")
        );
        eprintln!("frank: {error}");
        return Err(error);
    }
    // Decide before any side effect: a withheld rollback writes no `.failed` and removes no
    // record here; the caller decides. `frank` beside the daemon reporting another build is the
    // mismatched pair a restore would create; a missing frank is no install to keep, so restore proceeds.
    let installed_frank = bin_dir.join(frank_update::update::FRANK_BINARY);
    let installed = binary_build(&installed_frank).ok();
    if installed.as_deref().is_some_and(|build| build != previous_build) {
        return Ok(RestoreOutcome::PairKept { installed_build: installed, installed_frank, previous_build });
    }
    let previous_bytes = std::fs::read(&previous)
        .map_err(|error| format!("read {}: {error}", previous.display()))?;
    let failed = bin_dir.join("frank-daemon.failed");
    let failed_bytes =
        std::fs::read(&daemon).map_err(|error| format!("read {}: {error}", daemon.display()))?;
    frank_fs::durable_write::durable_write(&failed, &failed_bytes)
        .map_err(|error| format!("keep {}: {error:#}", failed.display()))?;
    frank_fs::durable_write::durable_write(&daemon, &previous_bytes)
        .map_err(|error| format!("restore {}: {error:#}", daemon.display()))?;
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755))
        .map_err(|error| format!("chmod {}: {error}", daemon.display()))?;
    clear_activation_record(paths)?;
    append_daemon_log_line(paths, &format!("frank: rollback: build {reload_build} did not reach ready by its deadline; restored the previous build from frank-daemon.prev; the failed binary is kept as frank-daemon.failed"));
    Ok(RestoreOutcome::Restored)
}

/// Runs `roll_back_stuck_reload` on the directory of the `frank-daemon` a start here would spawn.
/// A rollback that cannot run is reported on stderr and returns `None`, so the caller starts
/// normally: nothing blocks a start, status or foreground start on it.
pub fn roll_back_installed(paths: &DaemonPaths) -> Option<String> {
    let bin_dir =
        installed_daemon_path().and_then(|binary| binary.parent().map(Path::to_path_buf))?;
    let now_ms = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_millis() as u64,
        Err(error) => {
            eprintln!("frank: rollback not run: read the clock: {error}");
            return None;
        }
    };
    match roll_back_stuck_reload(paths, &bin_dir, now_ms) {
        Ok(rolled) => rolled,
        Err(error) => {
            eprintln!("frank: rollback not run: {error}");
            None
        }
    }
}

/// Whether an operator stopped the daemon and no operator start has run since.
pub fn operator_stopped(paths: &DaemonPaths) -> bool {
    stop_marker(paths.dir()).exists()
}

/// Lifts the stop marker; a missing marker is already lifted.
pub(crate) fn lift_operator_stop(paths: &DaemonPaths) -> Result<(), String> {
    match std::fs::remove_file(stop_marker(paths.dir())) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("remove {}: {error}", stop_marker(paths.dir()).display())),
    }
}

/// Appends one restart row (time, why, old build, new build, turns cut[, caller]) to `restarts.tsv`.
fn record_restart(
    paths: &DaemonPaths,
    why: &str,
    old: &str,
    new: &str,
    caller: Option<&str>,
) -> std::io::Result<()> {
    let time = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    frank_rpc::daemon::restart_log::append(paths.dir(), &time, why, old, new, 0, caller)
}

/// The scratch root a scratch run exports; the PATH wrapper resets HOME and the agent dir to the
/// live ones, so only this marker survives to tell a scratch caller from an operator.
pub const SCRATCH_ENV: &str = "FRANK_SCRATCH";

/// The refusal line when a caller under scratch root `scratch` (the value of `FRANK_SCRATCH`, read
/// once by the caller) aims a stop, restart or reload at the daemon dir `dir`, which is not under
/// that root. `None` when no scratch root is set (empty counts as unset) or `dir` sits under it.
pub fn scratch_refusal(scratch: Option<&OsStr>, dir: &Path) -> Option<String> {
    let scratch = Path::new(scratch.filter(|root| !root.is_empty())?);
    let canon = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let under = canon(dir).starts_with(canon(scratch));
    (!under).then(|| {
        format!(
            "refused: {SCRATCH_ENV} names the scratch root {}, but the daemon dir {} is not under it; this caller may not stop, restart or reload a daemon outside its scratch root",
            scratch.display(),
            dir.display()
        )
    })
}

/// Records an operator's stop of the daemon running `build`. The caller writes it under the startup
/// lock, before the stop request.
pub fn record_operator_stop(paths: &DaemonPaths, build: &str) -> Result<(), String> {
    let caller = caller_chain();
    durable_write(&stop_marker(paths.dir()), b"stopped\n")
        .map_err(|error| format!("write the stop marker: {error:#}"))?;
    record_restart(paths, "stop", build, "-", Some(&caller))
        .map_err(|error| format!("record the stop: {error}"))?;
    let logged = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log())
        .and_then(|mut log| writeln!(log, "frank daemon stop: asked by {caller}"));
    if let Err(error) = logged {
        eprintln!("frank: write daemon log {}: {error}", paths.log().display());
    }
    Ok(())
}

/// The process running this command, on one line: its pid with its parent chain up to pid 1,
/// its cwd, and whether the lane variables are set (names only, never values). A lookup that fails
/// reads `unknown` and never fails the caller. Shared by the stop row and the reload wire.
pub fn caller_chain() -> String { caller_chain_from(std::process::id(), usize::MAX) }

/// [`caller_chain`] rooted at `start_pid`: same shape, parent chain from `start_pid` to pid 1,
/// each command cut to `max_command_chars` (0 omits it, leaving `pid:`). Cwd is `start_pid`'s.
pub fn caller_chain_from(start_pid: u32, max_command_chars: usize) -> String {
    let (mut chain, mut seen, mut current) = (Vec::new(), Vec::new(), start_pid);
    while current > 1 && !seen.contains(&current) {
        seen.push(current);
        match parent_and_command(current) {
            Some((ppid, command)) => { chain.push(format!("{}:{}", current, command.chars().take(max_command_chars).collect::<String>())); current = ppid; }
            None => { chain.push(format!("{current}:unknown")); break; }
        }
    }
    let cwd = i32::try_from(start_pid)
        .ok()
        .and_then(frank_proc::process_table::cwd)
        .map_or_else(|| "unknown".to_owned(), |cwd| cwd.to_string_lossy().into_owned());
    // The lane flags are this process's environment; abroad they would name the daemon's lanes, not the sender's.
    let (depth, socket) = if start_pid == std::process::id() { (env_name_flag("FRANK_LANE_DEPTH"), env_name_flag("FRANK_LANE_DAEMON_SOCKET")) } else { ("unknown", "unknown") };
    format!("pid {start_pid} {} cwd {} depth={depth} socket={socket}", chain.join(" < "), cwd).replace(['\t', '\n'], " ")
}

/// The parent pid and command line of `pid`, read from the OS. Another user's process, whose
/// arguments may not be read, gives its program path.
fn parent_and_command(pid: u32) -> Option<(u32, String)> {
    let pid = i32::try_from(pid).ok()?;
    let ppid = u32::try_from(frank_proc::process_table::parent_pid(pid)?).ok()?;
    let command = frank_proc::signal_sender::process_argv(pid)
        .map(|argv| argv.join(" "))
        .or_else(|| frank_proc::process_table::exe_path(pid))
        .unwrap_or_else(|| "unknown".to_owned());
    Some((ppid, command))
}

/// Whether this process's environment defines `name`, as `yes` or `no`. Names only, never values.
fn env_name_flag(name: &str) -> &'static str {
    if std::env::var_os(name).is_some() {
        "yes"
    } else {
        "no"
    }
}

/// Start the daemon as an operator asks (`frank daemon start`, `restart`): lifts an operator stop
/// under the startup lock, and records the start when it spawns one.
pub async fn start(
    paths: &DaemonPaths,
    limits: &Limits,
    timeout: Duration,
) -> Result<Started, StartError> {
    paths
        .ensure_dir()
        .map_err(|error| format!("create daemon directory {}: {error}", paths.dir().display()))?;
    {
        // Only the lift is under this lock, dropped before `start_unmarked`: its `spawn` retakes it, and a second flock fd in this process would wait out the timeout against itself.
        let _startup = lock_startup(paths, timeout).await?;
        lift_operator_stop(paths)?;
    }
    let started = start_unmarked(paths, limits, timeout, false).await?;
    if !started.already {
        record_restart(paths, "start", "-", &started.build, None)
            .map_err(|error| StartError::Failed(format!("record the start: {error}")))?;
    }
    Ok(started)
}

/// Start the daemon for a client that needs one (auto-start). Refused while an operator's stop
/// holds: the client prints the refusal and starts nothing.
pub async fn start_for_client(
    paths: &DaemonPaths,
    limits: &Limits,
    timeout: Duration,
) -> Result<Started, StartError> {
    if operator_stopped(paths) {
        return Err(operator_stop_refusal(paths));
    }
    start_unmarked(paths, limits, timeout, true).await
}

/// The refusal a client start gives while an operator's stop holds or is in flight.
fn operator_stop_refusal(paths: &DaemonPaths) -> StartError {
    let when = crate::exit_history::last_operator_stop(paths.dir()).map_or_else(String::new, |stop| format!(" at {}", stop.time));
    StartError::Failed(format!(
        "the daemon was stopped by the operator{when}; `frank daemon start` starts it (full detail in {}/restarts.tsv)",
        paths.dir().display()
    ))
}

/// Start the daemon for `paths`, or report the one already serving this build. `for_client`
/// threads to `spawn`'s marker recheck under its startup lock.
async fn start_unmarked(
    paths: &DaemonPaths,
    limits: &Limits,
    timeout: Duration,
    for_client: bool,
) -> Result<Started, StartError> {
    let owned = paths.clone();
    tokio::task::spawn_blocking(move || roll_back_installed(&owned))
        .await
        .map_err(|error| StartError::Failed(format!("roll back a stuck reload: {error}")))?;
    match settle_existing(paths, timeout).await? {
        Existing::Running { pid, build } => Ok(Started {
            pid,
            socket: paths.socket(),
            build,
            already: true,
        }),
        Existing::None => spawn(paths, limits, timeout, for_client).await,
    }
}

/// Take the startup lock without waiting, so a stop racing a start fails instead of signalling
/// behind the spawner's recheck. `Ok(None)` when another holder has it now; the error names the
/// lock path, like `lock_startup`'s.
pub fn try_lock_startup(paths: &DaemonPaths) -> Result<Option<FileLock>, String> {
    match FileLock::try_exclusive(&paths.startup_lock()) {
        Ok(lock) => Ok(Some(lock)),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(format!(
            "cannot lock daemon startup at {}: {error}",
            paths.startup_lock().display()
        )),
    }
}

/// Wait for the startup lock, so only one process spawns a daemon.
pub async fn lock_startup(paths: &DaemonPaths, timeout: Duration) -> Result<FileLock, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match FileLock::try_exclusive(&paths.startup_lock()) {
            Ok(lock) => return Ok(lock),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "{STARTUP_LOCK_BUSY}{} stayed busy for {}ms",
                        paths.startup_lock().display(),
                        timeout.as_millis()
                    ));
                }
                tokio::time::sleep(POLL).await;
            }
            Err(error) => {
                return Err(format!(
                    "cannot lock daemon startup at {}: {error}",
                    paths.startup_lock().display()
                ));
            }
        }
    }
}

async fn spawn(
    paths: &DaemonPaths,
    limits: &Limits,
    timeout: Duration,
    for_client: bool,
) -> Result<Started, StartError> {
    paths
        .ensure_dir()
        .map_err(|error| format!("create daemon directory {}: {error}", paths.dir().display()))?;
    let _startup = lock_startup(paths, timeout).await?;
    // Recheck the marker under the lock: a stop writes the marker under it, before it signals. A client start refuses on it; an operator start lifts it (took lock last).
    if operator_stopped(paths) {
        if for_client {
            return Err(operator_stop_refusal(paths));
        }
        lift_operator_stop(paths)?;
    }
    if let Some(status) = probe(&paths.socket()).await {
        return Ok(Started {
            pid: status.pid,
            socket: paths.socket(),
            build: status.build,
            already: true,
        });
    }
    if let Some(holder) = adopt_or_wait(paths, timeout).await? {
        return Ok(Started {
            pid: holder.pid,
            socket: paths.socket(),
            build: holder.build,
            already: true,
        });
    }

    // The starting spinner polls this future on the paint task, so a sync Command::output or wait freezes the glyph.
    tokio::task::spawn_blocking(|| guard_installed("start the daemon", "frank"))
        .await
        .map_err(|error| StartError::Failed(format!("check the installed binary: {error}")))??;
    let (binary, build) = tokio::task::spawn_blocking(installed_daemon)
        .await
        .map_err(|error| StartError::Failed(format!("find the frank-daemon binary: {error}")))??;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log())
        .map_err(|error| format!("open daemon log {}: {error}", paths.log().display()))?;
    let (owned_binary, owned_paths, owned_limits) = (binary.clone(), paths.clone(), limits.clone());
    let mut command = tokio::task::spawn_blocking(move || {
        daemon_command(&owned_binary, &owned_paths, &owned_limits)
    })
    .await
    .map_err(|error| StartError::Failed(format!("build the daemon command: {error}")))??;
    command
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|error| error.to_string())?)
        .stderr(log);
    let pid = tokio::task::spawn_blocking(move || spawn_detached(&mut command, &binary))
        .await
        .map_err(|error| StartError::Failed(format!("spawn the daemon: {error}")))??;
    wait_ready(paths, pid, timeout, &mut Liveness::Pid, true).await?;
    Ok(Started {
        pid,
        socket: paths.socket(),
        build,
        already: false,
    })
}

/// Wait until the child this spawner started publishes ready for its own pid on this socket. The
/// record is the readiness signal, not a socket probe: a socket that answers may belong to another
/// daemon, and the record names the pid that bound it.
async fn wait_ready(
    paths: &DaemonPaths,
    pid: u32,
    timeout: Duration,
    liveness: &mut Liveness<'_>,
    redirected: bool,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        let record = read_record(paths);
        if let Some(record) = &record
            && record.state == StateWord::Ready
            && record.pid == pid
            && record.socket == paths.socket()
        {
            return Ok(());
        }
        match liveness.exit(pid) {
            Ok(Some(status)) => {
                return Err(with_log(
                    format!(
                        "daemon pid {pid} exited before it was ready ({status}){}",
                        failure_reason(paths)
                    ),
                    paths,
                    redirected,
                ));
            }
            Ok(None) => {}
            Err(error) => return Err(format!("wait for daemon pid {pid}: {error}")),
        }
        if Instant::now() >= deadline {
            let last = match record {
                Some(record) => format!("{:?} for pid {}", record.state, record.pid),
                None => "no record".to_string(),
            };
            return Err(with_log(
                format!(
                    "daemon pid {pid} {NOT_READY} on {} within {}ms; activation.json last state: {last}",
                    paths.socket().display(),
                    timeout.as_millis()
                ),
                paths,
                redirected,
            ));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Start the daemon as a child that shares this process's stdio, so a Ctrl-C reaches it and its exit code is the caller's. An explicit operator start, like `start`: lifting an operator stop under the startup lock, so no stale marker outlives an exited foreground daemon. Prints nothing; the caller reports the outcome.
pub async fn start_foreground(
    paths: &DaemonPaths,
    limits: &Limits,
    timeout: Duration,
) -> Result<ForegroundStart, StartError> {
    roll_back_installed(paths);
    if let Existing::Running { pid, build } = settle_existing(paths, timeout).await? {
        // Lift the stop marker before returning: the running daemon this start supervises must not be left under it.
        lift_operator_stop(paths)?;
        return Ok(ForegroundStart::AlreadyRunning { pid, build });
    }
    paths
        .ensure_dir()
        .map_err(|error| format!("create daemon directory {}: {error}", paths.dir().display()))?;
    let startup = lock_startup(paths, timeout).await?;
    lift_operator_stop(paths)?;
    if let Some(status) = probe(&paths.socket()).await {
        return Ok(ForegroundStart::AlreadyRunning {
            pid: status.pid,
            build: status.build,
        });
    }
    if let Some(holder) = adopt_or_wait(paths, timeout).await? {
        return Ok(ForegroundStart::AlreadyRunning {
            pid: holder.pid,
            build: holder.build,
        });
    }

    guard_installed("start the daemon", "frank")?;
    let (binary, _) = installed_daemon()?;
    let mut child = daemon_command(&binary, paths, limits)?
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| format!("spawn {}: {error}", binary.display()))?;
    let pid = child.id();

    // The daemon child handles Ctrl-C; this parent survives it to report the child's exit code.
    // SAFETY: `signal` only sets the disposition of SIGINT and SIGTERM in this process, and SIG_IGN
    // takes no pointers. It runs after the spawn, so the child keeps the default dispositions.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }
    if let Err(error) =
        wait_ready(paths, pid, timeout, &mut Liveness::Child(&mut child), false).await
    {
        // A failed kill leaves the child running. Say so; dropping the error hid it.
        if let Err(kill_error) = child.kill() {
            eprintln!("frank: daemon pid {pid} did not become ready and kill failed: {kill_error}");
        }
        if let Err(wait_error) = child.wait() {
            eprintln!("frank: daemon pid {pid} did not become ready and wait failed: {wait_error}");
        }
        return Err(error.into());
    }
    drop(startup);

    Ok(ForegroundStart::Started {
        pid,
        socket: paths.socket(),
        child,
    })
}

/// A departed daemon leaves its reason in `activation.json`; a spawner that timed out reports it
/// rather than only the timeout.
fn failure_reason(paths: &DaemonPaths) -> String {
    match read_record(paths) {
        Some(record) if record.state == StateWord::Failed => format!(
            "\nactivation failed: {}",
            record.message.unwrap_or_else(|| "no message".to_string())
        ),
        _ => String::new(),
    }
}

/// Append the daemon's own log to a start failure, but only when this spawner pointed the child's
/// output at that file. A foreground child writes to the terminal, so the log holds an older
/// daemon's error and naming it would mislead.
fn with_log(message: String, paths: &DaemonPaths, redirected: bool) -> String {
    if !redirected {
        return message;
    }
    let tail = log_tail(paths);
    if tail.is_empty() {
        message
    } else {
        format!("{message}\n{tail}")
    }
}

/// The last lines of `daemon.log`, so a failed start names the daemon's own error.
fn log_tail(paths: &DaemonPaths) -> String {
    let Ok(text) = std::fs::read_to_string(paths.log()) else {
        return String::new();
    };
    let lines: Vec<&str> = text.lines().rev().take(5).collect();
    if lines.is_empty() {
        return String::new();
    }
    let tail: Vec<&str> = lines.into_iter().rev().collect();
    format!("daemon log tail:\n{}", tail.join("\n"))
}

/// How `wait_ready` learns the daemon died. A foreground daemon is this process's child, so its
/// exit status is read. A detached daemon is not, so only its pid can be probed.
enum Liveness<'a> {
    Child(&'a mut Child),
    Pid,
}

impl Liveness<'_> {
    fn exit(&mut self, pid: u32) -> Result<Option<String>, std::io::Error> {
        match self {
            Liveness::Child(child) => Ok(child.try_wait()?.map(|status| status.to_string())),
            Liveness::Pid => Ok((!pid_alive(pid)).then(|| "process gone".to_string())),
        }
    }
}

#[cfg(not(unix))]
fn spawn_detached(command: &mut Command, binary: &Path) -> Result<u32, String> {
    command
        .spawn()
        .map(|child| child.id())
        .map_err(|error| format!("spawn {}: {error}", binary.display()))
}

/// Start `command` as a daemon that is not this process's child: the spawned child forks, the
/// intermediate exits at once so the grandchild reparents to init/launchd, and the grandchild
/// starts a new session, reports its pid down a pipe and execs. A `pkill -P <client>` finds
/// nothing to kill. The intermediate is reaped here; the daemon is never waited on.
#[cfg(unix)]
fn spawn_detached(command: &mut Command, binary: &Path) -> Result<u32, String> {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::os::unix::process::CommandExt;

    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `pipe` fills the two-element array it is given.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == -1 {
        return Err(format!("pipe: {}", std::io::Error::last_os_error()));
    }
    for fd in fds {
        // SAFETY: both fds were just created here; close-on-exec makes the exec drop the write end.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // SAFETY: each fd is owned once: the reader below and the write end closed after the spawn.
    let mut reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    let write_fd = fds[1];
    // SAFETY: the closure runs between fork and exec and calls only async-signal-safe functions
    // (`fork`, `setsid`, `getpid`, `write`, `_exit`).
    unsafe {
        command.pre_exec(move || {
            match libc::fork() {
                -1 => return Err(std::io::Error::last_os_error()),
                0 => {}
                _ => libc::_exit(0),
            }
            frank_proc::process_groups::lead_session()?;
            let pid = libc::getpid().to_ne_bytes();
            if libc::write(write_fd, pid.as_ptr().cast(), pid.len()) != pid.len() as isize {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut intermediate = command
        .spawn()
        .map_err(|error| format!("spawn {}: {error}", binary.display()))?;
    drop(writer);
    let _ = intermediate.wait();
    let mut bytes = [0u8; 4];
    reader.read_exact(&mut bytes).map_err(|error| {
        format!(
            "spawn {}: the daemon never reported its pid: {error}",
            binary.display()
        )
    })?;
    Ok(i32::from_ne_bytes(bytes) as u32)
}

/// The daemon command with every limit it was given: the one list both start paths spawn, so the
/// foreground daemon can never run under different limits than the detached one.
fn daemon_command(binary: &Path, paths: &DaemonPaths, limits: &Limits) -> Result<Command, String> {
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)
        .map_err(|error| format!("load config: {error:#}"))?;
    let agent_dir = frank_config::app::process_agent_dir(&app)
        .map_err(|error| format!("resolve agent dir: {error:#}"))?;
    let cwd =
        std::env::current_dir().map_err(|error| format!("read working directory: {error}"))?;
    let mut command = Command::new(binary);
    command.args(crate::limits::daemon_argv(
        paths.dir(),
        &agent_dir,
        &cwd,
        limits,
    ));
    // The terminal pane's variables would tie the daemon to its tab: a tab closed by its terminal kills what carries them.
    for name in frank_settings::daemon::env_names_to_clear(
        &limits.clear_env,
        std::env::vars_os().map(|(name, _)| name),
    ) {
        command.env_remove(name);
    }
    for (name, value) in frank_settings::daemon::parse_malloc_env(&limits.malloc_env)? {
        command.env(name, value);
    }
    Ok(command)
}

/// How long a stop or restart waits for a daemon to drain.
pub fn drain_budget(limits: &Limits) -> Duration {
    Duration::from_secs(limits.drain_secs.saturating_add(5))
}

/// The `frank-daemon` a client here spawns: the one `choose_daemon` picks.
fn installed_daemon_path() -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    choose_daemon(&current, std::env::var_os("PATH").as_deref())
        .ok()
        .map(Pick::path)
}

/// The `frank-daemon` a start spawns and its build.
fn installed_daemon() -> Result<(PathBuf, String), StartError> {
    let current = std::env::current_exe()
        .map_err(|error| format!("resolve the running executable: {error}"))?;
    spawn_daemon(&current, std::env::var_os("PATH").as_deref())
}

/// The `frank-daemon` a client at `exe` spawns and its build. A sibling of another build is refused
/// unless the client is the installed build: a fresh `frank` must not run a stale daemon.
fn spawn_daemon(exe: &Path, path: Option<&OsStr>) -> Result<(PathBuf, String), StartError> {
    let pick = choose_daemon(exe, path)?;
    let sibling = matches!(pick, Pick::Sibling(_));
    let binary = pick.path();
    let build = binary_build(&binary)?;
    if sibling && !is_installed(exe, path) && build != frank_rpc::daemon::build_id().sha {
        return Err(StartError::Failed(format!(
            "frank-daemon beside {} is build {build}; this frank is build {}; build both: cargo build --bin frank --bin frank-daemon",
            exe.display(),
            frank_rpc::daemon::build_id().sha
        )));
    }
    Ok((binary, build))
}

/// The build of the `frank-daemon` a start or restart here would spawn (beside the client, else on
/// `PATH`), `None` when none can be found or run. A sibling of another build still names its build
/// here, so the already-running line can say `this is build <Y>`.
pub fn wanted_build() -> Option<String> {
    binary_build(&installed_daemon_path()?).ok()
}

/// The identity of a binary file: the device and inode, the length, and the modification and
/// status-change times. A rebuild, reinstall or rollback changes at least one of them; the ctime
/// also moves when a copy restores an old mtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BinaryIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

/// The version line each binary printed, keyed by its canonical path and the identity it had when
/// it was probed. A binary whose identity changed is probed again; a failed probe is not kept.
static VERSION_LINES: Mutex<BTreeMap<PathBuf, (BinaryIdentity, String)>> =
    Mutex::new(BTreeMap::new());

/// The version line `binary` prints on `--version`, `frank-daemon VERSION (SHA)`, trimmed. A
/// rollback compares it with the `reload_build` the record names. Each binary is run once per file
/// identity, not once per call: `spawn_daemon`, `wanted_build` and the rollback checks all ask.
fn binary_version_line(binary: &Path) -> Result<String, String> {
    let Some((path, identity)) = binary_identity(binary) else {
        return probe_version_line(binary);
    };
    let cached = VERSION_LINES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&path)
        .filter(|(seen, _)| *seen == identity)
        .map(|(_, line)| line.clone());
    if let Some(line) = cached {
        return Ok(line);
    }
    let line = probe_version_line(binary)?;
    VERSION_LINES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(path, (identity, line.clone()));
    Ok(line)
}

/// The canonical path of `binary` and its identity. `None` when either cannot be read: such a
/// binary is probed without the cache, so the probe reports the error it always did.
fn binary_identity(binary: &Path) -> Option<(PathBuf, BinaryIdentity)> {
    let path = std::fs::canonicalize(binary).ok()?;
    let meta = std::fs::metadata(&path).ok()?;
    let identity = BinaryIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime: (meta.mtime(), meta.mtime_nsec()),
        ctime: (meta.ctime(), meta.ctime_nsec()),
    };
    Some((path, identity))
}

/// Runs `binary --version` and returns its stdout, trimmed. Callers go through
/// `binary_version_line`, which keeps the result.
fn probe_version_line(binary: &Path) -> Result<String, String> {
    let output = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("run {} --version: {error}", binary.display()))?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The SHA in a `frank-daemon VERSION (SHA)` version line.
fn version_line_build(line: &str) -> Option<&str> {
    line.strip_suffix(')')
        .and_then(|head| head.rsplit_once('('))
        .map(|(_, sha)| sha)
}

/// Whether the reload replaced the same build it names: `replaced_build` is a SHA, `reload_build` a version line.
fn same_build_reload(replaced_build: Option<&str>, reload_build: &str) -> bool {
    replaced_build.is_some() && replaced_build == version_line_build(reload_build)
}

/// The build `binary` reports on `--version`, which prints `frank-daemon VERSION (SHA)`.
fn binary_build(binary: &Path) -> Result<String, String> {
    let line = binary_version_line(binary)?;
    version_line_build(&line)
        .map(str::to_string)
        .ok_or_else(|| {
            format!(
                "{} --version printed {:?}, not `frank-daemon VERSION (SHA)`",
                binary.display(),
                line
            )
        })
}

/// Which `frank-daemon` `choose_daemon` picked: the one beside the client, or the one on `PATH`.
#[derive(Debug)]
enum Pick {
    Sibling(PathBuf),
    Path(PathBuf),
}

impl Pick {
    fn path(self) -> PathBuf {
        match self {
            Self::Sibling(path) | Self::Path(path) => path,
        }
    }
}

/// Whether `exe` runs from the installed layout: its own directory is on `PATH`.
fn is_installed(exe: &Path, path: Option<&OsStr>) -> bool {
    exe.parent().is_some_and(|own| {
        path.is_some_and(|paths| std::env::split_paths(paths).any(|dir| dir == own))
    })
}

/// The `frank-daemon` this client spawns: beside `exe` when it is there, else on `PATH` only for
/// the installed build, whose own directory is on `PATH`. Every other build fails instead of
/// silently running a different build's daemon.
fn choose_daemon(exe: &Path, path: Option<&OsStr>) -> Result<Pick, String> {
    let sibling = exe.with_file_name("frank-daemon");
    if sibling.is_file() {
        return Ok(Pick::Sibling(sibling));
    }
    if is_installed(exe, path)
        && let Some(found) = path
            .into_iter()
            .flat_map(std::env::split_paths)
            .map(|dir| dir.join("frank-daemon"))
            .find(|daemon| daemon.is_file())
    {
        return Ok(Pick::Path(found));
    }
    Err(format!("frank-daemon not found beside {}", exe.display()))
}

/// Running lanes on the daemon that answers the socket, or `None` when the count is unknown: the
/// daemon does not answer within `PROBE_TIMEOUT`, answers with an error, or speaks another protocol.
/// A stop of an unknown count must not be read as zero lanes.
pub(crate) async fn running_lanes(paths: &DaemonPaths) -> Option<usize> {
    Some(running_lanes_by_host(paths).await?.values().sum())
}

/// The same lanes counted per `LaneRow.host`, `None` when unknown.
pub(crate) async fn running_lanes_by_host(paths: &DaemonPaths) -> Option<BTreeMap<String, usize>> {
    let fetch = async {
        let mut client = frank_rpc::client::UnixClient::connect(&paths.socket())
            .await
            .ok()?;
        client.lanes().await.ok()
    };
    match tokio::time::timeout(PROBE_TIMEOUT, fetch).await {
        Ok(Some(lanes)) => {
            let mut counts = BTreeMap::new();
            for lane in lanes {
                if matches!(lane.state, frank_types::LaneState::Running) {
                    *counts.entry(lane.host).or_insert(0) += 1;
                }
            }
            Some(counts)
        }
        _ => None,
    }
}

