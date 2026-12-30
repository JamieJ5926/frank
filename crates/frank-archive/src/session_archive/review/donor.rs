use super::{HEAD_REVISION, HeadReviewBlocker, HeadReviewCandidate};
use rusqlite::{Connection, params};
use std::collections::HashMap;

/// `head_review_blocker` for the donor code commit below a pure trunk-merge tip: the same
/// newest-counted-per-model grouping for `PASS`/`FAIL`/`FINDINGS`, judged by the strict gate's
/// veto conditions (`tools/review-gate.sh` `trunk_merge_donor_veto`, an earlier issue): a newest `FAIL`
/// blocks bare or with finding rows, and a newest `FINDINGS` blocks only with at least one
/// finding row. A landed `PASS` on the merge tip itself therefore never clears a held donor.
/// `BLOCKED` stays out of the newest-per-model reduction (`review-ready.py` tallies it apart):
/// every `BLOCKED` row carrying findings (`BLOCKEDF`) vetoes on its own, so a later `PASS` from
/// the same model never clears an earlier `BLOCKEDF`, and a bare `BLOCKED` supersedes nothing.
/// Deferred parity gap: Python also drops a `FAIL`/`FINDINGS` donor row whose finding citations
/// do not resolve at the donor tree; this read has no repo to resolve them against, so such a
/// row still blocks here (the fail-closed direction).
///
/// A `PASS` row written under an older head-derivation revision is dropped before grouping, as in
/// the strict gate (`tools/review-ready.py` `gate_verdicts`/`_donor_veto_tally`): it may name the
/// wrong head, so it must never supersede a same-model `FAIL`/`FINDINGS` that counts at any
/// revision. The threshold is this build's own `HEAD_REVISION` (`super::HEAD_REVISION`, the same
/// constant the ingester stamps on each row), not Python's `min(tree, installed)`: the running
/// binary is the ingester, so there is no second revision to take the minimum with. The backfill's
/// nulling of stale `PASS` rows is a separate write pass; this drop needs no backfill to have run.
///
/// Main's priority semantics (a8388804b11, as fixed by 82e313b97a8/a02382d7405) apply in every
/// mode, donor included: candidate priority is the stored `Option<String>` text; a `FINDINGS` group
/// in which every row parses to >= 2 re-reads as `PASS` (follow-ups, no backfill), while any row
/// unknown/unparseable or < 2 keeps it a blocking `FINDINGS`. The stale-`PASS` drop applies to the
/// effective `PASS` after that re-read, so a stale P2/P3-only `FINDINGS` is dropped rather than
/// superseding a same-model blocker as a fresh `PASS`.
pub fn head_review_blocker_donor(
    conn: &Connection,
    head: &str,
) -> Result<Option<HeadReviewBlocker>, rusqlite::Error> {
    head_review_blocker_counted(conn, head, ReviewCountMode::Donor)
}

/// Which verdicts a counted read lets block, per mode above.
pub(super) enum ReviewCountMode {
    Own,
    Fallback,
    Donor,
}

