//! The ssh stream-local forward that carries a peer daemon's wire to this machine.
//!
//! One supervisor per configured machine runs `ssh -N -L <local>:<remote> <ssh>` and restarts it
//! whenever it exits. A peer connection is then an ordinary Unix socket connect to `local`, so the
//! daemon wire is unchanged. The forward is the only auth and encryption layer: ssh keys, the
//! host-key check and B's 0600 socket.
//!
//! Source: old Frank `crates/frank_daemon/src/forward.rs` (argv, `supervise_forward` restart
//! loop; its backoff 1,2,4,8 s is lifted and capped at the policy's cap instead of 8 s). The ssh
//! options `BatchMode=yes`, `StrictHostKeyChecking=yes` and keepalive 15/2 are set here.
//! What changes from old Frank: a typed
//! `ForwardState` instead of nothing observable, `ForwardError` parsed from ssh's stderr, the
//! socket reported `Up` only once ssh has created it, and the stale socket unlinked on every
//! start and on stop.
//!
//! One owner task per forward holds the `Child`; everything else reads the state through a watch
//! channel, so there is no second copy of "is it up".
//!
//! A forward whose ssh stays alive can still carry no hello. While `Up`, a hello probe
//! (`ForwardPolicy::hello`) goes through the socket, and enough misses in a row kill ssh so the
//! same restart path takes over.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use tokio::net::unix::pipe;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::daemon::fit_socket_path;
use crate::lane_client::Connector;

#[path = "forward_error.rs"]
mod forward_error;
pub use forward_error::ForwardError;

#[path = "forward_helpers.rs"]
mod forward_helpers;
use forward_helpers::{
    clear_remote_socket, prepare_socket_dir, read_tail, remove_socket, restrict_socket,
    socket_exists, validate, watch_hello, Cleared,
};

/// The directory under `daemon.dir` holding one forward socket per machine.
pub const PEERS_DIR: &str = "peers";

/// Run as `sh -c LEASE frank-tunnel <ssh> <argv>`. The write end of the child's stdin is the lease:
/// it closes when the daemon dies, so the kernel's EOF makes the watcher kill the group; no poll.
const LEASE: &str = r#"exec 3<&0
( read -r l <&3; kill -KILL -$$ ) </dev/null >/dev/null 2>&1 &
exec "$@" </dev/null 3<&-"#;

/// Where the forward for machine `name` listens: `<daemon.dir>/peers/<name>.sock`, shortened to a
/// hashed temp path when that would pass the kernel's socket path limit.
pub fn local_socket(daemon_dir: &Path, name: &str) -> PathBuf {
    fit_socket_path(&daemon_dir.join(PEERS_DIR).join(format!("{name}.sock")))
}

/// Which way a forward runs over its ssh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardKind {
    /// `-L <local>:<remote>`: this machine reaches the peer daemon's socket.
    Peer,
    /// `-R <remote>:<local>`: the peer's relay socket reaches this machine's relay listener.
    Relay,
}

/// A forward the daemon owns: which machine, how to reach it and where each end listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardSpec {
    kind: ForwardKind,
    name: String,
    ssh: String,
    remote_socket: PathBuf,
    local_socket: PathBuf,
}

/// Why a [`ForwardSpec`] was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecError {
    /// The machine name is empty or has a character outside `A-Za-z0-9._-`, or starts with `.`. It
    /// becomes a file name, so it cannot carry a path separator.
    Name(String),
    /// The ssh destination is empty or starts with `-`, which ssh would read as an option.
    Ssh(String),
    /// The remote socket is not an absolute path.
    RemoteSocket(PathBuf),
}

impl std::fmt::Display for SpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Name(name) => write!(
                f,
                "machine name {name:?} must be A-Za-z0-9._- and not start with a dot"
            ),
            Self::Ssh(ssh) => write!(
                f,
                "ssh destination {ssh:?} must be non-empty and not start with '-'"
            ),
            Self::RemoteSocket(path) => write!(
                f,
                "remote socket {} must be an absolute path",
                path.display()
            ),
        }
    }
}

