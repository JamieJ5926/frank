use frank_session::session::lane_report::{run_yield_data_with_todo_left, run_yield_recovery};

use super::*;

/// The full report and the lane's own model calls, read from its session file. Called on a
/// blocking thread: the file is the whole transcript, and the daemon's one thread must not parse it.
/// `completed` is whether the lane completed or stopped at its budget. Only such a lane's output is
/// its last answer when no report was delivered, as `run` keeps it. `line` is the lane row's clipped
/// report: the reply it points at wins over the scan. The text ends with the hand-in's `todo-left` lines, as the
/// settle's own output does.
pub(super) fn read_settled(
    path: PathBuf,
    completed: bool,
    line: Option<String>,
    start: Option<u64>,
    settled_at: Option<u64>,
) -> (Option<String>, Vec<Call>) {
    let Ok(session) = SessionManager::open_read_only(&path) else {
        return (None, Vec::new());
    };
    let entries = match session.entries() {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!(
                "frank-daemon: session {} calls not read: {error:#}",
                path.display()
            );
            return (None, Vec::new());
        }
    };
    let calls = entries
        .iter()
        .filter_map(|entry| match entry.as_ref() {
            SessionEntry::Call(entry) => Some(entry.call.clone()),
            _ => None,
        })
        .collect();
    let pointed = frank_session::session::lane_report::row_report_run(
        &session,
        line.as_deref(),
        frank_lanes::children::one_line,
        start,
        settled_at,
    );
    let found = match pointed {
        Ok(Some(report)) => Ok(Some(report)),
        Ok(None) => {
            let fallback_boundary =
                settled_at.and_then(|_| cleared_boundary(&path, start, settled_at));
            frank_session::session::lane_report::shown_report_run(
                &session,
                fallback_boundary.as_deref(),
                start,
                settled_at,
            )
            .and_then(|text| match text {
                None if !completed => Ok(None),
                text => Ok(text),
            })
        }
        Err(error) => Err(error),
    };
    let text = found.unwrap_or_else(|error| {
        eprintln!(
            "frank-daemon: session {} report not read: {error:#}",
            path.display()
        );
        None
    });
    (text, calls)
}

/// The entry that cleared an accepted yield in the row's own run, if any. The fallback reader uses
/// this to keep an older reply out of the replacement request's report.
fn cleared_boundary(path: &Path, start: Option<u64>, settled_at: Option<u64>) -> Option<String> {
    let resolved = frank_session::session::store_caps::resolve_transcript(path)?;
    frank_session::session::store::flush_transcript_writer();
    let bytes = frank_session::session::store_caps::read_transcript(&resolved).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    run_yield_recovery(&text, start, settled_at)
        .cleared_boundary()
        .map(str::to_owned)
}

/// The lane's yield payload read from its session file, for a lane whose counts a restart dropped.
/// `start` and `settled_at` bound the lane's own run. The payload's report ends with the run's `todo-left` lines, as
/// the settle left it. Called on a blocking thread, as `read_settled`.
pub(super) fn read_yield_data(
    path: &Path,
    start: Option<u64>,
    settled_at: Option<u64>,
) -> Option<serde_json::Value> {
    let resolved = frank_session::session::store_caps::resolve_transcript(path)?;
    frank_session::session::store::flush_transcript_writer();
    match frank_session::session::store_caps::read_transcript(&resolved) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            run_yield_data_with_todo_left(&text, start, settled_at)
        }
        Err(error) => {
            eprintln!(
                "frank-daemon: session {} yield data not read: {error:#}",
                path.display()
            );
            None
        }
    }
}

/// The jobs a settle stopped while still running, each as `<id> `<command>``, the command cut to
/// `chars` characters, joined with `, `.
pub(super) fn stopped_jobs_list(stopped: &[JobSummary], chars: usize) -> String {
    stopped
        .iter()
        .map(|job| {
            let command: String = job.command.chars().take(chars).collect();
            format!("{} `{command}`", job.id)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The mark a card and `frank lane list --json` show when a READY sha fails the settle check: a sha
/// on no ref, or a refusal from the gate ledger. It leads the report, so the first line is not
/// `READY` and a lander does not treat the sha as done.
pub(super) fn flag_unbacked(report: &str, reason: &str) -> String {
    format!("unbacked: {reason}\n{report}")
}

/// Writes `marked` into the yield payload the parent reads, so the task card shows the same mark
/// as the lane row.
pub(super) fn flag_yield_data(data: &mut Option<serde_json::Value>, marked: &str) {
    match data {
        Some(serde_json::Value::String(text)) => *text = marked.to_owned(),
        Some(serde_json::Value::Object(map))
            if map
                .get("report")
                .and_then(serde_json::Value::as_str)
                .is_some() =>
        {
            map.insert(
                "report".to_owned(),
                serde_json::Value::String(marked.to_owned()),
            );
        }
        _ => {}
    }
}

/// The report's opening line: the first non-blank line, after at most one leading `Playbook:` line.
fn opening_line(report: &str) -> Option<&str> {
    let mut lines = report.lines().filter(|line| !line.trim().is_empty());
    let first = lines.next()?;
    if first.trim_start().starts_with("Playbook:") {
        lines.next()
    } else {
        Some(first)
    }
}

/// The verdict word opening `report`: the `READY`, `BLOCKED`, `PARTIAL`, `SEV` or `ROUTINE` prefix of
/// its opening line (the first non-blank line, after at most one leading `Playbook:` line), or `None`
/// for any other or empty opener.
pub(super) fn verdict_word(report: &str) -> Option<&'static str> {
    let first = opening_line(report)?;
    ["READY", "BLOCKED", "PARTIAL", "SEV", "ROUTINE"]
        .into_iter()
        .find(|word| first.trim_start().starts_with(word))
}

/// Whether `report` opens with an attention verdict: `READY`, `BLOCKED`, `PARTIAL` or `SEV`.
/// `ROUTINE` and every other opener (including `OK` and empty) are routine.
pub(super) fn is_attention_word(report: &str) -> bool {
    matches!(verdict_word(report), Some("READY" | "BLOCKED" | "PARTIAL" | "SEV"))
}

/// The one-line outcome a lane's mail leads with: the verdict word (`READY`, `ROUTINE` or
/// `BLOCKED`), the first hex sha in the report's verdict line, and the first finding line after it.
/// The root reads the pointer's excerpt and rarely opens the report, so this line carries the result.
pub(super) fn with_outcome(report: &str) -> String {
    let Some(first) = opening_line(report) else {
        return report.to_owned();
    };
    // Only READY, ROUTINE and BLOCKED lead the outcome line, as before; PARTIAL and SEV do not.
    let Some(verdict) =
        verdict_word(report).filter(|word| matches!(*word, "READY" | "ROUTINE" | "BLOCKED"))
    else {
        return report.to_owned();
    };
    let sha = first
        .split_whitespace()
        .skip(1)
        .find(|token| token.len() >= 7 && token.chars().all(|c| c.is_ascii_hexdigit()));
    let finding = report
        .lines()
        .skip_while(|line| *line != first)
        .skip(1)
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut outcome = verdict.to_owned();
    if let Some(sha) = sha {
        outcome.push(' ');
        outcome.push_str(sha);
    }
    if !finding.is_empty() {
        outcome.push_str(" | ");
        outcome.push_str(&finding.chars().take(100).collect::<String>());
    }
    format!("{outcome}\n{report}")
}
