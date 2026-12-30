//! One rotating log file for a process.
//!
//! The daemon, the chat and the panel each open their own file. `open` installs the sink.
//! `write_line` stamps the line and appends it. The daemon's stdout relay calls
//! [`record_stamped`] so it can echo the same bytes it writes. Each write takes an exclusive
//! flock on `<path>.lock` and reopens the log, so two chats on one file cannot keep appending
//! to a copy the other has rotated away.
//!
//! Past `max_bytes` the file is renamed to `path` plus `.1`, replacing the earlier copy, and a
//! fresh file starts. A line longer than the cap is written whole.
//!
//! The rotation follows a donor harness's append-log writer (its source is named in the commit that
//! lifted this file). The timestamp prefix is `none (fresh-written)` in the donor: no donor harness
//! and no earlier Frank stamps its log lines.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{SecondsFormat, Utc};

/// The suffix that names a rotated copy: `chat.log` becomes `chat.log` plus this.
pub const ROTATED_SUFFIX: &str = ".1";

/// The installed log. One lock, one writer at a time.
static SINK: OnceLock<Mutex<Sink>> = OnceLock::new();

/// Set once [`note_exit`] has written, so a signal and a later return do not each leave a line.
static EXIT_NOTED: AtomicBool = AtomicBool::new(false);

/// Install the rotating file at `path`. A second call in the same process does nothing: the
/// first file stays the process log.
pub fn open(path: &Path, max_bytes: u64) -> io::Result<()> {
    if SINK.get().is_some() {
        return Ok(());
    }
    let sink = Sink::open(path, max_bytes)?;
    let _ = SINK.set(Mutex::new(sink));
    Ok(())
}

/// Write one line, stamped and rotated as every other line is. A process with no open log
/// returns `Ok` and writes nothing, so a caller can log before it knows whether a file exists.
pub fn write_line(line: &str) -> io::Result<()> {
    let Some(sink) = SINK.get() else {
        return Ok(());
    };
    let mut sink = sink
        .lock()
        .map_err(|_| io::Error::other("the process log lock is poisoned"))?;
    sink.record(line)
}

/// `{RFC 3339 with milliseconds, Z} {line}\n`: the prefix every line in the file carries.
pub fn stamp(line: &str) -> String {
    format!(
        "{} {line}\n",
        Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
    )
}

/// Append one already-stamped line. The daemon relay stamps once, echoes that text, then records it.
pub fn record_stamped(stamped: &str) -> io::Result<()> {
    let Some(sink) = SINK.get() else {
        return Ok(());
    };
    sink.lock()
        .map_err(|_| io::Error::other("the process log lock is poisoned"))?
        .record_stamped(stamped)
}

/// Flush the open file. A following `process::exit` or exec does not run destructors, so the
/// last line has to be in the kernel before the process leaves.
pub fn flush() -> io::Result<()> {
    let Some(sink) = SINK.get() else {
        return Ok(());
    };
    sink.lock()
        .map_err(|_| io::Error::other("the process log lock is poisoned"))?
        .flush()
}

/// Write `{tag} pid {pid}: exiting: <reason>`, the pid being this process's. A multi-line reason is
/// joined with ` | `. Falls back to stderr when no file is open or the write fails, so the line is not lost.
pub fn exiting(tag: &str, reason: &str) {
    let line = format!(
        "{tag} pid {}: exiting: {}",
        std::process::id(),
        one_line(reason)
    );
    if SINK.get().is_none() || write_line(&line).is_err() {
        // Not `eprintln!`: its panic on a hung-up tty would skip the caller's `process::exit`.
        let _ = writeln!(std::io::stderr(), "{line}");
    }
}

/// Record who sent these signals. Call before tokio installs its own handlers: tokio chains to a
/// handler installed first, and a handler installed after replaces tokio's.
pub fn install_exit_sender(signals: &[i32]) -> io::Result<()> {
    frank_proc::signal_sender::install(signals)
}

/// SIGTERM and SIGINT, the stops the panel watches. The numbers stay in this crate so the panel
/// does not take a libc edge.
pub fn install_stop_sender() -> io::Result<()> {
    install_exit_sender(&[libc::SIGTERM, libc::SIGINT])
}