impl std::error::Error for SpecError {}

impl ForwardSpec {
    pub fn new(
        daemon_dir: &Path,
        name: &str,
        ssh: &str,
        remote_socket: &Path,
    ) -> Result<Self, SpecError> {
        validate(name, ssh, remote_socket)?;
        Ok(Self {
            kind: ForwardKind::Peer,
            name: name.to_string(),
            ssh: ssh.to_string(),
            remote_socket: remote_socket.to_path_buf(),
            local_socket: local_socket(daemon_dir, name),
        })
    }

    /// A reverse forward: binds `remote_socket` on the peer and carries it to `local_socket` on
    /// this machine, the key holder's relay listener socket.
    pub fn relay(
        name: &str,
        ssh: &str,
        local_socket: &Path,
        remote_socket: &Path,
    ) -> Result<Self, SpecError> {
        validate(name, ssh, remote_socket)?;
        Ok(Self {
            kind: ForwardKind::Relay,
            name: name.to_string(),
            ssh: ssh.to_string(),
            remote_socket: remote_socket.to_path_buf(),
            local_socket: local_socket.to_path_buf(),
        })
    }

    pub fn kind(&self) -> ForwardKind {
        self.kind
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn local_socket(&self) -> &Path {
        &self.local_socket
    }

    pub fn remote_socket(&self) -> &Path {
        &self.remote_socket
    }
}

/// The hello probe that catches a forward whose ssh is alive but carries no answer. While
/// the forward is `Up`, a status call goes through its socket every `interval`. `failures` misses
/// in a row kill ssh, and the supervisor starts it again with the usual backoff.
#[derive(Debug, Clone)]
pub struct HelloProbe {
    /// Wait between two probes.
    pub interval: Duration,
    /// How long one probe may take to answer.
    pub timeout: Duration,
    /// Consecutive unanswered probes before ssh is killed.
    pub failures: u32,
    /// The largest reply a probe accepts, the daemon's `rpc.replyMaxBytes`.
    pub reply_max_bytes: usize,
}

/// The knobs of one supervisor. The defaults are the production values; tests and a fake ssh
/// binary use shorter ones.
#[derive(Debug, Clone)]
pub struct ForwardPolicy {
    /// The ssh program to run.
    pub ssh_binary: String,
    /// `ServerAliveInterval`: seconds between keepalives.
    pub alive_interval_secs: u32,
    /// `ServerAliveCountMax`: missed keepalives before ssh gives up. Interval times count is how
    /// long a dead link takes to notice.
    pub alive_count_max: u32,
    /// Wait before the first restart. Each further consecutive failure doubles it. The larger of it
    /// and `up_poll` also caps the pause between a relay forward's checks of the peer's socket.
    pub backoff_initial: Duration,
    /// Longest wait between restarts.
    pub backoff_cap: Duration,
    /// How long a forward must stay `Up` before its failure count resets.
    pub healthy_after: Duration,
    /// How long a forward gets to reach `Up` before the attempt is abandoned: a peer forward to
    /// create the local socket, a relay forward also to be confirmed bound by the peer. It also
    /// bounds each one-shot ssh on the peer.
    pub up_timeout: Duration,
    /// How often the supervisor looks for the local socket while `Starting`, and how long a relay
    /// forward waits after its first failed check of the peer's reverse socket. Each further failed
    /// check doubles that wait, capped at `backoff_initial.max(up_poll)`.
    pub up_poll: Duration,
    /// Bytes of ssh's stderr kept for a diagnosis.
    pub stderr_tail_bytes: usize,
    /// The hello probe that restarts a wedged forward. `None` runs no probe.
    pub hello: Option<HelloProbe>,
}

impl Default for ForwardPolicy {
    fn default() -> Self {
        Self {
            ssh_binary: "ssh".to_string(),
            alive_interval_secs: 15,
            alive_count_max: 2,
            backoff_initial: Duration::from_secs(1),
            backoff_cap: Duration::from_secs(30),
            healthy_after: Duration::from_secs(30),
            up_timeout: Duration::from_secs(30),
            up_poll: Duration::from_millis(100),
            stderr_tail_bytes: 2048,
            hello: None,
        }
    }
}

impl ForwardPolicy {
    /// The wait after the `attempt`th consecutive failure (1-based): initial, doubled each time,
    /// capped.
    pub fn delay(&self, attempt: u32) -> Duration {
        // Doubles one step at a time and stops at the cap, so no shift can overflow. 64 doublings
        // take any nonzero initial past any cap, and a zero initial stays zero.
        let mut delay = self.backoff_initial;
        for _ in 1..attempt.min(64) {
            if delay >= self.backoff_cap {
                break;
            }
            delay = delay.saturating_mul(2);
        }
        delay.min(self.backoff_cap)
    }

