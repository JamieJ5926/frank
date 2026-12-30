//! The daemon's own exit history: the rows in `restarts.tsv` beside `daemon.log`, the exit and
//! crash lines in the log tail, and the idle-tick loop lags. `frank doctor` prints one `last exit`
//! row from this and the operator-stop refusal names the recorded stop, so an operator does not
//! read a timed-out CLI call or a stopped daemon as a crash loop.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use frank_machine::process_log::ROTATED_SUFFIX;
use frank_rpc::daemon::{DaemonPaths, build_id};

/// How much of each log file the readers look at.
const TAIL_BYTES: u64 = 2 * 1024 * 1024;
/// The loop lag a doctor row counts, in milliseconds.
const LAG_OVER_MS: u64 = 10_000;
/// The window the counts cover.
const WINDOW_HOURS: i64 = 24;

/// The classification of one daemon exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitKind {
    Crash,
    Reload,
    OperatorStop,
    Unknown,
}

impl ExitKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Crash => "crash",
            Self::Reload => "reload",
            Self::OperatorStop => "operator-stop",
            Self::Unknown => "unknown",
        }
    }
}

/// One exit event: when it happened, how it is classified, and what the row or log said about it.
#[derive(Clone, Debug)]
pub struct Exit {
    pub kind: ExitKind,
    pub time: String,
    pub reason: String,
}

/// What `frank doctor` prints in its `last exit` row.
pub struct Summary {
    pub last: Option<Exit>,
    pub reloads_24h: usize,
    pub stops_24h: usize,
    pub crashes_24h: usize,
    pub lag_over_10s_24h: usize,
    pub lag_max_ms_24h: u64,
}

/// The newest recorded operator stop from a `stop` row: its time and its caller column.
pub struct StopInfo {
    pub time: String,
}

struct Row {
    time: String,
    at: DateTime<Utc>,
    why: String,
    old: String,
    new: String,
    detail: Option<String>,
}

struct Event {
    at: DateTime<Utc>,
    time: String,
    kind: ExitKind,
    reason: String,
    durable: bool,
}

/// Append a `crash` row to `restarts.tsv` for an unexpected exit (a caught panic, a fatal error, an
/// idle exit): the current build as the old build, `-` as the new build, and the panic or idle note
/// as the detail column. A write failure is reported on stderr and never changes the exit code.
pub fn record_crash(paths: &DaemonPaths, detail: &str) {
    let old = build_id()
        .sha
        .strip_suffix("-dirty")
        .unwrap_or(build_id().sha);
    let time = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    if let Err(error) = frank_rpc::daemon::restart_log::append(
        paths.dir(),
        &time,
        "crash",
        old,
        "-",
        0,
        Some(detail),
    ) {
        eprintln!("frank-daemon: crash row not written: {error}");
    }
}

/// The rows of `restarts.tsv` in `dir`, in file order. Unparseable lines are skipped.
fn rows(dir: &Path) -> Vec<Row> {
    let Ok(text) = std::fs::read_to_string(dir.join(frank_rpc::daemon::restart_log::RESTARTS_FILE))
    else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 5 {
                return None;
            }
            let at = DateTime::parse_from_rfc3339(fields[0])
                .ok()?
                .with_timezone(&Utc);
            let detail = fields
                .get(5)
                .map(|detail| detail.trim())
                .filter(|detail| !detail.is_empty())
                .map(str::to_owned);
            Some(Row {
                time: fields[0].to_owned(),
                at,
                why: fields[1].to_owned(),
                old: fields[2].to_owned(),
                new: fields[3].to_owned(),
                detail,
            })
        })
        .collect()
}

/// The newest `stop` row's time and caller, when `restarts.tsv` has one.
pub fn last_operator_stop(dir: &Path) -> Option<StopInfo> {
    rows(dir)
        .into_iter()
        .rev()
        .find(|row| row.why == "stop")
        .map(|row| StopInfo { time: row.time })
}

/// Ignore a row that records a start rather than an exit.
fn row_event(row: Row) -> Option<Event> {
    let kind = match row.why.as_str() {
        "crash" => ExitKind::Crash,
        "install" | "manual" => ExitKind::Reload,
        "stop" | "signal" => ExitKind::OperatorStop,
        _ => return None,
    };
    let reason = match kind {
        ExitKind::Reload => format!("build {} -> {}", row.old, row.new),
        _ => row.detail.unwrap_or_else(|| row.why.clone()),
    };
    Some(Event {
        at: row.at,
        time: row.time,
        kind,
        reason,
        durable: true,
    })
}

