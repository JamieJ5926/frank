//! `daemon.log`: every line the daemon writes to stdout or stderr, stamped and rotated.
//!
//! The file sink lives in `frank_machine::process_log`. This module only captures stdout and
//! stderr. The chat and the panel open the same sink without taking those descriptors, because
//! a TUI cannot give them up.
//!
//! The daemon owns the file rather than appending through the descriptor the spawner hands it.
//! Rotation renames the file, and a process that kept writing through an inherited append
//! descriptor would go on filling `daemon.log.1` for the rest of its life: that copy would grow
//! without a bound, exactly as the unrotated log did (an earlier issue).
//!
//! `install` makes a pipe the process's fd 1 and fd 2, so every line, a panic's included, is
//! caught without touching a call site, and one relay thread reads that pipe, stamps each line
//! with its UTC time and appends it to the file. The relay thread and `write_line` share the
//! sink lock, so a rename never races a write, and the hold on `daemon.lock` in `serve` keeps a
//! second daemon from opening the same file. `dup2` over fd 1 and fd 2 onto the file itself
//! would need a fresh `dup2` per rotation and would drop whatever a rebuild of the descriptor
//! raced. The pipe keeps one descriptor pair for the process's life. The pipe's write ends stay
//! open until `Logger` is dropped, which flushes stdout, closes them, and joins the relay, so
//! the last line an exiting daemon writes, `frank-daemon: stopped`, is on disk before the
//! process leaves `main`.
//!
//! The reason the daemon ends is one line of this file. [`exiting`] writes `frank-daemon:
//! exiting: <reason>` straight to the sink before the process leaves, and
//! [`install_panic_hook`] writes every panic's thread, location and message the same way. Both
//! go around the pipe, because the process can leave (`process::exit`, an exec, an abort)
//! before the relay thread has read what the pipe holds.
//!
//! Source: reference harness 5c79b23395 (`appendLog` in
//! `packages/coding-agent/src/task/frank-daemon-worker.ts`) for the rotation. Its 20 MB
//! literal is the `daemon.logMaxBytes` setting. The timestamp prefix is `none (fresh-written)`.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread::JoinHandle;

use frank_fs::ordered_writer::OrderedWriter;
use frank_machine::process_log;
use frank_rpc::daemon::{DaemonPaths, Limits};

pub use process_log::ROTATED_SUFFIX;

/// The running log. Dropping it flushes the process's stdout, closes the pipe and joins the relay.
pub struct Logger {
    relay: Option<JoinHandle<io::Result<()>>>,
}

impl Drop for Logger {
    fn drop(&mut self) {
        // Rust's stdout buffers whole lines. The pipe must see them before its last write end goes.
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        // Closing the only write ends is what ends the relay's read.
        // SAFETY: `close` takes a descriptor this module made fd 1 and fd 2, and the process is
        // leaving `main`, so nothing writes to them again.
        unsafe {
            libc::close(1);
            libc::close(2);
        }
        if let Some(relay) = self.relay.take() {
            let _ = relay.join();
        }
        flush();
    }
}

/// The background writer every log line is queued on. `None` once starting it failed, so later
/// lines fall back to writing synchronously.
static WRITER: OnceLock<Option<OrderedWriter>> = OnceLock::new();

/// The log writer, started on first use.
fn writer() -> io::Result<&'static OrderedWriter> {
    WRITER
        .get_or_init(|| OrderedWriter::start("frank-log-writer").ok())
        .as_ref()
        .ok_or_else(|| io::Error::other("the log writer thread could not start"))
}

/// Take `daemon.log` for this process: stamp and rotate everything written to stdout and stderr.
pub fn install(path: &Path, max_bytes: u64) -> io::Result<Logger> {
    process_log::open(path, max_bytes)?;
    let echo = terminal_echo();
    let mut pipe = [0 as libc::c_int; 2];
    // SAFETY: `pipe` holds two descriptors, and the call writes both.
    if unsafe { libc::pipe(pipe.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let [read, write] = pipe;
    // SAFETY: `dup2` moves the pipe's write end onto the process's own stdout and stderr, so every
    // write to either becomes a pipe write. Nothing else in the daemon holds either descriptor yet.
    let redirected = unsafe {
        let mut code = libc::dup2(write, 1);
        if code != -1 {
            code = libc::dup2(write, 2);
        }
        libc::close(write);
        code
    };
    if redirected == -1 {
        let error = io::Error::last_os_error();
        // SAFETY: the read end is a descriptor this module owns and never uses again.
        unsafe { libc::close(read) };
        return Err(error);
    }
    // SAFETY: `read` is the read end this module just made, handed over once.
    let reader = unsafe { File::from_raw_fd(read) };
    crate::transport::set_close_on_exec(reader.as_raw_fd(), true)?;
    let relay = std::thread::Builder::new()
        .name("daemon-log".to_owned())
        .spawn(move || relay(reader, echo))?;
    Ok(Logger { relay: Some(relay) })
}

/// Install the log when the arguments name a daemon directory, so a start that fails on an
/// argument still logs its reason. `--version`, `--help` and `-h` answer on stdout as they always
/// have, so they are not logged, and a run with no `--dir` has nowhere to log and prints as it
/// always has.
///
/// The cap comes from `--log-max-bytes` in the raw arguments because this runs before
/// `run_from_args` parses them: a start must not lose the first line to a log that rotated at the
/// wrong size.
pub fn install_from_args(args: &[String]) -> io::Result<Option<Logger>> {
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--version" | "--help" | "-h"))
    {
        return Ok(None);
    }
    let Some(dir) = after(args, "--dir") else {
        return Ok(None);
    };
    let max_bytes = after(args, "--log-max-bytes")
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| Limits::default().log_max_bytes);
    let path = DaemonPaths::new(PathBuf::from(dir)).log();
    install(&path, max_bytes).map(Some).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("open log {}: {error}", path.display()),
        )
    })
}

