//! The line a stop signal leaves from its own handler, so a signal is in `daemon.log` even when
//! nothing else in the process gets to run.
//!
//! `signal_drain` reads SIGTERM, SIGINT, SIGHUP and SIGQUIT on the daemon's one runtime thread. A
//! daemon whose runtime is not turning (a blocked call, a stall) therefore logs nothing for a
//! signal sent to it, and no line ever names the process that sent it. This installs a handler
//! under tokio's: tokio's registry is installed afterwards and calls the handler it replaced
//! first, so this one runs on whichever thread the kernel picks, turning runtime or not. It writes
//! `frank-daemon: received SIGTERM from pid 4242` to stderr and returns. stderr is the pipe the log
//! relay thread stamps and appends from, and that thread does not depend on the runtime.
//!
//! Only `write(2)` and integer formatting into a stack buffer run in the handler, because nothing
//! else is async-signal-safe. The sender's pid is read from `siginfo_t` where the `libc` crate
//! exposes it (macOS); elsewhere the line names the signal alone.
//!
//! Source: none (fresh-written). The panic hook this file's sibling module installs is not in this
//! crate yet (`crate::log::install_panic_hook` in the earlier codebase).

// The handler is POSIX only: `sigaction`, `siginfo_t`, `SA_SIGINFO` and `errno` have no Windows
// counterpart in `libc`, so the module, its `sender` import and the call in `note` compile on unix.
#![cfg(unix)]

use std::ffi::c_void;
use std::io;

use frank_proc::signal_sender::{record_sender, sender};
use libc::{c_int, siginfo_t};

/// One signal the drain driver treats as a stop.
struct Stop {
    number: c_int,
    name: &'static str,
    /// True when a disposition of ignore inherited from the launcher is kept. SIGHUP and SIGQUIT
    /// were never caught before the daemon drained on them, so `nohup frank-daemon` still ignores
    /// them; SIGTERM and SIGINT were always caught, so they are taken over whatever was inherited.
    keeps_ignore: bool,
}

const STOP: [Stop; 4] = [
    Stop {
        number: libc::SIGTERM,
        name: "SIGTERM",
        keeps_ignore: false,
    },
    Stop {
        number: libc::SIGINT,
        name: "SIGINT",
        keeps_ignore: false,
    },
    Stop {
        number: libc::SIGHUP,
        name: "SIGHUP",
        keeps_ignore: true,
    },
    Stop {
        number: libc::SIGQUIT,
        name: "SIGQUIT",
        keeps_ignore: true,
    },
];

/// Longest line the handler writes: the prefix, a signal name, the pid and the newline all fit.
const LINE_CAP: usize = 96;

