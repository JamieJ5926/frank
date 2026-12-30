//! `frank daemon log --restarts`: one row per daemon restart (time, why, old build, new build,
//! turns cut). Rows come from `restarts.tsv` beside the log, written once per exec before it runs.
//! Restarts still in `daemon.log.1` and `daemon.log` merge in: a log row with the same why and new
//! build whose window (exit to `ready`) holds the durable row's time gives it turns resumed and
//! lanes revived; a `signal` row pairs at the signal instead, consecutively in time order;
//! unmatched log rows print as history.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use chrono::{DateTime, FixedOffset};

use crate::daemon_out;
use crate::exit_history::exiting_reason;

/// The durable restart file beside `daemon.log`, one row per reload.
const RESTARTS_FILE: &str = "restarts.tsv";

/// One daemon restart.
#[derive(Debug, PartialEq)]
struct Restart {
    time: String,
    at: DateTime<FixedOffset>,
    why: &'static str,
    /// What the daemon found about its predecessor's death; `-` for any other restart.
    cause: String,
    old_build: String,
    new_build: String,
    turns_cut: String,
    /// `None` for a durable row no log row matched: its counts were never captured.
    turns_resumed: Option<usize>,
    lanes_revived: Option<usize>,
    /// `None` for a crash: the log carries no time of death, only the successor's start.
    unreachable_secs: Option<f64>,
    /// The `ready` line that closes a log restart; `None` for a durable row, which has no log window.
    ends: Option<DateTime<FixedOffset>>,
}

/// An exit that waits for the `ready` line of the daemon that replaces it.
struct Exit {
    at: DateTime<FixedOffset>,
    time: String,
    why: &'static str,
    cause: String,
    turns_cut: String,
    /// The exiting daemon's build. Only an unclean exit's line names it.
    build: Option<String>,
}

/// The token after the first `key` token of `text`.
fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let mut words = text.split_whitespace();
    words.by_ref().find(|word| *word == key)?;
    words.next()
}

/// A build sha without the `-dirty` suffix the writer strips (`running_sha()`), so a log's ready
/// line and a durable row name one build the same way.
fn strip_dirty(build: &str) -> String {
    build.strip_suffix("-dirty").unwrap_or(build).to_string()
}

/// The exit an exit reason starts, or `None` when the exit is not a restart. `rest` is the reason
/// `exiting_reason` returned.
fn exit_of(rest: &str, time: &str, at: DateTime<FixedOffset>) -> Option<Exit> {
    let why = if rest.starts_with("wire handover received") || rest.starts_with("explicit reload") {
        "manual"
    } else if rest.starts_with("new binary installed") {
        "install"
    } else {
        return None;
    };
    Some(Exit {
        at,
        time: time.to_string(),
        why,
        cause: "-".to_string(),
        turns_cut: field(rest, "and")?.to_string(),
        build: None,
    })
}

/// A line the daemon writes at start about its predecessor's death: the text after the pid, the
/// row's why, and the marker that precedes the cause. An unclean exit logged no exit; a `signal`
/// exit was a caught stop signal.
fn death_line(text: &str) -> Option<(&str, &'static str, &'static str)> {
    let (rest, why, marker) = if let Some(rest) =
        text.strip_prefix("frank-daemon: unclean exit: the previous daemon, pid ")
    {
        (rest, "crash", "with no exit logged: ")
    } else {
        let rest = text.strip_prefix("frank-daemon: the previous daemon, pid ")?;
        (rest, "signal", ", exited on ")
    };
    rest.contains(marker).then_some((rest, why, marker))
}

