use super::*;

/// Milliseconds in an hour, the unit `sessionSearch.ftsMergeHours` counts in.
const HOUR_MS: i64 = 3_600_000;

/// Pages one FTS5 `merge` command asks the index to merge.
const MERGE_STEP_PAGES: i64 = 500;

/// Most FTS5 `merge` statements one archive pass runs, so the pass's lock holds stay short.
const MAX_MERGE_STEPS: u32 = 4;

/// The stored last complete merge time and whether an FTS5 merge cycle is still in progress.
fn stored_state(conn: &Connection) -> rusqlite::Result<(i64, bool)> {
    Ok(conn
        .query_row("SELECT last_merge_ms, merging FROM fts_merge_state WHERE id = 1", [], |row| {
            Ok((row.get(0)?, row.get::<_, i64>(1)? != 0))
        })
        .optional()?
        .unwrap_or((0, false)))
}

/// Stores the last complete merge time and whether a merge cycle is still in progress.
fn record_state(conn: &Connection, last_merge_ms: i64, merging: bool) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO fts_merge_state (id, last_merge_ms, merging) VALUES (1, ?1, ?2) \
         ON CONFLICT(id) DO UPDATE SET last_merge_ms = excluded.last_merge_ms, \
         merging = excluded.merging",
        params![last_merge_ms, if merging { 1_i64 } else { 0_i64 }],
    )?;
    Ok(())
}

/// When `interval_hours` has elapsed since the stored complete merge, or a merge cycle is still
/// in progress, runs bounded FTS5 merge commands on `session_messages_fts`. `interval_hours` of 0
/// turns the merge off. A cycle starts with one negative
/// rank, which places all segments on one level, and continues with positive ranks across passes
/// so segments written between passes do not restart it. The stored time moves only when a step
/// reports fewer than two changes, and `merging` remembers an unfinished cycle for the next pass.
pub(super) fn merge_if_due(conn: &Connection, interval_hours: u64, now_ms: i64) -> anyhow::Result<()> {
    if interval_hours == 0 {
        return Ok(());
    }
    let interval_ms = i64::try_from(interval_hours)?
        .checked_mul(HOUR_MS)
        .context("the FTS merge interval overflows")?;
    let (last, mut merging) = stored_state(conn)?;
    if !merging && last != 0 && now_ms.saturating_sub(last) < interval_ms {
        return Ok(());
    }
    let mut complete = false;
    for _ in 0..MAX_MERGE_STEPS {
        let before = conn.total_changes();
        let rank = if merging { MERGE_STEP_PAGES } else { -MERGE_STEP_PAGES };
        conn.execute(
            &format!(
                "INSERT INTO session_messages_fts(session_messages_fts, rank) VALUES('merge', {rank})"
            ),
            [],
        )?;
        merging = true;
        if conn.total_changes() - before < 2 {
            complete = true;
            break;
        }
    }
    if complete {
        record_state(conn, now_ms, false)?;
    } else {
        record_state(conn, last, true)?;
    }
    Ok(())
}
