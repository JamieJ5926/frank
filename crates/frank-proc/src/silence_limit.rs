//! Running a child under a limit: [`bounded_output`] kills one that says nothing for too long,
//! [`run_bounded`] one that runs for too long, whatever it prints.

use std::io::Read;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::process_groups::{LeaderReap, Pgid, kill_group, reap_leader, register_pending_leader};
#[cfg(unix)]
use crate::process_table::process_table;

/// What [`bounded_output`]'s threads report about its child.
enum ChildEvent {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exit(std::io::Result<ExitStatus>),
}

/// Who runs [`bounded_output`]'s child, which decides its process group and what the deadline kills.
#[derive(Debug, Clone, Copy)]
pub enum Caller {
    /// No terminal of its own: the child leads a new process group, which the deadline kills, so the
    /// ssh or remote helper git spawns dies with it.
    Daemon,
    /// The CLI at a user's terminal: the child stays in the terminal's group, so Ctrl-C reaches it and
    /// ssh can read a passphrase, and the deadline kills the child and its descendants, each by its
    /// pid. A wait for a passphrase is silence too, so it is cut after the limit with the caller's
    /// note, and the terminal's modes are put back as they were before the child ran.
    Cli,
}

/// `cmd`'s status and output, or `None` when it has not exited and has printed nothing for
/// `timeout`. The deadline measures silence, so a transfer that reports its progress (`--progress`)
/// is not cut while it moves, and a command that prints nothing gets `timeout` in all. `caller` picks
/// what the deadline kills.
pub fn bounded_output(
    cmd: &mut Command,
    timeout: Duration,
    caller: Caller,
) -> std::io::Result<Option<Output>> {
    #[cfg(unix)]
    if let Caller::Daemon = caller {
        std::os::unix::process::CommandExt::process_group(cmd, 0);
    }
    // A prompt the child opens turns echo off, and a killed child cannot turn it back on.
    #[cfg(unix)]
    let modes = match caller {
        Caller::Cli => foreground_modes(),
        Caller::Daemon => None,
    };
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let (sender, events) = mpsc::channel();
    forward(child.stdout.take(), ChildEvent::Stdout, sender.clone());
    forward(child.stderr.take(), ChildEvent::Stderr, sender.clone());
    std::thread::spawn(move || {
        let _ = sender.send(ChildEvent::Exit(child.wait()));
    });
    let (mut status, mut stdout, mut stderr) = (None, Vec::new(), Vec::new());
    loop {
        match events.recv_timeout(timeout) {
            Ok(ChildEvent::Stdout(bytes)) => stdout.extend(bytes),
            Ok(ChildEvent::Stderr(bytes)) => stderr.extend(bytes),
            Ok(ChildEvent::Exit(exit)) => status = Some(exit?),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            // The command exited and something it left behind holds a pipe open.
            Err(mpsc::RecvTimeoutError::Timeout) if status.is_some() => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                kill_silent(pid, caller);
                #[cfg(unix)]
                if let Some(modes) = modes {
                    restore_modes(&modes);
                }
                return Ok(None);
            }
        }
    }
    Ok(status.map(|status| Output { status, stdout, stderr }))
}

/// How often [`run_bounded`] looks for the exit of a child that has closed its output.
const EXIT_POLL_MS: u64 = 2;

/// How long [`run_bounded`] waits to reap a child it killed. One still there after that, stuck in the
/// kernel, is left to `drain_pending_leaders`, so it cannot hold the caller.
const REAP_GRACE_MS: u64 = 100;

/// `cmd`'s status and output, whatever the status, once it has closed its output and exited. A child
/// that has not done both within `deadline` is killed with its process group and reaped, and that is an
/// error, as is a child that cannot start. The error names the command and its working directory.
pub fn run_bounded(cmd: &mut Command, deadline: Duration) -> Result<Output, String> {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    let until = Instant::now() + deadline;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("{} could not start: {error}", describe(cmd)))?;
    let why = match output_by(&mut child, until) {
        Ok(Some(output)) => return Ok(output),
        Ok(None) => format!("did not finish within {deadline:?} and was killed"),
        Err(error) => format!("could not be waited on: {error}"),
    };
    // The child is not reaped yet, so its id still names its own group and no other.
    if let Some(group) = Pgid::new(child.id()) {
        kill_group(group);
        if reap_leader(group, Duration::from_millis(REAP_GRACE_MS)) == LeaderReap::StillRunning {
            register_pending_leader(group);
        }
    }
    Err(format!("{} {why}", describe(cmd)))
}

/// What errors call `cmd`: its program and arguments, and the folder it starts in.
fn describe(cmd: &Command) -> String {
    let mut line = cmd.get_program().to_string_lossy().into_owned();
    for arg in cmd.get_args() {
        line.push(' ');
        line.push_str(&arg.to_string_lossy());
    }
    let dir = match cmd.get_current_dir() {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir().unwrap_or_default(),
    };
    format!("`{line}` (started in {})", dir.display())
}