/// The tail of `path`, or an empty string when it cannot be read.
fn read_tail(path: &Path) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    if file
        .seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))
        .is_err()
    {
        return String::new();
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `daemon.log.1` then `daemon.log` in `dir`, each bounded to its last [`TAIL_BYTES`].
fn log_text(dir: &Path) -> String {
    let current = dir.join(frank_rpc::daemon::LOG_FILE);
    let mut old_name = current.as_os_str().to_os_string();
    old_name.push(ROTATED_SUFFIX);
    let old = read_tail(&PathBuf::from(old_name));
    let new = read_tail(&current);
    format!("{old}\n{new}")
}

/// The reason of a daemon exit line, with the pid dropped. It accepts a `frank-daemon` line with
/// `pid N: ` after `exiting: `. A line whose pid stands only in the prefix is left out: a drain
/// start and a refused start are not exits, and a crash writes its own durable row.
pub(crate) fn exiting_reason(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("frank-daemon")?;
    let after = rest.split_once("exiting: ")?.1.strip_prefix("pid ")?;
    after.split_once(": ").map(|(_, reason)| reason)
}

/// How a daemon exit line's reason classifies. A stop signal, a drain and a forced exit are an
/// operator stop; a panic, fatal error, failed reload exec or idle exit is a crash; a reload is a
/// restart into another build.
fn classify_reason(reason: &str) -> ExitKind {
    if reason.starts_with("new binary installed")
        || reason.starts_with("explicit reload")
        || reason.starts_with("wire handover received")
    {
        ExitKind::Reload
    } else if reason.starts_with("panic:")
        || reason.starts_with("fatal error:")
        || reason.starts_with("idle for ")
        || reason.contains("daemon exit: idle exit")
        || reason.contains("self-reload exec failed")
    {
        ExitKind::Crash
    } else if reason.contains(" received")
        || reason.contains("draining")
        || reason.contains("drain ")
        || reason.contains("forcing exit")
        || reason.contains("daemon exit: stopped")
    {
        ExitKind::OperatorStop
    } else {
        ExitKind::Unknown
    }
}

/// The event a daemon.log line records, when it is an exit or a crash.
fn log_event(text: &str, time: &str, at: DateTime<Utc>) -> Option<Event> {
    let event = |kind: ExitKind, reason: String| Event {
        at,
        time: time.to_owned(),
        kind,
        reason,
        durable: false,
    };
    if let Some(reason) = exiting_reason(text) {
        return Some(event(classify_reason(reason), reason.to_owned()));
    }
    if let Some(rest) = text.strip_prefix("frank-daemon: panic in thread ") {
        return Some(event(ExitKind::Crash, format!("panic in thread {rest}")));
    }
    if let Some(rest) = text.strip_prefix("frank: sessions writer: a write panicked for ") {
        return Some(event(
            ExitKind::Crash,
            format!("sessions writer panic for {rest}"),
        ));
    }
    if let Some(rest) = text.strip_prefix("frank-daemon: unclean exit: ") {
        let cause = rest
            .split_once("no exit logged: ")
            .map_or(rest, |(_, cause)| cause);
        let kind = if cause.contains("SIGTERM")
            || cause.contains("SIGINT")
            || cause.contains("SIGHUP")
            || cause.contains("SIGQUIT")
        {
            ExitKind::OperatorStop
        } else {
            ExitKind::Crash
        };
        return Some(event(kind, format!("unclean exit: {cause}")));
    }
    if let Some(rest) = text.strip_prefix("frank daemon stop: asked by ") {
        return Some(event(ExitKind::OperatorStop, rest.to_owned()));
    }
    None
}

/// The loop lag in a `frank-daemon: loop lag ms=<n> last=<arm> cpu_ms=<n>` line.
fn loop_lag_ms(text: &str) -> Option<u64> {
    let rest = text.strip_prefix("frank-daemon: loop lag ms=")?;
    rest.split_whitespace().next()?.parse().ok()
}

/// Merge events of one kind close together (a panic's hook, exiting line and crash row are one
/// crash; a stop's signal row, stop row and the next start's unclean line are one stop, which can
/// land tens of seconds apart when the daemon was force-killed). A durable row wins the merged
/// event's time and reason over a log line.
fn merge_events(events: &mut Vec<Event>) -> Vec<Event> {
    events.sort_by_key(|event| event.at);
    let mut merged: Vec<Event> = Vec::new();
    for event in events.drain(..) {
        if let Some(last) = merged.last_mut() {
            let window_ms = match (last.kind, last.durable && event.durable) {
                (ExitKind::OperatorStop, false) => 60_000,
                _ => 5_000,
            };
            if last.kind == event.kind && (event.at - last.at).num_milliseconds() <= window_ms {
                if event.durable {
                    *last = event;
                }
                continue;
            }
        }
        merged.push(event);
    }
    merged
}

/// The exit history in `dir` at `now`: the last exit, the 24-hour counts and the 24-hour loop lag.
pub fn summary_at(dir: &Path, now: DateTime<Utc>) -> Summary {
    let since = now - Duration::hours(WINDOW_HOURS);
    let mut events: Vec<Event> = rows(dir).into_iter().filter_map(row_event).collect();
    let mut lag_over_10s_24h = 0usize;
    let mut lag_max_ms_24h = 0u64;
    for line in log_text(dir).lines() {
        let Some((time, text)) = line.split_once(' ') else {
            continue;
        };
        let Ok(at) = DateTime::parse_from_rfc3339(time) else {
            continue;
        };
        let at = at.with_timezone(&Utc);
        if let Some(ms) = loop_lag_ms(text) {
            if at >= since && ms > LAG_OVER_MS {
                lag_over_10s_24h += 1;
                lag_max_ms_24h = lag_max_ms_24h.max(ms);
            }
            continue;
        }
        if let Some(event) = log_event(text, time, at) {
            events.push(event);
        }
    }
    let merged = merge_events(&mut events);
    let mut reloads_24h = 0usize;
    let mut stops_24h = 0usize;
    let mut crashes_24h = 0usize;
    for event in &merged {
        if event.at < since {
            continue;
        }
        match event.kind {
            ExitKind::Reload => reloads_24h += 1,
            ExitKind::OperatorStop => stops_24h += 1,
            ExitKind::Crash => crashes_24h += 1,
            ExitKind::Unknown => {}
        }
    }
    let last = merged.last().map(|event| Exit {
        kind: event.kind,
        time: event.time.clone(),
        reason: event.reason.clone(),
    });
    Summary {
        last,
        reloads_24h,
        stops_24h,
        crashes_24h,
        lag_over_10s_24h,
        lag_max_ms_24h,
    }
}

/// The exit history in `dir` at the current time.
pub fn summary(dir: &Path) -> Summary {
    summary_at(dir, Utc::now())
}
