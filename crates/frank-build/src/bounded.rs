//! Runs a child with a deadline. A command that outlives its limit is killed with its whole process group, so a hung
//! check or a git call waiting on a credential prompt cannot hold the gate forever. Without a signal, a command that exited
//! keeps its own status: a process it left holding the pipes gets `DRAIN`, then the group is killed and the output read so far is
//! returned. While a `StopOnSignal` is alive, SIGINT or SIGTERM sets a flag instead of ending the process:
//! the running child's group gets SIGTERM, so git can remove its lock files, then SIGKILL once the child exits or after
//! `STOP_GRACE`, also while the pipes drain; no further child starts, and dropping the guard re-raises the signal.
//! A further SIGINT or SIGTERM cuts the wait to `DRAIN` after the SIGTERM, and the destructors still run. It does not end
//! it at once: one Ctrl-C can arrive twice, and git needs that time to remove its lock files.

use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{ChildStdin, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};

/// A command that did not finish within its limit. It was killed with its process group.
#[derive(Debug)]
pub struct Expired {
    /// The command, as the gate names it.
    pub what: String,
    /// The limit it ran past, in seconds.
    pub secs: u64,
}

impl fmt::Display for Expired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} did not finish within {} s and was killed", self.what, self.secs)
    }
}

impl std::error::Error for Expired {}

/// How often the deadline and the exit are checked.
const POLL: Duration = Duration::from_millis(25);

/// How long a child stopped by a signal has to exit on SIGTERM before its group gets SIGKILL.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// How long after the exit the pipes may stay open before the output read so far is returned. All the command itself
/// wrote is by then in the pipe buffer or already read, so this only has to cover the readers getting scheduled.
/// Also how long a stopped child has between SIGTERM and SIGKILL once a further signal arrived.
const DRAIN_SECS: u64 = 1;
const DRAIN: Duration = Duration::from_secs(DRAIN_SECS);

/// The first signal that asked this process to stop; 0 is none. Only a `StopOnSignal` handler sets it.
static STOP: AtomicI32 = AtomicI32::new(0);

/// Set by any signal after the first: a stopped command's group gets `DRAIN` instead of `STOP_GRACE`.
static HURRY: AtomicBool = AtomicBool::new(false);

/// The signal handler. It only uses lock-free atomics, which are async-signal-safe.
extern "C" fn note(signal: libc::c_int) {
    if STOP.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        HURRY.store(true, Ordering::SeqCst);
    }
}

/// Holds SIGINT and SIGTERM as a flag for `run` while alive, so the caller's destructors run before the process dies.
pub(crate) struct StopOnSignal {
    taken: [Option<libc::c_int>; 2],
}

impl StopOnSignal {
    /// Takes over each of SIGINT and SIGTERM that has its default action; an ignored or handled signal is left as it is.
    /// The handler stays for every later delivery, so no signal ends the process before the caller's destructors ran.
    pub(crate) fn install() -> Self {
        let taken = [libc::SIGINT, libc::SIGTERM].map(|signal| {
            // SAFETY: sigaction is a plain C struct, for which all zero bytes is a valid value.
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: a null new action only reads the current one into `old`, which is a valid, writable struct.
            let read = unsafe { libc::sigaction(signal, std::ptr::null(), &mut old) };
            if read != 0 || old.sa_sigaction != libc::SIG_DFL {
                return None;
            }
            // SAFETY: sigaction is a plain C struct, for which all zero bytes is a valid value.
            let mut new: libc::sigaction = unsafe { std::mem::zeroed() };
            new.sa_sigaction = note as extern "C" fn(libc::c_int) as libc::sighandler_t;
            new.sa_flags = libc::SA_RESTART;
            // Both signals wait while the handler runs. Otherwise, with both pending, the handler of the second would run
            // on top of the first one's before it, and be noted as the first.
            // SAFETY: `sa_mask` is a valid, writable signal set inside `new`.
            unsafe {
                libc::sigemptyset(&mut new.sa_mask);
                libc::sigaddset(&mut new.sa_mask, libc::SIGINT);
                libc::sigaddset(&mut new.sa_mask, libc::SIGTERM);
            }
            // SAFETY: `new` is fully initialised and its handler only does atomic operations.
            let set = unsafe { libc::sigaction(signal, &new, std::ptr::null_mut()) };
            (set == 0).then_some(signal)
        });
        Self { taken }
    }
}

impl Drop for StopOnSignal {
    fn drop(&mut self) {
        for signal in self.taken.into_iter().flatten() {
            // SAFETY: restoring the default action installs no code and reads no memory.
            unsafe { libc::signal(signal, libc::SIG_DFL) };
        }
        let stopped = STOP.load(Ordering::SeqCst);
        if stopped != 0 {
            // SAFETY: raise sends a signal to this thread and reads no memory.
            unsafe { libc::raise(stopped) };
        }
    }
}

/// Whether a `StopOnSignal` has noted a signal: the gate is stopping, and no command starts from now on.
pub(crate) fn stopped() -> bool { STOP.load(Ordering::SeqCst) != 0 }