/// `signal SIGTERM` or `signal SIGINT`, plus ` from pid N (cmd)` when a sender was recorded.
pub fn stop_exit_reason(terminated: bool, max_chars: usize) -> String {
    if terminated {
        frank_proc::signal_sender::exit_reason(libc::SIGTERM, "SIGTERM", max_chars)
    } else {
        frank_proc::signal_sender::exit_reason(libc::SIGINT, "SIGINT", max_chars)
    }
}

/// [`exiting`], at most once per process. A signal handler and the return that follows it both
/// call this. The first write wins.
pub fn note_exit(tag: &str, reason: &str) {
    if EXIT_NOTED.swap(true, Ordering::SeqCst) {
        return;
    }
    exiting(tag, reason);
}

/// `{tag}: start pid <pid> build <sha> session <id> cwd <cwd>`. The caller writes it.
pub fn start_line(tag: &str, pid: u32, sha: &str, session: &str, cwd: &str) -> String {
    format!("{tag}: start pid {pid} build {sha} session {session} cwd {cwd}")
}

/// The text of a panic payload: the `&str` or `String` every `panic!` carries.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a payload that is not text".to_owned())
}

/// Replace the default panic hook with one that writes `{tag}: panic in thread '<name>' at
/// <file>:<line>:<column>: <message>`, plus backtrace lines when `RUST_BACKTRACE` asks for them.
pub fn install_panic_hook(tag: &'static str) {
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let place = info.location().map_or_else(
            || "an unknown place".to_owned(),
            |at| format!("{}:{}:{}", at.file(), at.line(), at.column()),
        );
        let line = format!(
            "{tag}: panic in thread '{}' at {place}: {}",
            thread.name().unwrap_or("<unnamed>"),
            one_line(&panic_message(info.payload()))
        );
        if SINK.get().is_none() || write_line(&line).is_err() {
            eprintln!("{line}");
        }
        let backtrace = std::backtrace::Backtrace::capture();
        if backtrace.status() == std::backtrace::BacktraceStatus::Captured {
            for frame in backtrace.to_string().lines() {
                let frame_line = format!("{tag}: panic backtrace: {}", frame.trim());
                if SINK.get().is_none() || write_line(&frame_line).is_err() {
                    eprintln!("{frame_line}");
                }
            }
        }
    }));
}

/// A reason on one line: the lines of a multi-line message joined with ` | `.
fn one_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

/// The file side. No held log descriptor: two chats share one `chat.log`, and a descriptor
/// kept across a rename would keep filling the rotated copy (the failure `daemon.lock` stops
/// for the daemon, which this file also serves).
struct Sink {
    path: PathBuf,
    rotated: PathBuf,
    lock_path: PathBuf,
    max_bytes: u64,
}

/// Exclusive flock on the sibling lock file. Released on drop, including when the process dies.
struct LogLock(File);

impl Drop for LogLock {
    fn drop(&mut self) {
        // SAFETY: flock reads no memory. The descriptor is this lock's file, open until drop.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

impl Sink {
    fn open(path: &Path, max_bytes: u64) -> io::Result<Sink> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        OpenOptions::new().create(true).append(true).open(path)?;
        let mut rotated = path.as_os_str().to_owned();
        rotated.push(ROTATED_SUFFIX);
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        Ok(Sink {
            path: path.to_path_buf(),
            rotated: PathBuf::from(rotated),
            lock_path: PathBuf::from(lock_path),
            max_bytes,
        })
    }

    fn record(&mut self, line: &str) -> io::Result<()> {
        let stamped = stamp(line);
        self.record_stamped(&stamped)
    }

    /// One write under the lock file, reopening the log so a rename cannot leave this process
    /// appending to the rotated copy.
    fn record_stamped(&mut self, stamped: &str) -> io::Result<()> {
        let _lock = self.hold()?;
        let bytes = stamped.as_bytes();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let len = file.metadata()?.len();
        if len + bytes.len() as u64 > self.max_bytes {
            drop(file);
            self.rotate()?;
            file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
        }
        file.write_all(bytes)?;
        file.flush()
    }

    fn rotate(&self) -> io::Result<()> {
        match std::fs::rename(&self.path, &self.rotated) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let _lock = self.hold()?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?
            .flush()
    }

    fn hold(&self) -> io::Result<LogLock> {
        if let Some(parent) = self.lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.lock_path)?;
        // SAFETY: flock reads no memory. `file` is the lock descriptor this call opened.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(LogLock(file))
    }
}
