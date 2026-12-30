use super::*;
use rusqlite::OptionalExtension;

/// The outcome of one `ingest_review_lane` ingest, kept distinct from a
/// hard `Err` (a database or query failure the caller propagates): `Ingested` wrote a row;
/// `NotApplicable` wrote nothing because there is nothing to write — no `lane_runs` row names
/// the lane, the lane is not the reviewer seat, its transcript is not a lane transcript, a torn
/// transcript preserves a stored blocking verdict, or a stale-running guard kept a stored
/// settled row — and the next pass may retry it exactly as it would a missed row;
/// `Failed` wrote nothing because the transcript could not be read, so the stored row (if
/// any) stays stale and a later pass may retry it once the transcript is readable again.
#[derive(Debug)]
pub enum ReviewIngestOutcome {
    Ingested,
    NotApplicable,
    Failed(anyhow::Error),
}

/// Writes `lane`'s `review_runs` row from its transcript, synthesizing the `lane_runs` row first when no pass has
/// written its seat yet (a bare settle stub has none). `record` is what the caller knows of the lane beside its transcript; it only fills the
/// synthesized row, and a synthesized row is never blanked over a stored one.
pub fn ingest_review_lane(
    conn: &Connection,
    lane: &str,
    transcript: &Path,
    settled_state: Option<&str>,
    record: Option<&LaneRecord>,
    reviewer_seat: &str,
    playbook_of: fn(&str) -> Option<String>,
    deadline: Option<Instant>,
) -> anyhow::Result<ReviewIngestOutcome> {
    let resolved = frank_session::session::store_caps::resolve_transcript(transcript)
        .unwrap_or_else(|| transcript.to_path_buf());
    if let Err(error) = read_transcript(&resolved) {
        return Ok(ReviewIngestOutcome::Failed(error));
    }
    let seated: i64 = conn.query_row(
        "SELECT COUNT(*) FROM lane_runs WHERE lane = ?1 AND seat IS NOT NULL",
        params![lane],
        |row| row.get(0),
    )?;
    if seated == 0
        && let Some(mut run) = synthesize_lane_run(&resolved, lane, record, reviewer_seat, playbook_of)
        && run.seat.as_deref() == Some(reviewer_seat)
    {
        // The settle that just ran wrote this lane's report before this synthesis replaced its stub row;
        // `upsert_lane` writes `report` from the run, so the stored report is carried onto it.
        let report: Option<String> = conn
            .query_row("SELECT report FROM lane_runs WHERE lane = ?1", params![lane], |row| row.get(0))
            .optional()?
            .flatten();
        run.report = report;
        let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        upsert_lane(&tx, &run, now_ms)?;
        tx.commit()?;
    }
    if let Some(record) = record {
        store_run_windows(conn, std::slice::from_ref(record))?;
    }
    if ingest_review_run_deadline(conn, lane, &resolved, settled_state, deadline)? {
        Ok(ReviewIngestOutcome::Ingested)
    } else {
        Ok(ReviewIngestOutcome::NotApplicable)
    }
}

/// The `lane_runs` row one transcript makes for the lane that settled from it: the same parse
/// `lane_run` does, with `record` the caller's facts for `lane` (the daemon's in-memory row at
/// settle, else the last `lanes.tsv` record naming `lane`). `None` when the transcript cannot be
/// read as a lane transcript. The caller upserts the row and stamps the settled state on it.
pub(in crate::session_archive) fn synthesize_lane_run(
    path: &Path,
    lane: &str,
    record: Option<&LaneRecord>,
    reviewer_seat: &str,
    playbook_of: fn(&str) -> Option<String>,
) -> Option<lane_run::LaneRun> {
    let manager = SessionManager::open_read_only_lenient(path).ok()?;
    if !manager.header().is_lane() {
        return None;
    }
    let dir = path.parent()?;
    let plain = plain_path(path);
    let name = plain.file_name()?;
    let siblings = read(dir);
    let ledger = siblings
        .iter()
        .find(|child| child.transcript.as_deref().and_then(Path::file_name) == Some(name));
    let children = read(&child_dir(path));
    let source = if ledger.is_some() { FRANK_SOURCE } else { "" };
    let mut run = lane_run::lane_run(&lane_run::LaneInput {
        playbook_of,
        path,
        source,
        workspace: String::new(),
        manager: &manager,
        record,
        ledger,
        children: &children,
        reviewer_seat,
        wait_log: None,
    })
    .ok()?;
    run.lane = lane.to_owned();
    Some(run)
}
