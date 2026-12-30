//! Says how the previous daemon ended, from what is knowable: the exit marker and caught-signal
//! lines in daemon.log, the activation record and, on macOS, a crash report (see [`exit_logged`]).
//!
//! The record is the previous daemon's last `activation.json` publish. Its `heartbeat_ms` is the
//! last time that daemon was alive, stamped on each beat. The boot time and the crash report are
//! macOS facts; on other systems they are absent, and the cause says which fact is missing.

use std::path::{Path, PathBuf};

use frank_rpc::daemon::ActivationRecord;

/// How far back from the end of daemon.log the readers look.
const TAIL_BYTES: u64 = 1024 * 1024;

/// A stop signal daemon.log says a daemon caught, with the sender's pid when the kernel gave one.
#[derive(Clone)]
pub struct CaughtSignal {
    pub name: String,
    pub from: Option<u32>,
}

/// A run's end as daemon.log recorded it: the pid on its `frank-daemon pid <pid>: exiting:` line,
/// the stop signal bound to that pid, and whether a `frank daemon stop: asked by` line preceded the
/// exit (the CLI already logged that stop). A signal or ask binds to the pid whose exit lines follow it.
pub struct ExitRecord {
    pub pid: u32,
    pub signal: Option<CaughtSignal>,
    pub asked: bool,
}

/// How the previous daemon's run ended in daemon.log: its exit, and the stop signal caught after
/// that exit line (the signalled-and-killed case).
pub struct Previous {
    pub exit: Option<ExitRecord>,
    pub after_exit: Option<CaughtSignal>,
}

/// What a crash report says about the crash.
pub struct CrashReport {
    pub path: PathBuf,
    pub signal: Option<String>,
    pub subtype: Option<String>,
    pub faulting_thread: Option<u32>,
}

/// The last 1 MiB of the file at `log`, or `None` when it cannot be read.
fn read_tail(log: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(log).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))
        .ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    Some(String::from_utf8_lossy(&tail).into_owned())
}

/// The Unix milliseconds of the RFC 3339 stamp `process_log` gives each line.
fn stamp_ms(line: &str) -> Option<i64> {
    let stamp = line.split(' ').next().unwrap_or_default();
    chrono::DateTime::parse_from_rfc3339(stamp)
        .ok()
        .map(|at| at.timestamp_millis())
}

/// The pid of a `frank-daemon pid <pid>: exiting: ` line that also carries the nested
/// `exiting: pid <pid>: ` marker. The drain-start line (`frank-daemon pid <pid>: exiting: SIGTERM
/// received, draining ...`) has no nested marker and is not an exit.
fn exiting_pid(line: &str) -> Option<u32> {
    let rest = line.split_once("frank-daemon pid ")?.1;
    let (pid, rest) = rest.split_once(':')?;
    if !rest.starts_with(" exiting: ") {
        return None;
    }
    let pid: u32 = pid.parse().ok()?;
    // The marker is checked on the whole line: the outer `exiting: ` prefix is already consumed above.
    line.contains(&format!("exiting: pid {pid}: ")).then_some(pid)
}

/// The signal of a `frank-daemon: received <SIG>` line, with ` from pid <N>` when it has one.
fn received_signal(line: &str) -> Option<CaughtSignal> {
    let rest = line.split_once("frank-daemon: received ")?.1;
    let (name, tail) = rest.split_once(' ').unwrap_or((rest, ""));
    let from = tail
        .strip_prefix("from pid ")
        .and_then(|pid| pid.split(' ').next()?.parse().ok());
    Some(CaughtSignal {
        name: name.to_owned(),
        from,
    })
}

/// Whether the line is the CLI's `frank daemon stop: asked by` note.
fn stop_asked(line: &str) -> bool {
    line.contains("frank daemon stop: asked by")
}