/// Write one line through the log from outside the relay thread.
pub fn write_line(line: &str) -> io::Result<()> {
    let Ok(writer) = writer() else {
        return process_log::write_line(line);
    };
    let stamped = process_log::stamp(line);
    match writer.submit(move || {
        let _ = process_log::record_stamped(&stamped);
    }) {
        Ok(()) => Ok(()),
        Err(()) => process_log::write_line(line),
    }
}

/// Flush the queued log lines to the file.
pub fn flush() {
    if let Some(Some(writer)) = WRITER.get() {
        writer.flush();
    }
    let _ = process_log::flush();
}

/// Write one daemon.log line from a monitor thread; a failed write goes to stderr, the only place left.
pub(crate) fn line(text: &str) {
    if let Err(error) = write_line(text) {
        eprintln!("{text} (daemon.log write failed: {error})");
    }
}

/// Write `frank-daemon pid <pid>: exiting: <reason>` before the process leaves.
pub fn exiting(reason: &str) {
    flush();
    process_log::exiting("frank-daemon", reason);
}

/// The text of a panic payload. `run_from_args` uses it for a panic it caught.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    process_log::panic_message(payload)
}

/// The panic hook, tagged `frank-daemon`.
pub fn install_panic_hook() {
    process_log::install_panic_hook("frank-daemon");
}

/// The daemon directory `--dir` names, for a caller that acts on it before `run_from_args`.
pub fn daemon_paths_from_args(args: &[String]) -> Option<DaemonPaths> {
    after(args, "--dir").map(|dir| DaemonPaths::new(PathBuf::from(dir)))
}

/// The value an argument list gives a flag.
fn after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let index = args.iter().position(|arg| arg == flag)?;
    args.get(index + 1).map(String::as_str)
}

/// The terminal to echo stamped lines to, or `None`. A daemon started detached writes to the log
/// only. A foreground one keeps printing to the terminal its operator is watching.
fn terminal_echo() -> Option<File> {
    // SAFETY: `fcntl` and `isatty` read a descriptor this process owns and touch no memory.
    unsafe {
        if libc::isatty(2) != 1 {
            return None;
        }
        let fd = libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3);
        if fd == -1 {
            return None;
        }
        Some(File::from_raw_fd(fd))
    }
}

/// Read the pipe until every write end closes, and write each line through the sink.
fn relay(mut reader: File, mut echo: Option<File>) -> io::Result<()> {
    let mut into = [0_u8; 8192];
    let mut line: Vec<u8> = Vec::new();
    let mut failed: Option<io::Error> = None;
    loop {
        let count = match reader.read(&mut into) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        line.extend_from_slice(&into[..count]);
        while let Some(end) = line.iter().position(|byte| *byte == b'\n') {
            let rest = line.split_off(end + 1);
            let mut text = std::mem::replace(&mut line, rest);
            text.pop();
            let text = String::from_utf8_lossy(&text).into_owned();
            failed = failed.or_else(|| write_one(echo.as_mut(), &text));
        }
    }
    if !line.is_empty() {
        let text = String::from_utf8_lossy(&line).into_owned();
        failed = failed.or_else(|| write_one(echo.as_mut(), &text));
    }
    if let Some(Some(writer)) = WRITER.get() {
        writer.flush();
    }
    let flushed = process_log::flush();
    match (failed, flushed) {
        (Some(error), _) => Err(error),
        (None, Err(error)) => Err(error),
        (None, Ok(())) => Ok(()),
    }
}

/// Write one line to the file and, for a foreground daemon, to the terminal. The first failure is
/// kept and later lines still get their chance, so a full disk does not end the daemon.
fn write_one(echo: Option<&mut File>, text: &str) -> Option<io::Error> {
    let stamped = process_log::stamp(text);
    if let Some(terminal) = echo {
        let _ = terminal.write_all(stamped.as_bytes());
    }
    let Ok(writer) = writer() else {
        return process_log::record_stamped(&stamped).err();
    };
    let queued = stamped.clone();
    match writer.submit(move || {
        let _ = process_log::record_stamped(&queued);
    }) {
        Ok(()) => None,
        Err(()) => process_log::record_stamped(&stamped).err(),
    }
}

// Source: crates/frank-daemon/src/log.rs at cd5a1377ec8
