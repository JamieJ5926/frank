//! Who sent a stop signal. A handler installed by `install` stores the sender's pid in a slot per
//! signal, first sender wins; `take` reads and clears the slot, and `describe` names the pid's
//! command for the exit line. The handler does nothing but the atomic store, because only that is
//! async-signal-safe.
//!
//! The sender is read from `siginfo_t`. macOS names the command through `proc_pidinfo`. Linux names
//! it from `/proc/<pid>/cmdline`, and checks `/proc/<pid>/stat` field 22 so a reused pid is not
//! described as the sender. A signal queued across SIGSTOP arrives with `si_pid` 0, so no sender
//! is recorded for that delivery.

#[cfg(unix)]
use std::ffi::c_void;
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};

use libc::c_int;
#[cfg(unix)]
use libc::siginfo_t;

/// Signal numbers index the slots, so a slot exists for every signal the kernel can raise.
const SLOTS: usize = 65;

static SENDERS: [AtomicU32; SLOTS] = [const { AtomicU32::new(0) }; SLOTS];

/// Windows has no sigaction, so nothing is delivered to a handler here: senders are never recorded
/// and `take` returns None.
#[cfg(windows)]
pub fn install(_signals: &[c_int]) -> io::Result<()> {
    Ok(())
}

/// Install a handler that records the sender of each of `signals`. Install before any other handler
/// for the same signals: a handler installed later replaces this one, and nothing records then.
#[cfg(unix)]
pub fn install(signals: &[c_int]) -> io::Result<()> {
    let handler: extern "C" fn(c_int, *mut siginfo_t, *mut c_void) = record;
    for &signal in signals {
        // SAFETY: a zeroed `sigaction` is a valid starting value; the fields the kernel reads are
        // set below, and `sigaction` copies the struct.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = handler as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
        // SAFETY: `sa_mask` is the struct's own field.
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        // SAFETY: `action` is initialised, and the old-action pointer may be null.
        if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Put these signals back to the default disposition. `install` replaces whatever was there, and a
/// recorder left in place swallows a later stop that nothing is waiting for.
#[cfg(unix)]
pub fn restore_default(signals: &[c_int]) {
    for &signal in signals {
        // SAFETY: a zeroed `sigaction` is a valid starting value; `SIG_DFL` is the default handler.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = libc::SIG_DFL;
        // SAFETY: `action` is initialised, and the old-action pointer may be null.
        if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
            eprintln!(
                "frank-proc: restore signal {signal} to SIG_DFL failed: {}",
                io::Error::last_os_error()
            );
        }
    }
}

#[cfg(not(unix))]
pub fn restore_default(_signals: &[c_int]) {}

#[cfg(unix)]
extern "C" fn record(signal: c_int, info: *mut siginfo_t, _context: *mut c_void) {
    let Some(slot) = usize::try_from(signal).ok().and_then(|s| SENDERS.get(s)) else {
        return;
    };
    // SAFETY: the kernel passes a valid `siginfo_t` to a handler installed with `SA_SIGINFO`.
    if let Some(pid) = unsafe { info.as_ref() }.and_then(sender) {
        let _ = slot.compare_exchange(0, pid, Ordering::AcqRel, Ordering::Acquire);
    }
}
/// Record `pid` as a sender of `signal`, first sender wins. The one store a signal handler may
/// make: a single atomic compare-exchange, no allocation, file or lock. A pid of 0 (a signal
/// queued across SIGSTOP) records nothing. Callable from another crate's handler (the daemon's
/// note handler) beside this crate's own `record`.
pub fn record_sender(signal: c_int, pid: u32) {
    if pid == 0 {
        return;
    }
    let Some(slot) = usize::try_from(signal).ok().and_then(|s| SENDERS.get(s)) else {
        return;
    };
    let _ = slot.compare_exchange(0, pid, Ordering::AcqRel, Ordering::Acquire);
}

/// The pid that the signal's first recorded sender had, cleared so the next signal starts fresh.
/// None when no sender was recorded.
pub fn take(signal: c_int) -> Option<u32> {
    let slot = SENDERS.get(usize::try_from(signal).ok()?)?;
    match slot.swap(0, Ordering::AcqRel) {
        0 => None,
        pid => Some(pid),
    }
}

/// The pid that sent the signal, or None when the kernel reports no pid (zero). A terminal hangup
/// carries the pid of the process that closed the terminal, and only sometimes.
#[cfg(target_os = "macos")]
pub fn sender(info: &siginfo_t) -> Option<u32> {
    u32::try_from(info.si_pid).ok().filter(|pid| *pid != 0)
}

#[cfg(target_os = "linux")]
pub fn sender(info: &siginfo_t) -> Option<u32> {
    // SAFETY: `si_pid` is the sender the kernel wrote into this `siginfo_t` for a `SA_SIGINFO`
    // handler. It is 0 when the signal was pending across SIGSTOP.
    let pid = unsafe { info.si_pid() };
    u32::try_from(pid).ok().filter(|pid| *pid != 0)
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
pub fn sender(_info: &siginfo_t) -> Option<u32> {
    None
}

/// `signal {name}`, plus ` from pid N (cmd)` when a sender was recorded for `number`.
/// `max_chars` is `chat.exitSenderArgvMaxChars`: 0 names the pid and drops the command.
pub fn exit_reason(number: c_int, name: &str, max_chars: usize) -> String {
    taken_reason(number, name, max_chars).unwrap_or_else(|| format!("signal {name}"))
}

/// The exit reason when a sender was recorded for `number`, or None when the slot is empty.
/// A stop that arrives after `install` and before tokio's handler is only in the slot.
pub fn taken_reason(number: c_int, name: &str, max_chars: usize) -> Option<String> {
    let pid = take(number)?;
    let command = describe(pid, max_chars);
    let sender = if command.is_empty() {
        format!(" from pid {pid}")
    } else {
        format!(" from pid {pid} {command}")
    };
    Some(format!("signal {name}{sender}"))
}

const UNREADABLE: &str = "(command unreadable)";
#[cfg(any(target_os = "macos", target_os = "linux"))]
const EXITED: &str = "(exited)";

/// The parenthetical that names the command of `pid`, its argv joined by spaces and cut to
/// `max_chars` characters. `(exited)` when the pid is gone, or was reused by another process
/// while its argv was read; `(command unreadable)` for any other failure. A zero `max_chars`
/// returns an empty string before the pid is read, so the caller prints the pid alone.
#[cfg(target_os = "macos")]
pub fn describe(pid: u32, max_chars: usize) -> String {
    // A zero cap drops the command, so there is nothing to read.
    if max_chars == 0 {
        return String::new();
    }
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return UNREADABLE.to_owned();
    };
    let before = match start_secs(pid) {
        Ok(secs) => secs,
        Err(error) => {
            return if is_gone(&error) { EXITED } else { UNREADABLE }.to_owned();
        }
    };
    let args = argv(pid);
    // A pid that exits during the argv read fails the sysctl with a code that says nothing about
    // why, so the start time decides: gone or reused means exited, whatever the argv read said.
    match start_secs(pid) {
        Ok(after) if after == before => {}
        Ok(_) => return EXITED.to_owned(),
        Err(error) if is_gone(&error) => return EXITED.to_owned(),
        Err(_) => return UNREADABLE.to_owned(),
    }
    let Some(args) = args else {
        return UNREADABLE.to_owned();
    };
    let joined: String = args.join(" ").chars().take(max_chars).collect();
    format!("({joined})")
}

#[cfg(target_os = "linux")]
pub fn describe(pid: u32, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let before = match linux_start(pid) {
        Ok(ticks) => ticks,
        Err(error) if is_gone(&error) => return EXITED.to_owned(),
        Err(_) => return UNREADABLE.to_owned(),
    };
    let args = linux_argv(pid);
    match linux_start(pid) {
        Ok(after) if after == before => {}
        Ok(_) => return EXITED.to_owned(),
        Err(error) if is_gone(&error) => return EXITED.to_owned(),
        Err(_) => return UNREADABLE.to_owned(),
    }
    let Some(args) = args else {
        return UNREADABLE.to_owned();
    };
    let joined: String = args.join(" ").chars().take(max_chars).collect();
    format!("({joined})")
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn describe(_pid: u32, _max_chars: usize) -> String {
    UNREADABLE.to_owned()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn is_gone(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ESRCH) || error.kind() == io::ErrorKind::NotFound
}

/// Start time in clock ticks, field 22 of `/proc/<pid>/stat`. A reused pid has a different value.
#[cfg(target_os = "linux")]
fn linux_start(pid: u32) -> io::Result<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            io::Error::from_raw_os_error(libc::ESRCH)
        } else {
            error
        }
    })?;
    let after = stat
        .rfind(')')
        .ok_or_else(|| io::Error::other("stat has no command"))?;
    let fields: Vec<&str> = stat[after + 1..].split_whitespace().collect();
    // proc(5) field 22 is index 19 once the state field (3) is index 0.
    fields
        .get(19)
        .and_then(|ticks| ticks.parse().ok())
        .ok_or_else(|| io::Error::other("stat has no starttime"))
}

