use rusqlite::{Connection, OptionalExtension, params};

use super::{LANE_RUNNING_STATE, review_state};

/// Finishes `lane`'s existing `review_runs` row when this ingest writes nothing (no `lane_runs` row, or an
/// unreadable/torn transcript) but the lane itself settled: an existing still-`running` row takes
/// `review_state(settled_state, existing head_sha)` (head-unknown when its head is NULL), preserving its
/// verdict/findings exactly; with no existing row nothing is fabricated. A `settled_state` that is not a
/// recognized terminal lane state (`frank_types::LaneState::from_word(...).is_settled()`: completed,
/// failed, cancelled or budget) finishes nothing, so `running` and `unknown` (a word this build does
/// not know, never settlement evidence) keep a genuinely running reviewer pending.
pub(super) fn finish_running_review_at_settle(
    conn: &Connection,
    lane: &str,
    settled_state: &str,
) -> anyhow::Result<bool> {
    if !frank_types::LaneState::from_word(settled_state).is_settled() {
        return Ok(false);
    }
    let existing: Option<Option<String>> = conn
        .query_row(
            "SELECT head_sha FROM review_runs WHERE run_key = ?1 AND state = ?2",
            params![lane, LANE_RUNNING_STATE],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?;
    let Some(existing_head) = existing else {
        return Ok(false);
    };
    let Some(state) = review_state(Some(settled_state), existing_head.as_deref()) else {
        return Ok(false);
    };
    let changed = conn.execute(
        "UPDATE review_runs SET state = ?1 WHERE run_key = ?2 AND state = ?3",
        params![state, lane, LANE_RUNNING_STATE],
    )?;
    Ok(changed > 0)
}