pub(super) fn head_review_blocker_counted(
    conn: &Connection,
    head: &str,
    mode: ReviewCountMode,
) -> Result<Option<HeadReviewBlocker>, rusqlite::Error> {
    let runs = {
        let mut stmt = conn.prepare(concat!(
            "SELECT r.id, r.lane, r.model, r.verdict_line, r.started_ms, r.minutes, \
             lr.wall_ms, r.head_revision FROM review_runs r \
             LEFT JOIN lane_runs lr ON lr.lane = r.lane \
             WHERE ",
            crate::session_archive::head_identity::same_commit!("?1", "r.head_sha"),
            " ORDER BY r.id ASC",
        ))?;
        stmt.query_map(params![head], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<f64>>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, Option<i64>>(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut newest: HashMap<String, HeadReviewCandidate> = HashMap::new();
    // Donor-mode `BLOCKED` rows with findings, kept apart from `newest` (see the fn doc).
    let mut blocked_findings: Vec<HeadReviewCandidate> = Vec::new();
    for (id, lane, model, verdict_line, started_ms, minutes, wall_ms, head_revision) in runs {
        let word = verdict_line
            .as_deref()
            .and_then(frank_session::session::lane_report::verdict_word)
            .unwrap_or_default();
        if word != "PASS"
            && word != "FAIL"
            && word != "FINDINGS"
            && !(matches!(mode, ReviewCountMode::Fallback | ReviewCountMode::Donor)
                && word == "BLOCKED")
        {
            continue;
        }
        let mut blocking = true;
        let findings = if word == "PASS" {
            Vec::new()
        } else {
            let mut stmt = conn.prepare(
                "SELECT priority, file_path, line_start, title FROM review_findings \
                 WHERE run_id = ?1 ORDER BY ordinal ASC",
            )?;
            let rows = stmt.query_map(params![id], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    format!(
                        "{} {}:{} | {}",
                        row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        row.get::<_, Option<i64>>(2)?
                            .map_or_else(String::new, |line| line.to_string()),
                        row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    ),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
            if word == "FINDINGS" {
                // Stored as Option<String> text: non-blocking only when every row parses to >= 2;
                // unknown/unparseable/NULL blocks (mirrors _blocking_priorities, a02382d7405).
                blocking = rows.iter().any(|(priority, _)| {
                    !priority
                        .as_deref()
                        .and_then(|value| value.parse::<f64>().ok())
                        .is_some_and(|value| value >= 2.0)
                });
            }
            rows.into_iter().map(|(_, text)| text).collect::<Vec<_>>()
        };
        // An INVALID FINDINGS row (no finding rows) neither counts nor supersedes. Checked before
        // the re-read below: a zero-row FINDINGS has no blocking row, but it is INVALID, not PASS.
        // A bare FAIL does count for grouping (empty findings) but never blocks below.
        if word == "FINDINGS" && findings.is_empty() {
            continue;
        }
        let word = if word == "FINDINGS" && !blocking { "PASS" } else { word.as_str() };
        // A `PASS` below the effective revision counts for nothing (see the fn doc): dropped
        // before grouping, so it cannot supersede a same-model blocker. The drop applies to the
        // effective PASS after the priority re-read above, exactly as gate_verdicts guards a
        // reclassified PASS. Every other verdict counts at any revision — a stale veto is never
        // dropped. A NULL `head_revision` (a row predating the column) reads as 0, as Python's
        // `(get or 0)` does.
        if word == "PASS" && head_revision.unwrap_or(0) < HEAD_REVISION {
            continue;
        }
        let lane_key = lane.clone().unwrap_or_default();
        let settle = started_ms
            .and_then(|started| {
                wall_ms
                    .map(|wall_ms| started.saturating_add(wall_ms))
                    .or_else(|| {
                        minutes.map(|minutes| started.saturating_add((minutes * 60_000.0) as i64))
                    })
                    .or(Some(started))
            })
            .unwrap_or(-1);
        let order = (settle, id, lane_key);
        let key = match model.as_deref() {
            Some(model) if !model.is_empty() => model.to_owned(),
            _ => format!("\u{0}lane:{}", lane.clone().unwrap_or_default()),
        };
        let candidate = HeadReviewCandidate {
            order,
            lane,
            model,
            word: word.to_owned(),
            verdict_line,
            findings,
            blocking,
        };
        if matches!(&mode, ReviewCountMode::Donor) && candidate.word == "BLOCKED" {
            if !candidate.findings.is_empty() {
                blocked_findings.push(candidate);
            }
            continue;
        }
        match newest.get(&key) {
            Some(existing) if existing.order > candidate.order => {}
            _ => {
                newest.insert(key, candidate);
            }
        }
    }
    let mut blockers: Vec<HeadReviewCandidate> = newest
        .into_values()
        .filter(|candidate| match mode {
            ReviewCountMode::Own => {
                (candidate.word == "FAIL" || candidate.word == "FINDINGS")
                    && !candidate.findings.is_empty()
                    && candidate.blocking
            }
            ReviewCountMode::Fallback => {
                ((candidate.word == "FAIL" || candidate.word == "FINDINGS")
                    && !candidate.findings.is_empty()
                    && candidate.blocking)
                    || candidate.word == "BLOCKED"
            }
            ReviewCountMode::Donor => {
                candidate.word == "FAIL"
                    || ((candidate.word == "FINDINGS" || candidate.word == "BLOCKED")
                        && !candidate.findings.is_empty()
                        && candidate.blocking)
            }
        })
        .collect();
    blockers.extend(blocked_findings);
    blockers.sort_by(|a, b| a.order.cmp(&b.order));
    let Some(blocker) = blockers.into_iter().next() else {
        return Ok(None);
    };
    let mut findings = blocker.findings.join("; ");
    if findings.is_empty() {
        findings = blocker
            .verdict_line
            .as_deref()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .unwrap_or("VERDICT: BLOCKED")
            .to_owned();
    }
    Ok(Some(HeadReviewBlocker {
        lane: blocker.lane.unwrap_or_default(),
        model: blocker.model.unwrap_or_else(|| "unknown".to_owned()),
        word: blocker.word,
        findings,
    }))
}