/// How the newest run in the last 1 MiB of `log` ended, and the stop signal caught after that
/// (a signal with no exit line after it is the signalled-and-killed case). `after_exit` is only a
/// signal stamped at or after `since_ms`, the previous record's last heartbeat; `None` applies no
/// time bound. Lines stamped at or after `started_ms` were written by this process and are
/// skipped, and when `predecessor` is known only its exit lines count, so neither this run's own
/// caught signal nor a refused concurrent launch's exit marker is read as the previous run's.
pub fn previous_end(
    log: &Path,
    since_ms: Option<u64>,
    started_ms: i64,
    predecessor: Option<u32>,
) -> Previous {
    let Some(tail) = read_tail(log) else {
        return Previous {
            exit: None,
            after_exit: None,
        };
    };
    let mut exit = None;
    let mut pending: Option<(CaughtSignal, Option<i64>)> = None;
    let mut asked_pending = false;
    let mut bound: Option<(u32, Option<CaughtSignal>, bool)> = None;
    for line in tail.lines() {
        let at = stamp_ms(line);
        if at.is_some_and(|at| at >= started_ms) {
            continue;
        }
        if let Some(pid) = exiting_pid(line) {
            if predecessor.is_some_and(|predecessor| predecessor != pid) {
                continue;
            }
            // A fresh signal rebinds even on the same pid: an exec keeps the pid, so one pid can
            // log a reload's exit and, later, the exit of the stop signal it caught.
            if bound.as_ref().map(|(at, _, _)| *at) != Some(pid)
                || pending.is_some()
                || asked_pending
            {
                bound = Some((
                    pid,
                    pending.take().map(|(signal, _)| signal),
                    std::mem::take(&mut asked_pending),
                ));
            }
            exit = bound.as_ref().map(|(pid, signal, asked)| ExitRecord {
                pid: *pid,
                signal: signal.clone(),
                asked: *asked,
            });
        } else if let Some(signal) = received_signal(line) {
            pending = Some((signal, at));
        } else if stop_asked(line) {
            asked_pending = true;
        }
    }
    let after_exit = pending
        .filter(|(_, at)| {
            since_ms.is_none_or(|since| at.is_some_and(|at| at >= since as i64))
        })
        .map(|(signal, _)| signal);
    Previous { exit, after_exit }
}

/// The cause text for a clean exit by a caught stop signal.
pub fn clean_cause(signal: &CaughtSignal) -> String {
    match signal.from {
        Some(from) => format!("{} from pid {from}", signal.name),
        None => signal.name.clone(),
    }
}