/// The stop signals the daemon drains on, and the dispositions the note handler replaced.
pub struct Noted {
    /// Every stop signal the daemon takes, with its name: all four, less any ignored one that
    /// keeps its ignore.
    armed: Vec<(c_int, &'static str)>,
    previous: Vec<(c_int, libc::sigaction)>,
}

impl Noted {
    pub fn armed(&self) -> &[(c_int, &'static str)] {
        &self.armed
    }

    /// Put back what each handler replaced. Called when tokio could not take the signals over, so
    /// a signal still does what it did before the daemon touched it rather than being noted and
    /// swallowed.
    pub fn restore(&self) {
        for (signal, action) in &self.previous {
            // SAFETY: `action` is the struct `sigaction` filled in for this signal, and the old
            // action pointer may be null.
            unsafe { libc::sigaction(*signal, action, std::ptr::null_mut()) };
        }
    }
}

/// Install the note handler on every stop signal that is not an inherited ignore it keeps. Run
/// before tokio's own stop-signal streams, so tokio's handler chains to this one. A signal the
/// kernel refuses the handler for is still armed, because tokio's stream drains on it without the
/// note.
pub fn install() -> Noted {
    let mut noted = Noted {
        armed: Vec::new(),
        previous: Vec::new(),
    };
    for stop in &STOP {
        // SAFETY: a zeroed `sigaction` is a valid value for the kernel to overwrite.
        let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: a null new action only reads the current one into `previous`.
        let read = unsafe { libc::sigaction(stop.number, std::ptr::null(), &mut previous) };
        if read == 0 && stop.keeps_ignore && previous.sa_sigaction == libc::SIG_IGN {
            continue;
        }
        noted.armed.push((stop.number, stop.name));
        // SAFETY: a zeroed `sigaction` is a valid starting value, every field the kernel reads is
        // set below, and `sigaction` copies the struct.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        let handler: extern "C" fn(c_int, *mut siginfo_t, *mut c_void) = note;
        action.sa_sigaction = handler as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
        // SAFETY: `sa_mask` is the struct's own field.
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        // SAFETY: `action` is initialised, and the old-action pointer may be null.
        if unsafe { libc::sigaction(stop.number, &action, std::ptr::null_mut()) } != 0 {
            eprintln!(
                "frank-daemon: {} note handler install failed: {}",
                stop.name,
                io::Error::last_os_error()
            );
        } else if read == 0 {
            noted.previous.push((stop.number, previous));
        }
    }
    noted
}

fn name(signal: c_int) -> &'static str {
    STOP.iter()
        .find(|stop| stop.number == signal)
        .map_or("a signal", |stop| stop.name)
}

extern "C" fn note(signal: c_int, info: *mut siginfo_t, _context: *mut c_void) {
    let _errno = ErrnoGuard::save();
    let mut line = [0_u8; LINE_CAP];
    let mut len = 0;
    put(&mut line, &mut len, b"frank-daemon: received ");
    put(&mut line, &mut len, name(signal).as_bytes());
    // SAFETY: the kernel passes a valid `siginfo_t` to a handler installed with `SA_SIGINFO`.
    if let Some(pid) = unsafe { info.as_ref() }.and_then(sender) {
        // The handler's only other act: one atomic store in frank-proc's per-signal slot, so the
        // drain driver can name and describe the sender later, out of signal context.
        record_sender(signal, pid);
        put(&mut line, &mut len, b" from pid ");
        put_number(&mut line, &mut len, pid);
    }
    put(&mut line, &mut len, b"\n");
    // SAFETY: `line[..len]` is initialised, and `write` is async-signal-safe. A short line is
    // below `PIPE_BUF`, so the pipe takes it whole and it cannot interleave with another.
    unsafe { libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), len) };
}

fn put(into: &mut [u8; LINE_CAP], len: &mut usize, bytes: &[u8]) {
    let room = LINE_CAP - *len;
    let take = bytes.len().min(room);
    into[*len..*len + take].copy_from_slice(&bytes[..take]);
    *len += take;
}

fn put_number(into: &mut [u8; LINE_CAP], len: &mut usize, mut number: u32) {
    let mut digits = [0_u8; 10];
    let mut count = 0;
    loop {
        digits[count] = b'0' + (number % 10) as u8;
        count += 1;
        number /= 10;
        if number == 0 {
            break;
        }
    }
    digits[..count].reverse();
    put(into, len, &digits[..count]);
}

/// `write` sets `errno` on failure, and the code the signal interrupted may be about to read it.
struct ErrnoGuard(c_int);

impl ErrnoGuard {
    fn save() -> Self {
        // SAFETY: the slot is the calling thread's own `errno`.
        Self(unsafe { *errno_slot() })
    }
}

impl Drop for ErrnoGuard {
    fn drop(&mut self) {
        // SAFETY: the slot is the calling thread's own `errno`.
        unsafe { *errno_slot() = self.0 };
    }
}

#[cfg(target_os = "linux")]
unsafe fn errno_slot() -> *mut c_int {
    // SAFETY: the C library returns the calling thread's `errno` address.
    unsafe { libc::__errno_location() }
}

#[cfg(not(target_os = "linux"))]
unsafe fn errno_slot() -> *mut c_int {
    // SAFETY: the C library returns the calling thread's `errno` address.
    unsafe { libc::__error() }
}