    /// The `-o` option arguments shared by every ssh this policy spawns: the forward ssh and the
    /// one-shot ssh that clears a stale relay socket.
    pub(super) fn ssh_options(&self) -> Vec<String> {
        let option = |text: String| ["-o".to_string(), text];
        let mut options = Vec::new();
        for text in [
            "BatchMode=yes".to_string(),
            "ExitOnForwardFailure=yes".to_string(),
            "StreamLocalBindUnlink=yes".to_string(),
            format!("ServerAliveInterval={}", self.alive_interval_secs),
            format!("ServerAliveCountMax={}", self.alive_count_max),
            "StrictHostKeyChecking=yes".to_string(),
            "ControlPath=none".to_string(),
        ] {
            options.extend(option(text));
        }
        options
    }

    /// The arguments after the ssh program name. The destination is passed verbatim after `--`, so
    /// it is never read as an option.
    pub fn argv(&self, spec: &ForwardSpec) -> Vec<String> {
        let mut argv = vec!["-N".to_string(), "-T".to_string()];
        argv.extend(self.ssh_options());
        match spec.kind {
            ForwardKind::Peer => {
                argv.push("-L".to_string());
                argv.push(format!(
                    "{}:{}",
                    spec.local_socket.display(),
                    spec.remote_socket.display()
                ));
            }
            ForwardKind::Relay => {
                argv.push("-R".to_string());
                argv.push(format!(
                    "{}:{}",
                    spec.remote_socket.display(),
                    spec.local_socket.display()
                ));
            }
        }
        argv.push("--".to_string());
        argv.push(spec.ssh.clone());
        argv
    }
}

/// One forward's lifecycle. `Up` means ssh is alive and the forward is in place: for a peer forward
/// ssh has created the local socket, and for a relay forward this daemon's relay listener socket is
/// present and the peer has confirmed the reverse socket is bound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForwardState {
    /// ssh is being spawned or the forward is not yet in place.
    Starting,
    Up {
        pid: u32,
        since: SystemTime,
    },
    /// The last attempt ended with `last_error`; the next starts at `retry_at`. `attempt` counts
    /// consecutive failures and resets after a healthy `Up`.
    Down {
        since: SystemTime,
        attempt: u32,
        retry_at: SystemTime,
        last_error: ForwardError,
    },
    /// The supervisor ended: ssh is killed and the local socket removed.
    Stopped,
}

/// One machine's forward as `Op::Status` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardRow {
    pub name: String,
    pub state: ForwardState,
}

impl ForwardRow {
    /// The state as one status line fragment, timestamps in unix seconds so two runs compare.
    pub fn summary(&self, now: SystemTime) -> String {
        let unix = |at: SystemTime| {
            at.duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs())
        };
        match &self.state {
            ForwardState::Starting => "starting".to_string(),
            ForwardState::Up { pid, since } => format!("up pid {pid} since {}", unix(*since)),
            ForwardState::Down {
                since,
                attempt,
                retry_at,
                last_error,
            } => {
                let wait = retry_at
                    .duration_since(now)
                    .map_or(0, |wait| wait.as_secs());
                format!(
                    "down since {} attempt {attempt} retry in {wait}s: {last_error}",
                    unix(*since)
                )
            }
            ForwardState::Stopped => "stopped".to_string(),
        }
    }
}