/// `child`'s status and output once both its pipes have ended and it has exited, or `None` when `until`
/// comes first. Only the first case reaps it.
fn output_by(child: &mut Child, until: Instant) -> std::io::Result<Option<Output>> {
    let stdout = read_whole(child.stdout.take());
    let stderr = read_whole(child.stderr.take());
    let (Some(stdout), Some(stderr)) = (whole_by(&stdout, until)?, whole_by(&stderr, until)?) else {
        return Ok(None);
    };
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(Output { status, stdout, stderr }));
        }
        if Instant::now() >= until {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(EXIT_POLL_MS));
    }
}

/// Read `pipe` to its end on a thread of its own, then send all it held.
fn read_whole(
    pipe: Option<impl Read + Send + 'static>,
) -> mpsc::Receiver<std::io::Result<Vec<u8>>> {
    let (sender, whole) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = pipe.map_or(Ok(0), |mut pipe| pipe.read_to_end(&mut bytes));
        let _ = sender.send(read.map(|_| bytes));
    });
    whole
}

/// What [`read_whole`] sent, or `None` when `until` comes before the pipe's end.
fn whole_by(
    whole: &mpsc::Receiver<std::io::Result<Vec<u8>>>,
    until: Instant,
) -> std::io::Result<Option<Vec<u8>>> {
    match whole.recv_timeout(until.saturating_duration_since(Instant::now())) {
        Ok(read) => read.map(Some),
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Err(error @ mpsc::RecvTimeoutError::Disconnected) => Err(std::io::Error::other(error)),
    }
}

/// The modes of the terminal on stdin, when stdin is one and this process is in its foreground: in the
/// background they are the shell's line editor's, not ones to put back.
#[cfg(unix)]
fn foreground_modes() -> Option<libc::termios> {
    // SAFETY: both calls take no pointers.
    if unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) != libc::getpgrp() } {
        return None;
    }
    // SAFETY: a zeroed termios is a valid out-buffer for tcgetattr, which fills it.
    let mut modes: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: tcgetattr writes one termios into `modes`.
    (unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut modes) } == 0).then_some(modes)
}

/// Put `saved` back on stdin's terminal when its modes differ. Input not yet read is dropped then, so
/// a half-typed passphrase does not reach the shell.
#[cfg(unix)]
fn restore_modes(saved: &libc::termios) {
    let Some(now) = foreground_modes() else {
        return;
    };
    let flags =
        |modes: &libc::termios| (modes.c_iflag, modes.c_oflag, modes.c_cflag, modes.c_lflag);
    if flags(&now) != flags(saved) {
        // SAFETY: tcsetattr reads one termios, which tcgetattr filled.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, saved) };
    }
}

/// SIGKILL `root` and every descendant of it, each by pid: their group is the user's shell job. Each
/// is stopped as it is found and the table read again until a pass finds none, so none forks out of
/// reach, and all are found before the first death reparents its children.
#[cfg(unix)]
fn kill_tree(root: i32) {
    let stop = |pid| {
        // SAFETY: kill sends a signal to one pid and reads no memory.
        unsafe { libc::kill(pid, libc::SIGSTOP) };
    };
    stop(root);
    let mut tree = vec![root];
    loop {
        let found = tree.len();
        for entry in process_table() {
            if tree.contains(&entry.ppid) && !tree.contains(&entry.pid) {
                stop(entry.pid);
                tree.push(entry.pid);
            }
        }
        if tree.len() == found {
            break;
        }
    }
    for pid in tree {
        // SAFETY: kill sends a signal to one pid and reads no memory.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

/// Kill the silent child `pid`: its whole group when it leads one, else it and its descendants.
fn kill_silent(pid: u32, caller: Caller) {
    #[cfg(unix)]
    if let Caller::Cli = caller {
        if let Ok(pid @ 2..) = i32::try_from(pid) {
            kill_tree(pid);
        }
        return;
    }
    #[cfg(not(unix))]
    let _ = caller;
    if let Some(group) = Pgid::new(pid) {
        kill_group(group);
    }
}

/// Send each chunk read from `pipe` as an event, on a thread of its own, until every writer of the
/// pipe is gone.
fn forward(
    pipe: Option<impl Read + Send + 'static>,
    event: fn(Vec<u8>) -> ChildEvent,
    sender: mpsc::Sender<ChildEvent>,
) {
    let Some(mut pipe) = pipe else {
        return;
    };
    std::thread::spawn(move || {
        let mut chunk = [0; 4096];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => return,
                Ok(read) => {
                    if sender.send(event(chunk[..read].to_vec())).is_err() {
                        return;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    });
}
