//! The archive pass's cold step: at most once a day it moves the rows of old child sessions out of
//! the live archive into cold files. `frank_archive::session_archive::cold_seal` picks the sessions
//! and moves the rows; this step only decides when it runs, and it never fails the pass.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use chrono::NaiveDate;
use frank_archive::backup;
use frank_archive::session_archive::cold_seal::{self, SealRequest};
use frank_archive::session_archive::{self, cold};
use frank_settings::session_search::SessionSearchSettings;

/// How often the step seals, and how often it says that cold storage is off.
const EVERY_SECS: u64 = 86_400;
const DAY_MS: u64 = 86_400_000;
/// The wait between two sealed days. An archive pass waiting for the lock looks every 100 ms, so it
/// gets its turn here instead of losing the lock to the next day.
const YIELD_MS: u64 = 500;

/// Runs the step after a pass that wrote `archive`, and returns its log line, or `None` when it is
/// not due. `backup_secs` is `backup.sessionsSecs`.
pub(super) fn run(
    agent_dir: &Path,
    archive: &Path,
    search: &SessionSearchSettings,
    backup_secs: u64,
    now_ms: i64,
) -> Option<String> {
    step(agent_dir, archive, search, backup_secs, now_ms)
        .unwrap_or_else(|error| Some(format!("cold seal: failed: {error:#}")))
}

fn step(
    agent_dir: &Path,
    archive: &Path,
    search: &SessionSearchSettings,
    backup_secs: u64,
    now_ms: i64,
) -> anyhow::Result<Option<String>> {
    let every = Duration::from_secs(EVERY_SECS);
    let cold_dir = cold::cold_dir(agent_dir, search.cold_dir.as_deref())?;
    let (Some(cold_dir), 1..) = (cold_dir, search.cold_seal_after_days) else {
        // Its own stamp, so switching cold storage on does not wait out the day.
        let told = beside(archive, ".cold-off");
        if !backup::due_in(&told, every)?.is_zero() {
            return Ok(None);
        }
        stamp(&told, now_ms)?;
        return Ok(Some(
            "cold storage is off (sessionSearch.coldDir is unset or sessionSearch.coldSealAfterDays is 0); no rows moved"
                .to_owned(),
        ));
    };
    let ran = beside(archive, ".cold-seal");
    if !backup::due_in(&ran, every)?.is_zero() {
        return Ok(None);
    }
    // Not stamped: the next pass asks again, so sealing starts once the backup is fresh.
    let max_age = Duration::from_secs(backup_secs.saturating_mul(2));
    if let Err(refusal) = backup::require_fresh(archive, max_age) {
        return Ok(Some(format!("cold seal: nothing moved: {refusal:#}")));
    }
    // Before the work, so a seal that fails or is killed is not started again by every pass.
    stamp(&ran, now_ms)?;
    seal_days(archive, &cold_dir, search, now_ms).map(Some)
}

/// Seals one day per call, oldest first, so the archive lock is free between days. No new day starts
/// after half an archive interval; the days left wait for the next run.
fn seal_days(
    archive: &Path,
    cold_dir: &Path,
    search: &SessionSearchSettings,
    now_ms: i64,
) -> anyhow::Result<String> {
    let started = Instant::now();
    let budget = Duration::from_secs(search.archive_secs / 2);
    let age_ms =
        i64::try_from(search.cold_seal_after_days.saturating_mul(DAY_MS)).unwrap_or(i64::MAX);
    let cutoff = now_ms.saturating_sub(age_ms).max(0);
    let conn = session_archive::open(archive, search.archive_busy_timeout_ms)?;
    let mut ends = cold_seal::plan_seal(&conn, cutoff, &[])?
        .iter()
        .map(|plan| day_end_ms(&plan.day))
        .collect::<anyhow::Result<Vec<i64>>>()?;
    if ends.is_empty() {
        // A seal with no day to move still finishes a delete an earlier run left.
        ends.push(cutoff);
    }
    let (mut moved, mut changed, mut files) = (0, 0, 0);
    let mut left = ends.len();
    for (index, before_ms) in ends.into_iter().enumerate() {
        if index > 0 {
            if started.elapsed() >= budget {
                break;
            }
            std::thread::sleep(Duration::from_millis(YIELD_MS));
        }
        let report = cold_seal::seal(
            &conn,
            &SealRequest {
                archive,
                cold_dir,
                before_ms,
                keep_sessions: &[],
                batch_rows: search.cold_seal_batch_rows.max(1),
            },
        )
        .with_context(|| format!("after {moved} row(s) moved"))?;
        moved += report
            .finished
            .iter()
            .map(|(_, deleted)| deleted)
            .sum::<usize>();
        for day in &report.days {
            moved += day.deleted;
            changed += day.changed;
        }
        files += report.days.len();
        left -= 1;
    }
    Ok(format!(
        "cold seal: moved {moved} row(s) of old child sessions into {files} cold file(s), {changed} changed row(s) kept, {left} day(s) left for the next run, in {} ms",
        started.elapsed().as_millis()
    ))
}

/// The first millisecond after the UTC day `day` (YYYY-MM-DD).
fn day_end_ms(day: &str) -> anyhow::Result<i64> {
    let next = day
        .parse::<NaiveDate>()
        .with_context(|| format!("read the day {day}"))?
        .succ_opt()
        .with_context(|| format!("no day after {day}"))?;
    Ok(next
        .and_time(chrono::NaiveTime::MIN)
        .and_utc()
        .timestamp_millis())
}

/// `<archive><suffix>`, a stamp file beside the archive whose mtime `backup::due_in` reads.
fn beside(archive: &Path, suffix: &str) -> PathBuf {
    let mut name = archive.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn stamp(path: &Path, now_ms: i64) -> anyhow::Result<()> {
    fs::write(path, format!("{now_ms}\n")).with_context(|| format!("write {}", path.display()))
}