/// Upper bound on waiting for an adopted ssh child to exit once its lease is closed and it is
/// signalled on `stop`.
const REAP_BOUND: Duration = Duration::from_secs(5);

/// The descriptor numbers of one live attempt's lease pipe write end and ssh stderr read end.
/// Both numbers are owned by the `LeaseGuard` that publishes them, never by the `read_tail` task,
/// so they stay open for as long as they are published here.
#[derive(Clone, Copy)]
struct LeaseFds {
    pid: u32,
    lease_fd: RawFd,
    stderr_fd: RawFd,
}

/// A live ssh child and the lease descriptors taken over from a previous image's exec carry.
/// The `OwnedFd`s here are the sole owners of those descriptors in this process.
struct AdoptedSsh {
    pid: u32,
    lease: OwnedFd,
    stderr: OwnedFd,
}

/// A running supervisor.
pub struct Forward {
    spec: ForwardSpec,
    state: watch::Receiver<ForwardState>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
    lease: Arc<Mutex<Option<LeaseFds>>>,
}

impl Forward {
    /// Start supervising `spec`. Must be called inside a tokio runtime.
    pub fn start(spec: ForwardSpec, policy: ForwardPolicy) -> Self {
        Self::spawn_supervised(spec, policy, None)
    }

    /// Take over an already-running `ssh` (`pid`, spawned by this pid before an exec) and the
    /// ownership of its lease write end (`lease`) and stderr read end (`stderr`). Returns `None`
    /// (closing `lease` and `stderr`, and never signalling `pid`) unless `pid` is a live direct
    /// child of this process. Stopping this `Forward` closes `lease` and ends `ssh`.
    pub fn adopt(
        spec: ForwardSpec,
        policy: ForwardPolicy,
        pid: u32,
        lease: OwnedFd,
        stderr: OwnedFd,
    ) -> Option<Self> {
        if !is_running_child(pid) {
            return None;
        }
        Some(Self::spawn_supervised(
            spec,
            policy,
            Some(AdoptedSsh { pid, lease, stderr }),
        ))
    }

    fn spawn_supervised(
        spec: ForwardSpec,
        policy: ForwardPolicy,
        adopted: Option<AdoptedSsh>,
    ) -> Self {
        let (tx, state) = watch::channel(ForwardState::Starting);
        let cancel = CancellationToken::new();
        let lease: Arc<Mutex<Option<LeaseFds>>> = Arc::new(Mutex::new(None));
        let task = tokio::spawn(supervise(
            spec.clone(),
            policy,
            tx,
            cancel.clone(),
            Arc::clone(&lease),
            adopted,
        ));
        Self {
            spec,
            state,
            cancel,
            task,
            lease,
        }
    }

    /// While this forward's `Up` ssh is running (adopted or spawned here), the `(ssh pid, lease fd,
    /// stderr fd)` of that attempt. The fds stay owned by this supervisor here; callers may only
    /// hand them to an exec of this same pid without dropping or closing them first.
    pub fn live_lease(&self) -> Option<(u32, RawFd, RawFd)> {
        let slot = self.lease.lock().unwrap_or_else(|e| e.into_inner());
        let fds = slot.as_ref()?;
        Some((fds.pid, fds.lease_fd, fds.stderr_fd))
    }

    pub fn spec(&self) -> &ForwardSpec {
        &self.spec
    }