/// Runs `cmd` with `stdin` as its input when one is given, and returns its output. A command still running after `secs`
/// seconds has its process group killed and an `Expired` error is returned; `what` names the command in that error.
///
/// Without a signal, a command that exited returns its status even while another process holds a pipe: `DRAIN` after the exit was first
/// seen, the group is killed, which does not reach a process that left the group. The output then holds what was read,
/// so it may lack what that other process would still have written, and a stdin writer still blocked is left to end
/// when the pipe closes, its result unread. The drain is not cut at the deadline, so a call can last `secs` plus
/// `DRAIN`, plus up to one `POLL` and scheduling delay.
///
/// Once a `StopOnSignal` has noted a signal, no command is started. A running command whose exit and pipes have not all
/// ended, a drain included, has its group sent SIGTERM, then SIGKILL once the command exits or after `STOP_GRACE`,
/// `DRAIN` after a further signal, and an error is returned.
pub fn run(cmd: &mut Command, stdin: Option<&[u8]>, secs: u64, what: &str) -> Result<Output> {
    let stopped = STOP.load(Ordering::SeqCst);
    if stopped != 0 {
        return Err(anyhow!("{what} was not started: the gate was stopped by signal {stopped}"));
    }
    // The child leads its own group, so the kill reaches the grandchildren it started, not only the child.
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn().with_context(|| format!("spawn {what}"))?;
    let pid = i32::try_from(child.id()).context("process id")?;
    // Written on a thread: a child that never reads its stdin must not hold the poll below.
    let feeder = match (stdin, child.stdin.take()) {
        (Some(input), Some(pipe)) => Some(feed(pipe, input.to_vec())),
        _ => None,
    };
    let stdout = reader(child.stdout.take().expect("stdout is piped"));
    let stderr = reader(child.stderr.take().expect("stderr is piped"));

    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut drain_until = None;
    loop {
        // Read before the wait: a child still running at this wait was then also running at `now`.
        let now = Instant::now();
        // std caches the status of a reaped child, so polling again after the exit returns it again.
        let exited = child.try_wait().with_context(|| format!("wait for {what}"))?;
        if let Some(status) = exited {
            let until = *drain_until.get_or_insert_with(|| Instant::now() + DRAIN);
            let drained = stdout.thread.is_finished()
                && stderr.thread.is_finished()
                && feeder.as_ref().is_none_or(|f| f.is_finished());
            // A noted signal ends the drain through the stop below, so the group gets its SIGTERM first.
            if drained || (STOP.load(Ordering::SeqCst) == 0 && Instant::now() >= until) {
                // Only a finished writer is joined: a blocked one may never end. Chosen before the kill, which breaks a
                // blocked writer's pipe: joining it then would fail a command that exited.
                let feeder = feeder.filter(|f| f.is_finished());
                // Before the returns below, so none of them leaves the group alive. The readers lose nothing by it: what
                // has arrived stays in their buffers and in the pipes.
                if !drained {
                    // SAFETY: killpg reads no memory. The group is the child's own; its id stays taken while any
                    // member lives, and with none the call only fails.
                    unsafe { libc::killpg(pid, libc::SIGKILL) };
                }
                if let Some(feeder) = feeder {
                    feeder
                        .join()
                        .map_err(|_| anyhow!("stdin writer of {what} panicked"))?
                        .with_context(|| format!("write stdin of {what}"))?;
                }
                let stdout = stdout.take("stdout", what)?;
                let stderr = stderr.take("stderr", what)?;
                return Ok(Output { status, stdout, stderr });
            }
        }
        let stopped = STOP.load(Ordering::SeqCst);
        if stopped != 0 || (exited.is_none() && now >= deadline) {
            if stopped != 0 {
                // SAFETY: killpg sends a signal to a process group and reads no memory. The group is the child's own,
                // since the child was started with process_group(0), so its pid is the group id.
                unsafe { libc::killpg(pid, libc::SIGTERM) };
                let sent = Instant::now();
                // A failed wait ends the grace early; the SIGKILL below still runs.
                while matches!(child.try_wait(), Ok(None)) {
                    let grace = if HURRY.load(Ordering::SeqCst) { DRAIN } else { STOP_GRACE };
                    if sent.elapsed() >= grace {
                        break;
                    }
                    thread::sleep(POLL);
                }
            }
            // SAFETY: killpg sends a signal to a process group and reads no memory. The group is the child's own, since
            // the child was started with process_group(0), so its pid is the group id.
            unsafe { libc::killpg(pid, libc::SIGKILL) };
            // The readers and the writer are not joined: a process that left the group may hold a pipe open. The reap
            // keeps no zombie.
            let _ = child.wait();
            if stopped != 0 {
                return Err(anyhow!("{what} was killed: the gate was stopped by signal {stopped}"));
            }
            return Err(Expired { what: what.to_string(), secs }.into());
        }
        thread::sleep(POLL);
    }
}

/// One pipe being read on its own thread. The buffer is shared so it can be taken while the thread is still blocked.
struct Reader {
    /// `None` once taken; the thread then discards what it reads.
    buf: Arc<Mutex<Option<Vec<u8>>>>,
    thread: JoinHandle<io::Result<()>>,
}

impl Reader {
    /// The bytes read so far. A thread that has ended is joined for its error; a blocked one is left behind.
    fn take(self, name: &str, what: &str) -> Result<Vec<u8>> {
        if self.thread.is_finished() {
            self.thread
                .join()
                .map_err(|_| anyhow!("{name} reader of {what} panicked"))?
                .with_context(|| format!("read {name} of {what}"))?;
        }
        Ok(self.buf.lock().unwrap_or_else(PoisonError::into_inner).take().unwrap_or_default())
    }
}

fn reader<R: Read + Send + 'static>(mut pipe: R) -> Reader {
    let buf = Arc::new(Mutex::new(Some(Vec::new())));
    let shared = Arc::clone(&buf);
    let thread = thread::spawn(move || {
        let mut chunk = [0; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    if let Some(buf) = shared.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
                        buf.extend_from_slice(&chunk[..n]);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
    });
    Reader { buf, thread }
}

fn feed(mut pipe: ChildStdin, input: Vec<u8>) -> JoinHandle<io::Result<()>> {
    thread::spawn(move || pipe.write_all(&input))
}