/// Restarts in the text of the two files, the older file first.
fn parse(old: &str, current: &str) -> Vec<Restart> {
    let mut rows: Vec<Restart> = Vec::new();
    let mut prev_build: Option<String> = None;
    let mut pending: Option<Exit> = None;
    for line in old.lines().chain(current.lines()) {
        let Some((time, text)) = line.split_once(' ') else {
            continue;
        };
        let Ok(at) = DateTime::parse_from_rfc3339(time) else {
            continue;
        };
        if let Some(rest) = exiting_reason(text) {
            // A non-restart exit (a fatal error, a failed exec) leaves a pending restart as it is.
            if let Some(exit) = exit_of(rest, time, at) {
                pending = Some(exit);
            }
        } else if let Some((rest, why, marker)) = death_line(text) {
            let cause = rest.split_once(marker).map_or("-", |(_, cause)| cause.trim());
            pending = field(rest, "build").map(|build| Exit {
                at,
                time: time.to_string(),
                why,
                cause: cause.to_string(),
                turns_cut: "-".to_string(),
                build: Some(strip_dirty(build.trim_end_matches(','))),
            });
        } else if let Some(rest) = text.strip_prefix("frank-daemon: ready pid ") {
            let build = field(rest, "build").map(strip_dirty);
            if let Some(exit) = pending.take() {
                // An exit line names no build, so the old build is the last ready line's; a log
                // rotated past that line shows `unknown` and the row stays.
                let old_build = exit
                    .build
                    .or_else(|| prev_build.clone())
                    .unwrap_or_else(|| "unknown".to_string());
                if let Some(new_build) = build.clone() {
                    rows.push(Restart {
                        time: exit.time,
                        at: exit.at,
                        why: exit.why,
                        cause: exit.cause,
                        old_build,
                        new_build,
                        turns_cut: exit.turns_cut,
                        turns_resumed: Some(0),
                        lanes_revived: Some(0),
                        unreachable_secs: (!matches!(exit.why, "crash" | "signal"))
                            .then(|| (at - exit.at).num_milliseconds() as f64 / 1000.0),
                        ends: Some(at),
                    });
                }
            }
            prev_build = build;
        } else if text.starts_with("frank-daemon: session ")
            && text.contains(" resumed after the restart")
        {
            if let Some(row) = rows.last_mut() {
                row.turns_resumed = Some(row.turns_resumed.unwrap_or(0) + 1);
            }
        } else if text.starts_with("frank-daemon: lane ")
            && text.contains(" resumed after the restart")
            && let Some(row) = rows.last_mut()
        {
            row.lanes_revived = Some(row.lanes_revived.unwrap_or(0) + 1);
        }
    }
    rows
}

/// Restarts in the durable file's text. A line that does not parse is skipped.
fn durable(text: &str) -> Vec<Restart> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            let [time, why, old_build, new_build, turns_cut, ..] = fields[..] else {
                return None;
            };
            let at = DateTime::parse_from_rfc3339(time).ok()?;
            let why = match why {
                "install" => "install",
                "manual" => "manual",
                "stop" => "stop",
                "start" => "start",
                "signal" => "signal",
                "crash" => "crash",
                _ => return None,
            };
            Some(Restart {
                time: time.to_string(),
                at,
                why,
                cause: match (why, fields.get(5).copied()) {
                    ("signal" | "crash", Some(detail)) if !detail.is_empty() => detail.to_string(),
                    _ => "-".to_string(),
                },
                old_build: strip_dirty(old_build),
                new_build: strip_dirty(new_build),
                turns_cut: turns_cut.to_string(),
                turns_resumed: None,
                lanes_revived: None,
                unreachable_secs: None,
                ends: None,
            })
        })
        .collect()
}

/// Whether a durable row and a log row are the same restart. The durable row is appended after the
/// exit line of its reload and before that reload's successor says `ready`, so a genuine pair has
/// the durable row inside the log restart's window, from its exit line to its `ready` line. A
/// restart whose window does not contain the durable row (a wire handover, closed by its own
/// `ready` line long before a later reload) is a different one. A `signal` pair inverts the
/// window: the durable row was written at the exit door, before the successor's window opens.
/// The log row's build is `unknown` when its writer had no activation record (`lib.rs`: the
/// predecessor's `build` field is then unreadable); a missing build metadata pairs with any durable
/// row's sha, and a known different build still rejects.
fn matches(durable: &Restart, log_row: &Restart) -> bool {
    let Some(end) = log_row.ends else {
        return false;
    };
    if durable.why == "signal" && durable.new_build == "-" && log_row.why == "signal" {
        let build_ok = durable.old_build == log_row.old_build || log_row.old_build == "unknown";
        return build_ok && durable.at <= log_row.at;
    }
    durable.why == log_row.why
        && durable.new_build == log_row.new_build
        && log_row.at <= durable.at
        && durable.at <= end
}