    pub fn state(&self) -> ForwardState {
        self.state.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<ForwardState> {
        self.state.clone()
    }

    /// Kill ssh, remove the local socket and wait until the state is `Stopped`.
    pub async fn stop(self) {
        self.cancel.cancel();
        let _ = self.task.await;
    }
}

enum Attempt {
    Cancelled,
    /// `up_for` is how long the forward was `Up`. For `NoHello` it is how long the link answered
    /// hellos before it wedged, so only a link that was healthy resets the failure count.
    Ended {
        error: ForwardError,
        up_for: Option<Duration>,
    },
}

async fn supervise(
    spec: ForwardSpec,
    policy: ForwardPolicy,
    tx: watch::Sender<ForwardState>,
    cancel: CancellationToken,
    lease_slot: Arc<Mutex<Option<LeaseFds>>>,
    adopted: Option<AdoptedSsh>,
) {
    let mut failures: u32 = 0;
    let mut adopted = adopted;
    loop {
        let attempt_result = if let Some(held) = adopted.take() {
            attempt_adopted(&spec, &policy, &tx, &cancel, &lease_slot, held).await
        } else {
            tx.send_replace(ForwardState::Starting);
            attempt(&spec, &policy, &tx, &cancel, &lease_slot).await
        };
        let ended = match attempt_result {
            Attempt::Cancelled => break,
            Attempt::Ended { error, up_for } => (error, up_for),
        };
        if ended.1.is_some_and(|up| up >= policy.healthy_after) {
            failures = 0;
        }
        failures = failures.saturating_add(1);
        let delay = policy.delay(failures);
        let since = SystemTime::now();
        tx.send_replace(ForwardState::Down {
            since,
            attempt: failures,
            retry_at: since + delay,
            last_error: ended.0,
        });
        tokio::select! {
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(delay) => {}
        }
    }
    if spec.kind() == ForwardKind::Peer {
        if let Err(error) = remove_socket(spec.local_socket()) {
            // Nothing is left to report this to: the supervisor is ending, `Stopped` is its last
            // state and it holds no error. The socket stays on disk, and the next `attempt` removes
            // it before spawning ssh, where the same failure ends that attempt as `ForwardFailed`.
            drop(error);
        }
    }
    tx.send_replace(ForwardState::Stopped);
}

/// The remote shell command that removes a stale relay socket on the peer. A socket left by a
/// killed relay ssh makes the next `-R` fail, because `StreamLocalBindUnlink` is client-side and
/// does not reach the peer's bind. `test -S` keeps a regular file at a mistyped path untouched,
/// and the `if` form exits 0 when the path is absent or not a socket.
fn relay_clear_command(remote_socket: &Path) -> String {
    let path = shell_quote(remote_socket);
    format!("if test -S {path}; then rm -f {path}; fi")
}

/// The remote shell command that exits 0 once the relay socket exists on the peer.
fn relay_bound_command(remote_socket: &Path) -> String {
    format!("test -S {}", shell_quote(remote_socket))
}

/// `path` as one single-quoted word of the remote shell.
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

/// Returns once the peer confirms that the relay socket is bound. The first check is immediate, the
/// pause after it is `up_poll`, and each further failed check doubles the pause, capped at
/// `backoff_initial.max(up_poll)`, so a slow peer is not asked over a new ssh every `up_poll`.
/// The stale socket was removed before `-R` was spawned, so a socket there was bound by this run.
async fn wait_remote_bound(spec: &ForwardSpec, policy: &ForwardPolicy, cancel: &CancellationToken) {
    let command = relay_bound_command(spec.remote_socket());
    // Dropping this future is safe: the ssh child is `kill_on_drop`, and dropping its stdin lease
    // kills the process group.
    let cap = policy.backoff_initial.max(policy.up_poll);
    let mut pause = policy.up_poll;
    loop {
        // Despite its name, `clear_remote_socket` runs any command on the peer over one bounded ssh.
        match clear_remote_socket(spec, policy, &command, cancel).await {
            Cleared::Done => return,
            Cleared::Failed(_) => {
                tokio::time::sleep(pause).await;
                pause = pause.saturating_mul(2).min(cap);
            }
            // The caller's cancel arm handles it.
            Cleared::Cancelled => std::future::pending().await,
        }
    }
}

/// Duplicate `fd` into a fresh `OwnedFd` with `FD_CLOEXEC` set and descriptor number above stderr.
fn dup_owned(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: fcntl(F_DUPFD_CLOEXEC) duplicates an open descriptor atomically with FD_CLOEXEC.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if copy < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `copy` is a fresh open descriptor owned solely by this call.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

/// Whether `pid` is a live direct child of this process right now (`waitpid` with `WNOHANG`). An
/// exited child is reaped here and reported false, as are pid 0, pid 1, negative/wrapping pids and
/// non-children.
fn is_running_child(pid: u32) -> bool {
    let Ok(child) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if child <= 1 {
        return false;
    }
    let mut status: libc::c_int = 0;
    loop {
        // SAFETY: waitpid writes only `status`. A return of 0 means a running child of this process;
        // `child` means an exited child (now reaped) and -1 (ECHILD) means not ours.
        let waited = unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) };
        if waited == 0 {
            return true;
        }
        if waited < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return false;
    }
}