/// The argv of `pid`, as `describe` reads it. None when the argv is unreadable (gone, another
/// user's process, or an unsupported platform).
pub fn process_argv(pid: i32) -> Option<Vec<String>> {
    #[cfg(target_os = "macos")]
    {
        argv(pid)
    }
    #[cfg(target_os = "linux")]
    {
        u32::try_from(pid).ok().and_then(linux_argv)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "linux")]
fn linux_argv(pid: u32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let args: Vec<String> = bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    if args.is_empty() { None } else { Some(args) }
}

/// The process's start time in whole seconds, the value that changes when a pid is reused.
#[cfg(target_os = "macos")]
fn start_secs(pid: libc::pid_t) -> io::Result<u64> {
    // SAFETY: `proc_bsdinfo` is plain integers and byte arrays, and the kernel fills it on success.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).unwrap_or(c_int::MAX);
    // SAFETY: `info` is a `proc_bsdinfo` and `size` is its size, so the kernel writes within it.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if written == size {
        Ok(info.pbi_start_tvsec)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The argv of `pid` from `KERN_PROCARGS2`, whose buffer is an argc word, the executable path, NUL
/// padding, then the argv strings each ended by NUL.
#[cfg(target_os = "macos")]
fn argv(pid: libc::pid_t) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut len: libc::size_t = 0;
    // SAFETY: a null buffer asks the kernel only for the size into `len`.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    let mut buf = vec![0_u8; len];
    // SAFETY: `buf` has `len` bytes, and the kernel writes at most that and sets `len` to the count.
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
    {
        return None;
    }
    buf.truncate(len);
    parse_procargs2(&buf)
}

#[cfg(target_os = "macos")]
fn parse_procargs2(buf: &[u8]) -> Option<Vec<String>> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
    let rest = &buf[4..];
    let exec_end = rest.iter().position(|&b| b == 0)?;
    let rest = &rest[exec_end..];
    let first_arg = rest.iter().position(|&b| b != 0)?;
    let mut rest = &rest[first_arg..];
    let mut args = Vec::new();
    for _ in 0..usize::try_from(argc).unwrap_or(0) {
        let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        args.push(String::from_utf8_lossy(&rest[..end]).into_owned());
        rest = rest.get(end + 1..).unwrap_or(&[]);
    }
    Some(args)
}