/// The durable rows, each given the counts of the log row it matches, plus the log rows no durable
/// row matches (history older than the durable file), oldest first.
fn merge(durable: Vec<Restart>, log_rows: Vec<Restart>) -> Vec<Restart> {
    if durable.is_empty() {
        return log_rows;
    }
    let durable_len = durable.len();
    let mut matched = vec![false; durable_len];
    let mut out = durable;
    // The previous signal log row's time, while it stands unmatched. A signal durable row may
    // pair only with the first signal log row at or after it: an earlier unmatched log row is
    // that durable row's predecessor boundary, so a durable row written for a later death never
    // merges into an older death's row (and its successor counts never cross onto it). A matched
    // log row clears the boundary, as does any other why, whose window check needs no predecessor.
    let mut signal_boundary: Option<DateTime<FixedOffset>> = None;
    for log_row in log_rows {
        let found = out[..durable_len]
            .iter()
            .enumerate()
            .filter(|(index, row)| !matched[*index] && matches(row, &log_row))
            .filter(|(_, row)| {
                !(row.why == "signal" && row.new_build == "-")
                    || signal_boundary.is_none_or(|boundary| row.at >= boundary)
            })
            .min_by_key(|(_, row)| {
                (row.at.timestamp_millis() - log_row.at.timestamp_millis()).abs()
            })
            .map(|(index, _)| index);
        match found {
            Some(index) => {
                matched[index] = true;
                out[index].turns_resumed = log_row.turns_resumed;
                out[index].lanes_revived = log_row.lanes_revived;
                out[index].unreachable_secs = log_row.unreachable_secs;
                signal_boundary = None;
                // The signal durable half names no successor (`-`): the log row has its build, and
                // its cause only fills a durable row that carried no sender text of its own.
                if out[index].why == "signal" && out[index].new_build == "-" {
                    out[index].new_build = log_row.new_build.clone();
                    if out[index].cause == "-" {
                        out[index].cause = log_row.cause.clone();
                    }
                }
            }
            None => {
                if log_row.why == "signal" {
                    signal_boundary = Some(log_row.at);
                } else {
                    signal_boundary = None;
                }
                out.push(log_row);
            }
        }
    }
    out.sort_by_key(|row| row.at);
    out
}

/// The widest a CAUSE cell prints. Wide enough for a crash report's file name, the pointer a reader needs.
const CAUSE_WIDTH: usize = 120;

/// `cause`, cut to `CAUSE_WIDTH` characters with a trailing `…`.
fn capped(cause: &str) -> String {
    if cause.chars().count() <= CAUSE_WIDTH {
        return cause.to_string();
    }
    let mut cut: String = cause.chars().take(CAUSE_WIDTH - 1).collect();
    cut.push('…');
    cut
}

/// The table: a header line, then one line per restart, columns padded to the widest cell.
fn render(rows: &[Restart]) -> String {
    let mut table: Vec<[String; 9]> = vec![
        [
            "TIME",
            "WHY",
            "OLD BUILD",
            "NEW BUILD",
            "TURNS CUT",
            "TURNS RESUMED",
            "LANES REVIVED",
            "UNREACHABLE (s)",
            "CAUSE",
        ]
        .map(String::from),
    ];
    for row in rows {
        table.push([
            row.time.clone(),
            row.why.to_string(),
            row.old_build.clone(),
            row.new_build.clone(),
            row.turns_cut.clone(),
            row.turns_resumed.map_or_else(|| "-".to_string(), |n| n.to_string()),
            row.lanes_revived.map_or_else(|| "-".to_string(), |n| n.to_string()),
            row.unreachable_secs
                .map_or_else(|| "-".to_string(), |secs| format!("{secs:.1}")),
            capped(&row.cause),
        ]);
    }
    let widths: [usize; 9] = std::array::from_fn(|column| {
        table
            .iter()
            .map(|cells| cells[column].chars().count())
            .max()
            .unwrap_or(0)
    });
    table
        .iter()
        .map(|cells| {
            let padded: Vec<String> = cells
                .iter()
                .enumerate()
                .map(|(column, cell)| format!("{cell:<width$}", width = widths[column]))
                .collect();
            padded.join("  ").trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The rotated log, `daemon.log.1` beside `log`.
fn rotated(log: &Path) -> PathBuf {
    let mut name = log.as_os_str().to_os_string();
    name.push(frank_machine::process_log::ROTATED_SUFFIX);
    PathBuf::from(name)
}

/// A file's text, or `None` when it does not exist.
fn read(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Print the restarts recorded in `log` and its rotated copy.
pub fn run(log: &Path) -> ExitCode {
    let (old, current) = match (read(&rotated(log)), read(log)) {
        (Ok(None), Ok(None)) => {
            eprintln!("no daemon.log at {}", log.display());
            return ExitCode::FAILURE;
        }
        (Ok(old), Ok(current)) => (old.unwrap_or_default(), current.unwrap_or_default()),
        (Err(error), _) | (_, Err(error)) => {
            eprintln!("frank: read {}: {error}", log.display());
            return ExitCode::FAILURE;
        }
    };
    let durable_text = read(&log.with_file_name(RESTARTS_FILE))
        .ok()
        .flatten()
        .unwrap_or_default();
    let rows = merge(durable(&durable_text), parse(&old, &current));
    let text = if rows.is_empty() {
        "no daemon restarts in daemon.log".to_string()
    } else {
        render(&rows)
    };
    daemon_out::code(daemon_out::line(text), ExitCode::SUCCESS)
}