/// Owns the running attempt's lease write end and a duplicated stderr read descriptor, publishing
/// their raw numbers in the shared slot. `stderr_hold` is a separate descriptor from the one
/// `read_tail` reads and closes, so `read_tail` finishing can never leave a stale raw fd number in
/// the slot or close a number later reused by another file. `clear` (and `Drop`) empties the slot
/// before closing the descriptors.
struct LeaseGuard {
    lease: Option<OwnedFd>,
    _stderr_hold: Option<OwnedFd>,
    slot: Arc<Mutex<Option<LeaseFds>>>,
}

impl LeaseGuard {
    fn new(
        lease: OwnedFd,
        stderr_hold: Option<OwnedFd>,
        pid: u32,
        slot: &Arc<Mutex<Option<LeaseFds>>>,
    ) -> Self {
        let fds = stderr_hold.as_ref().map(|stderr| LeaseFds {
            pid,
            lease_fd: lease.as_raw_fd(),
            stderr_fd: stderr.as_raw_fd(),
        });
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = fds;
        Self {
            lease: Some(lease),
            _stderr_hold: stderr_hold,
            slot: Arc::clone(slot),
        }
    }

    fn clear(&mut self) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
        drop(self.lease.take());
        drop(self._stderr_hold.take());
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Non-blocking reap of an adopted ssh child `pid` (still this pid's child across an exec). Returns
/// `Some(exit_code)` once it was reaped or is no longer our child, and `None` while it runs. Once
/// reaped, `pid` may be reused by the OS, so callers must never signal it again after `Some`.
fn adopted_exit(pid: u32) -> Option<Option<i32>> {
    let Ok(child) = libc::pid_t::try_from(pid) else {
        return Some(None);
    };
    let mut status: libc::c_int = 0;
    // SAFETY: waitpid writes only into `status` for our child `pid`.
    let waited = unsafe { libc::waitpid(child, &mut status, libc::WNOHANG) };
    if waited == child {
        return Some(ExitStatus::from_raw(status).code());
    }
    if waited < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
        // ECHILD: already reaped elsewhere, or never our child. Neither permits signalling `pid`.
        return Some(None);
    }
    None
}

/// Supervise an ssh child inherited across an exec. Holds its lease open and drains its stderr pipe
/// through `read_tail` for as long as it runs, and publishes its descriptors in `lease_slot` so a
/// second compatible reload can carry the same forward again. Once it exits unexpectedly the
/// caller's `supervise` loop restarts ssh on the normal backoff.
async fn attempt_adopted(
    spec: &ForwardSpec,
    policy: &ForwardPolicy,
    tx: &watch::Sender<ForwardState>,
    cancel: &CancellationToken,
    lease_slot: &Arc<Mutex<Option<LeaseFds>>>,
    adopted: AdoptedSsh,
) -> Attempt {
    let AdoptedSsh { pid, lease, stderr } = adopted;
    if !is_running_child(pid) {
        return Attempt::Ended {
            error: ForwardError::Exited {
                code: None,
                stderr_tail: String::new(),
            },
            up_for: None,
        };
    }
    let stderr_hold = dup_owned(stderr.as_raw_fd()).ok();
    let receiver = pipe::Receiver::from_owned_fd(stderr).ok();
    let mut tail = receiver
        .map(|rx| tokio::spawn(read_tail(rx, policy.stderr_tail_bytes)));
    let mut lease_guard = LeaseGuard::new(lease, stderr_hold, pid, lease_slot);
    let started = Instant::now();
    let local = spec.local_socket();
    let mut up = false;
    let mut poll = tokio::time::interval(policy.up_poll);
    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                // Close the lease write end first so the tunnel's lease watcher also kills the group.
                lease_guard.clear();
                if is_running_child(pid) {
                    // SAFETY: `pid` was just confirmed to be our own live child; `pid` is still
                    // unreaped (nothing else reaps a carried ssh pid), so it cannot have been reused.
                    // Signal the process group only when the child actually leads that group.
                    unsafe {
                        if libc::getpgid(pid as libc::pid_t) == pid as libc::pid_t {
                            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                        }
                        libc::kill(pid as libc::pid_t, libc::SIGKILL);
                    }
                }
                let _ = tokio::time::timeout(REAP_BOUND, async {
                    while adopted_exit(pid).is_none() {
                        tokio::time::sleep(policy.up_poll).await;
                    }
                })
                .await;
                if let Some(handle) = tail.take() {
                    handle.abort();
                    let _ = handle.await;
                }
                return Attempt::Cancelled;
            }
            _ = poll.tick() => {
                if let Some(code) = adopted_exit(pid) {
                    lease_guard.clear();
                    let stderr_tail = match tail.take() {
                        Some(handle) => tokio::time::timeout(REAP_BOUND, handle)
                            .await
                            .ok()
                            .and_then(|joined| joined.ok())
                            .unwrap_or_default(),
                        None => String::new(),
                    };
                    return Attempt::Ended {
                        error: ForwardError::from_exit(code, &stderr_tail),
                        up_for: up.then(|| started.elapsed()),
                    };
                }
                if !up && socket_exists(local) {
                    up = true;
                    tx.send_replace(ForwardState::Up {
                        pid,
                        since: SystemTime::now(),
                    });
                }
            }
        }
    }
}

