//! The `offdisk_backup` row of `frank doctor`: how old the last proven copy of the agent directory on
//! another disk is, and where it went. `tools/offdisk-backup.py` records its runs in
//! `data/offdisk-backup.tsv`; this row reads that file only, never the other disk, so an unplugged
//! drive cannot hold the doctor. It fails when that copy is two days old or the last run did not end
//! well, and a run that is still copying does not clear an earlier run's failure. A machine where the tool has never run has no record, which is no fault.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Utc};
use frank_runtime::runtime::setup::Setup;

use crate::backup_row::{age_text, unreadable};
use crate::doctor::Check;

const NAME: &str = "offdisk_backup";
/// The tool runs daily, so a proven copy this old has missed two runs, the limit `sessions_backup` uses too.
const LIMIT_SECS: u64 = 2 * 86_400;
/// How long a run may go without recording its end: the `wallSecs` the runbook registers the daily run with.
const RUN_LIMIT_SECS: u64 = 7_200;
/// The first line of the record, as the tool writes it.
const HEADER: &str = "time\tdestination\tbytes\tseconds\tverify\terror";

/// One line of the record.
struct Run<'a> {
    at: DateTime<FixedOffset>,
    place: &'a str,
    state: State<'a>,
}

#[derive(Clone, Copy, PartialEq)]
enum State<'a> {
    /// The copy was made and verified.
    Proven,
    /// The run started to write; its end is recorded in a later line.
    Copying,
    /// The run ended without a proven copy, for this reason.
    Failed(&'a str),
}

pub(crate) fn check(setup: &Setup) -> Check {
    let record = setup.agent_dir.join("data").join("offdisk-backup.tsv");
    match fs::read(&record) {
        // A damaged file need not be UTF-8; its lines then fail to parse, which the row reports.
        Ok(bytes) => judge(&record, &String::from_utf8_lossy(&bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Check::pass(
            NAME,
            "not set up: no off-disk backup has run here".to_owned(),
        ),
        Err(error) => unreadable(NAME, &record, &error),
    }
}

fn judge(record: &Path, text: &str) -> Check {
    let runs: Vec<Option<Run>> = text
        .lines()
        .filter(|line| *line != HEADER)
        .map(parse)
        .collect();
    let proven =
        runs.iter().enumerate().rev().find_map(|(at, run)| {
            Some((at, run.as_ref().filter(|run| run.state == State::Proven)?))
        });

    let mut faults = Vec::new();
    let mut detail = match proven {
        Some((at, copy)) => {
            let old = age(copy.at);
            if old.as_secs() >= LIMIT_SECS {
                faults.push("the copy is stale".to_owned());
            }
            // The copy is updated in place. The places are compared as written: resolving a link
            // would touch the other disk.
            let changed = runs[at + 1..]
                .iter()
                .flatten()
                .any(|run| run.state == State::Copying && run.place == copy.place);
            format!(
                "last proven copy {} old (limit {}), made {} at {}{}",
                age_text(old),
                age_text(Duration::from_secs(LIMIT_SECS)),
                copy.at.format("%Y-%m-%d %H:%M"),
                copy.place,
                if changed {
                    ", may have changed since: a later run started copying there"
                } else {
                    ""
                }
            )
        }
        None => "no proven copy yet".to_owned(),
    };

    match runs.last() {
        None => faults.push(format!("{} holds no run", record.display())),
        Some(None) => faults.push(format!("the last line of {} is damaged", record.display())),
        Some(Some(run)) => {
            let since = age_text(age(run.at));
            match run.state {
                State::Proven => {}
                State::Failed(reason) => faults.push(format!(
                    "the last run, to {}, failed {since} ago: {reason}",
                    run.place
                )),
                State::Copying if age(run.at).as_secs() >= RUN_LIMIT_SECS => faults.push(format!(
                    "the last run, to {}, started {since} ago and recorded no end",
                    run.place
                )),
                State::Copying => {
                    detail.push_str(&format!(
                        "; a run to {} started {since} ago and has not ended yet",
                        run.place
                    ));
                    // The tool runs one copy at a time, so the line before this one is how the run
                    // before it ended. A run that did not end well leaves the fault until a proven one.
                    match runs[..runs.len() - 1].iter().rev().flatten().next() {
                        Some(before) => match before.state {
                            State::Proven => {}
                            State::Failed(reason) => faults.push(format!(
                                "the run before it, to {}, failed {} ago: {reason}",
                                before.place,
                                age_text(age(before.at))
                            )),
                            State::Copying => faults.push(format!(
                                "the run before it, to {}, started {} ago and recorded no end",
                                before.place,
                                age_text(age(before.at))
                            )),
                        },
                        None => {}
                    }
                }
            }
        }
    }
    if faults.is_empty() {
        return Check::pass(NAME, detail);
    }
    Check::fail(
        NAME,
        format!("{detail}: {}", faults.join("; ")),
        format!(
            "mount the drive and run the off-disk backup to its folder: a proven run clears this row, and `frank schedule list` shows whether the daily run is on"
        ),
    )
}

/// The run a line records, or `None` when the line is not one the tool writes.
fn parse(line: &str) -> Option<Run<'_>> {
    let cells: Vec<&str> = line.split('\t').collect();
    let [at, place, _bytes, _seconds, verify, error] = cells[..] else {
        return None;
    };
    Some(Run {
        at: DateTime::parse_from_rfc3339(at).ok()?,
        place,
        state: match verify {
            "ok" => State::Proven,
            "copying" => State::Copying,
            "failed" | "not run" => State::Failed(error),
            _ => return None,
        },
    })
}

/// How long ago `at` was. A time in the future counts as now, as in the `sessions_backup` row.
fn age(at: DateTime<FixedOffset>) -> Duration {
    Utc::now()
        .signed_duration_since(at)
        .to_std()
        .unwrap_or_default()
}