/// The cause text for a previous daemon that left its record open and logged no exit: the caught
/// signal and the crash report when there are any, then the facts the record could not give.
pub fn unclean_cause(
    previous: &ActivationRecord,
    boot_ms: Option<u64>,
    signal: Option<&CaughtSignal>,
    report: Option<&CrashReport>,
) -> String {
    let crash = report.map(|report| {
        let name = report
            .path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let what = [report.signal.as_deref(), report.subtype.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        match report.faulting_thread {
            Some(thread) => format!("{what} (faulting thread {thread}, report {name})"),
            None => format!("{what} (report {name})"),
        }
    });
    let mut cause = match (signal, crash) {
        (Some(signal), None) => format!("{} (caught, no exit recorded)", clean_cause(signal)),
        (None, Some(crash)) => format!("no clean exit: {crash}"),
        (Some(signal), Some(crash)) => {
            format!("{} (caught) then {crash}", clean_cause(signal))
        }
        (None, None) => "no clean exit, no record: no crash report, no signal caught".to_owned(),
    };
    if matches!(
        (previous.heartbeat_ms, boot_ms),
        (Some(heartbeat), Some(boot)) if boot > heartbeat
    ) {
        cause.push_str(" (host restarted since the last heartbeat)");
    }
    if previous.heartbeat_ms.is_none() {
        cause.push_str(" (no heartbeat in the record)");
    }
    if boot_ms.is_none() {
        cause.push_str(" (no boot time)");
    }
    cause
}

/// Whether the file at `log` has a line with `exiting: pid {pid}: ` in its last 1 MiB, stamped at or
/// after `since_ms` (the previous record's last heartbeat). The marker is written on each exit path;
/// an exec keeps the pid, so a marker from before the record's last beat belongs to an earlier run
/// of the same pid and does not say this run exited. A missing or unreadable file, or no `since_ms`,
/// is `false`.
pub fn exit_logged(log: &Path, pid: u32, since_ms: Option<u64>) -> bool {
    let Some(tail) = read_tail(log) else {
        return false;
    };
    let Some(since_ms) = since_ms else {
        return false;
    };
    let marker = format!("exiting: pid {pid}: ");
    tail.lines().any(|line| {
        line.contains(&marker) && stamp_ms(line).is_some_and(|at| at >= since_ms as i64)
    })
}

/// The host's boot time in Unix milliseconds, from `kern.boottime`.
#[cfg(target_os = "macos")]
pub fn boot_time_ms() -> Option<u64> {
    let name = std::ffi::CString::new("kern.boottime").ok()?;
    let mut boot = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut len = std::mem::size_of::<libc::timeval>();
    // SAFETY: `boot` and `len` are live for the call and `len` is the size of `boot`; no new value
    // is passed.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut boot as *mut libc::timeval).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let sec = u64::try_from(boot.tv_sec).ok()?;
    let usec = u64::try_from(boot.tv_usec).ok()?;
    Some(sec * 1000 + usec / 1000)
}

#[cfg(not(target_os = "macos"))]
pub fn boot_time_ms() -> Option<u64> {
    None
}

/// The newest crash report under `~/Library/Logs/DiagnosticReports` for a `frank-daemon` process
/// with this pid. A report's body carries the pid as `"pid" : <n>,` on its own line, within its
/// first 8 KiB; the signal, subtype and faulting thread are read from its first 1 MiB.
///
/// `after_ms` is the previous daemon's `heartbeat_ms`: a report written for this process is written
/// after its last heartbeat, so an older report names an earlier process that held the same pid.
/// `None` applies no time bound.
#[cfg(target_os = "macos")]
pub fn diagnostic_report_for(pid: u32, after_ms: Option<u64>) -> Option<CrashReport> {
    use std::io::Read;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    const HEAD_BYTES: usize = 8192;
    let dir = PathBuf::from(std::env::var_os("HOME")?).join("Library/Logs/DiagnosticReports");
    let floor = after_ms.map(|ms| UNIX_EPOCH + Duration::from_millis(ms));
    let needle = format!("\"pid\" : {pid},");
    let mut newest: Option<(SystemTime, CrashReport)> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with("frank-daemon")
        {
            continue;
        }
        let path = entry.path();
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut body = Vec::new();
        if file.take(TAIL_BYTES).read_to_end(&mut body).is_err() {
            continue;
        }
        let body = String::from_utf8_lossy(&body);
        let head = body.get(..HEAD_BYTES.min(body.len())).unwrap_or(&body);
        if !head.lines().any(|line| line.trim() == needle) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else {
            continue;
        };
        if floor.is_some_and(|floor| modified < floor) {
            continue;
        }
        if newest.as_ref().is_none_or(|(at, _)| modified > *at) {
            let report = CrashReport {
                path,
                signal: report_field(&body, "signal"),
                subtype: report_field(&body, "subtype").map(|text| {
                    // `FS pagein error: 22 Invalid argument` names the errno after the kind.
                    match text.split_once(": ") {
                        Some((kind, rest)) if rest.starts_with(|c: char| c.is_ascii_digit()) => {
                            kind.to_owned()
                        }
                        _ => text,
                    }
                }),
                faulting_thread: report_field(&body, "faultingThread")
                    .and_then(|text| text.parse().ok()),
            };
            newest = Some((modified, report));
        }
    }
    newest.map(|(_, report)| report)
}

/// The value of `"<key>"` in a crash report, after its `:` and any spaces. Both spellings occur:
/// `"pid" : 1892,` has a space before the colon, while the `"exception"` block of a real report
/// (`frank-daemon-2026-12-10-222424.ips`, line 44) has `"signal":"SIGBUS"` with none. The value is
/// a quoted string up to its closing quote, or a bare value up to the next `,`, `}` or line end.
#[cfg(target_os = "macos")]
fn report_field(body: &str, key: &str) -> Option<String> {
    let rest = body.split_once(&format!("\"{key}\""))?.1.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let value = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => rest.split([',', '}', '\n']).next()?,
    };
    Some(value.trim().to_owned())
}

#[cfg(not(target_os = "macos"))]
pub fn diagnostic_report_for(_pid: u32, _after_ms: Option<u64>) -> Option<CrashReport> {
    None
}
