//! The settle instant on the archive's `lane_runs` row.
//!
//! The archive pass writes that row from its own snapshot, so a lane that settles between two passes
//! is still stored as `running` with the `wall_ms` of the snapshot. `tools/review-ready.py` orders a
//! reviewer's verdicts by `started_ms + wall_ms`, and `review_runs.state` is read as settled evidence,
//! so the settle path records both facts here as it settles (an earlier issue).

use rusqlite::{Connection, Transaction, TransactionBehavior, params};

/// Records the state a lane settled with and the wall time up to that moment on its `lane_runs` row,
/// which the next archive pass then rewrites from the whole transcript. A lane no pass has archived yet
/// gets its row here, with the stub values the pass gives a lane: `session_id` `lane:<lane>` and the
/// transcript and workspace given, and `started_ms` (`None` when the lane's start is unknown, which makes
/// its wall 0). `wall_ms` only grows: the settle instant is later than any snapshot, so the stored value is
/// kept when it is already longer.
pub fn mark_lane_settled(
    conn: &Connection,
    lane: &str,
    transcript: &str,
    workspace: &str,
    state: &str,
    started_ms: Option<i64>,
    settled_ms: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO lane_runs (lane, session_id, transcript, workspace, state, started_ms, wall_ms, updated_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, MAX(?7 - COALESCE(?6, ?7), 0), ?7) \
         ON CONFLICT(lane) DO UPDATE SET state = excluded.state, updated_at_ms = excluded.updated_at_ms, \
         wall_ms = MAX(excluded.updated_at_ms - COALESCE(lane_runs.started_ms, excluded.started_ms, excluded.updated_at_ms), COALESCE(lane_runs.wall_ms, 0))",
        params![lane, format!("lane:{lane}"), transcript, workspace, state, started_ms, settled_ms],
    )?;
    Ok(())
}

/// One lane's settle mark for [`mark_lanes_settled`].
pub struct SettledMark<'a> {
    pub lane: &'a str,
    pub transcript: &'a str,
    pub workspace: &'a str,
    pub state: &'a str,
    pub started_ms: Option<i64>,
    pub settled_ms: i64,
}

/// Marks every lane in `marks` settled in one immediate transaction, in the order given: the settle
/// state writer hands over the lanes a burst ends at once, so one commit and its fsync cover the batch.
/// Any error rolls the whole batch back.
pub fn mark_lanes_settled(conn: &Connection, marks: &[SettledMark<'_>]) -> rusqlite::Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for mark in marks {
        mark_lane_settled(
            &tx,
            mark.lane,
            mark.transcript,
            mark.workspace,
            mark.state,
            mark.started_ms,
            mark.settled_ms,
        )?;
    }
    tx.commit()
}