/// One ssh run, from spawn to exit. Reports `Up` on the watch once the local socket exists and, for
/// a relay forward, the peer has confirmed the reverse socket is bound.
async fn attempt(
    spec: &ForwardSpec,
    policy: &ForwardPolicy,
    tx: &watch::Sender<ForwardState>,
    cancel: &CancellationToken,
    lease_slot: &Arc<Mutex<Option<LeaseFds>>>,
) -> Attempt {
    let local = spec.local_socket();
    let peer = spec.kind() == ForwardKind::Peer;
    if peer {
        if let Err(error) = prepare_socket_dir(local) {
            return Attempt::Ended {
                error: ForwardError::ForwardFailed(format!("{}: {error}", local.display())),
                up_for: None,
            };
        }
        if let Err(error) = remove_socket(local) {
            return Attempt::Ended {
                error: ForwardError::ForwardFailed(format!(
                    "cannot remove stale {}: {error}",
                    local.display()
                )),
                up_for: None,
            };
        }
    }
    if spec.kind() == ForwardKind::Relay {
        let command = relay_clear_command(spec.remote_socket());
        match clear_remote_socket(spec, policy, &command, cancel).await {
            Cleared::Done => {}
            Cleared::Cancelled => return Attempt::Cancelled,
            Cleared::Failed(error) => {
                return Attempt::Ended {
                    error,
                    up_for: None,
                }
            }
        }
    }

    let mut child = match Command::new("/bin/sh")
        .arg("-c")
        .arg(LEASE)
        .arg("frank-tunnel")
        .arg(&policy.ssh_binary)
        .args(policy.argv(spec))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Attempt::Ended {
                error: ForwardError::SshMissing,
                up_for: None,
            };
        }
        Err(error) => {
            return Attempt::Ended {
                error: ForwardError::ForwardFailed(format!("spawn {}: {error}", policy.ssh_binary)),
                up_for: None,
            };
        }
    };
    let Some(pid) = child.id() else {
        return Attempt::Ended {
            error: ForwardError::Exited {
                code: None,
                stderr_tail: String::new(),
            },
            up_for: None,
        };
    };
    // Take the ChildStdin, duplicate its fd into an OwnedFd and drop the ChildStdin wrapper: the
    // OwnedFd keeps the one open lease write end, which closes (killing the tunnel) when it drops.
    let lease_fd = child
        .stdin
        .as_ref()
        .and_then(|stdin| dup_owned(stdin.as_raw_fd()).ok());
    if lease_fd.is_some() {
        // Dropping the original wrapper leaves our OwnedFd as the sole lease write end.
        drop(child.stdin.take());
    }
    let stderr_pipe = child.stderr.take();
    let stderr_hold = stderr_pipe
        .as_ref()
        .and_then(|stderr| dup_owned(stderr.as_raw_fd()).ok());
    let _lease = lease_fd.map(|lease| LeaseGuard::new(lease, stderr_hold, pid, lease_slot));
    let tail = stderr_pipe
        .map(|stderr| tokio::spawn(read_tail(stderr, policy.stderr_tail_bytes)));

    let deadline = tokio::time::sleep(policy.up_timeout);
    tokio::pin!(deadline);
    let mut poll = tokio::time::interval(policy.up_poll);
    // A peer forward waits for ssh to create its local socket. A relay forward has no ssh-created
    // local socket: its local end is this daemon's relay listener socket, which must exist for the
    // reverse forward to carry anything, and its ssh-created end is on the peer, which is asked
    // whether that socket is bound. `Up` waits for all of it.
    let remote_bound = wait_remote_bound(spec, policy, cancel);
    tokio::pin!(remote_bound);
    // A peer forward has nothing to ask the peer, so the future is never polled for it.
    let mut bound = peer;
    let mut up_since = None;
    let mut probes = JoinSet::new();
    let exit = loop {
        tokio::select! {
            () = cancel.cancelled() => {
                crate::forward_reap::kill_and_wait(&mut child).await;
                return Attempt::Cancelled;
            }
            status = child.wait() => break status.ok().and_then(|status| status.code()),
            () = &mut deadline, if up_since.is_none() => {
                crate::forward_reap::kill_and_wait(&mut child).await;
                let message = if peer {
                    format!(
                        "ssh did not create {} within {:?}",
                        local.display(),
                        policy.up_timeout
                    )
                } else if !socket_exists(local) {
                    format!(
                        "relay listener {} was not ready within {:?}",
                        local.display(),
                        policy.up_timeout
                    )
                } else {
                    format!(
                        "ssh did not bind {} on the peer within {:?}",
                        spec.remote_socket().display(),
                        policy.up_timeout
                    )
                };
                return Attempt::Ended {
                    error: ForwardError::ForwardFailed(message),
                    up_for: None,
                };
            }
            () = &mut remote_bound, if !bound => bound = true,
            _ = poll.tick(), if up_since.is_none() => {
                if bound && socket_exists(local) {
                    if peer {
                        if let Err(error) = restrict_socket(local) {
                            crate::forward_reap::kill_and_wait(&mut child).await;
                            return Attempt::Ended {
                                error: ForwardError::ForwardFailed(format!(
                                    "cannot make {} owner-only: {error}",
                                    local.display()
                                )),
                                up_for: None,
                            };
                        }
                    }
                    up_since = Some(Instant::now());
                    tx.send_replace(ForwardState::Up { pid, since: SystemTime::now() });
                    if peer {
                        if let Some(hello) = &policy.hello {
                            probes.spawn(watch_hello(
                                Connector::Peer {
                                    name: spec.name().to_string(),
                                    socket: local.to_path_buf(),
                                },
                                hello.clone(),
                            ));
                        }
                    }
                }
            }
            Some(joined) = probes.join_next(), if up_since.is_some() => {
                // The probe returns only once the link is wedged, with how long it answered hellos.
                let answered_for = joined.unwrap_or_default();
                crate::forward_reap::kill_and_wait(&mut child).await;
                return Attempt::Ended {
                    error: ForwardError::NoHello,
                    up_for: answered_for,
                };
            }
        }
    };
    let stderr = match tail {
        Some(handle) => handle.await.unwrap_or_default(),
        None => String::new(),
    };
    Attempt::Ended {
        error: ForwardError::from_exit(exit, &stderr),
        up_for: up_since.map(|since| since.elapsed()),
    }
}

