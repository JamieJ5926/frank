use rusqlite::{Connection, params};
use std::collections::HashMap;
use super::{HeadReviewBlocker, HeadReviewCandidate, full_sha};

/// A review row whose stored head did not resolve to the request: `ambiguous` when its short prefix
/// is shared by >1 full identity (holds approval), `unattributed` when shared by none (never holds
/// or credits). `identities` names the competing full heads; empty when unattributed.
pub struct HeadReviewUnresolved {
    pub lane: String,
    pub model: String,
    pub word: String,
    pub findings: String,
    pub stored_head: String,
    pub identities: Vec<String>,
}

/// Classification of a head's review rows: `status` is `"ambiguous"` if any candidate is ambiguous,
/// `"unattributed"` if none resolved but some were unattributed, else `"resolved"`. `blocker` is the
/// earliest blocking resolved row, as the blocker computation did before this split.
pub struct HeadReviewOutcome {
    pub status: &'static str,
    pub blocker: Option<HeadReviewBlocker>,
    pub ambiguous: Vec<HeadReviewUnresolved>,
    pub unattributed: Vec<HeadReviewUnresolved>,
}

impl HeadReviewOutcome {
    /// Whether approval must be held: any ambiguous candidate, regardless of verdict word.
    pub fn holds(&self) -> bool {
        !self.ambiguous.is_empty()
    }
}

/// Whether a `FINDINGS` finding of this stored priority blocks: priority 0 or 1 does, and so does an unknown
/// (NULL or unparseable) one, which cannot be shown non-blocking.
pub(in crate::session_archive) fn finding_blocks(priority: Option<&str>) -> bool {
    !priority.and_then(|value| value.parse::<f64>().ok()).is_some_and(|value| value >= 2.0)
}

/// Classifies every archive review row that could name `head` as resolved, ambiguous, or
/// unattributed (see the identity rule in `review.rs`), and returns the earliest
/// blocking resolved row. Ambiguous rows hold approval (`HeadReviewOutcome::holds`); unattributed
/// rows neither hold nor credit a PASS and are surfaced, not dropped. `Err` when the archive
/// cannot be read.
pub fn head_review_outcome(
    conn: &Connection,
    head: &str,
) -> Result<HeadReviewOutcome, rusqlite::Error> {
    let head = head.to_ascii_lowercase();
    let runs = {
        // The short heads that prefix ?1 nest: the shortest, which sorts first, decides which full siblings to load.
        let mut stmt = conn.prepare(concat!(
            "WITH short(sha) AS MATERIALIZED ( \
                 SELECT min(head_sha) FROM review_runs WHERE head_sha IS NOT NULL AND length(head_sha) < 40 AND ",
            crate::session_archive::head_identity::same_commit!("?1", "head_sha"),
            ") \
             SELECT r.id, r.lane, r.model, r.verdict_line, r.started_ms, r.minutes, \
             lr.wall_ms, r.head_sha FROM review_runs r \
             LEFT JOIN lane_runs lr ON lr.lane = r.lane \
             WHERE ",
            crate::session_archive::head_identity::same_commit!("?1", "r.head_sha"),
            " OR (length(r.head_sha) = 40 AND ",
            crate::session_archive::head_identity::same_commit!("r.head_sha", "(SELECT sha FROM short)"),
            ") ORDER BY r.id ASC",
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
                row.get::<_, Option<String>>(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    // Distinct full identities present among the candidate rows. Sibling full rows pulled in only
    // for their identity are in this set but are never themselves resolved unless they match.
    let mut full: Vec<String> = runs
        .iter()
        .filter_map(|(_, _, _, _, _, _, _, stored)| {
            let stored = stored.as_deref()?;
            (stored.len() == 40).then(|| stored.to_ascii_lowercase())
        })
        .collect();
    full.sort();
    full.dedup();
    // Single pass over the already-loaded rows (finding 8): group the full identities by prefix
    // once, so classifying each short row is a map lookup instead of a fresh scan of `full`.
    // Keys are the distinct short prefixes present among the short rows; their matching full
    // identities are collected in this one pass.
    let mut short_prefixes: Vec<String> = Vec::new();
    for (_, _, _, _, _, _, _, stored) in &runs {
        let stored = stored.as_deref().unwrap_or_default().to_ascii_lowercase();
        if (7..40).contains(&stored.len())
            && (head.starts_with(&stored) || stored.starts_with(&head))
            && !short_prefixes.contains(&stored)
        {
            short_prefixes.push(stored);
        }
    }
    let mut identities_of: HashMap<String, Vec<String>> = HashMap::new();
    for identity in &full {
        for prefix in &short_prefixes {
            if identity.starts_with(prefix) {
                identities_of.entry(prefix.clone()).or_default().push(identity.clone());
            }
        }
    }
    // Finding 1: a stored abbreviation the archive holds no full row for (the backfill writes
    // short ids) resolves when git uniquely resolves it to the requested head. Resolved lazily,
    // once per distinct prefix, only on the path that would otherwise mark it unattributed.
    let mut git_resolved: HashMap<String, bool> = HashMap::new();
    let resolves_via_git = |stored: &str, git_resolved: &mut HashMap<String, bool>| -> bool {
        *git_resolved.entry(stored.to_owned()).or_insert_with(|| {
            full_sha(stored).is_some_and(|resolved| {
                let resolved = resolved.to_ascii_lowercase();
                resolved == head || resolved.starts_with(&head)
            })
        })
    };
    let mut ambiguous: Vec<HeadReviewUnresolved> = Vec::new();
    let mut unattributed: Vec<HeadReviewUnresolved> = Vec::new();
    let mut resolved_runs: Vec<(i64, Option<String>, Option<String>, Option<String>, Option<i64>, Option<f64>, Option<i64>)> = Vec::new();
    for (id, lane, model, verdict_line, started_ms, minutes, wall_ms, stored) in runs {
        let stored_lower = stored.unwrap_or_default().to_ascii_lowercase();
        let word_of = verdict_line
            .as_deref()
            .and_then(frank_session::session::lane_report::verdict_word)
            .unwrap_or_default();
        if stored_lower.len() == 40 {
            if stored_lower == head {
                resolved_runs.push((id, lane, model, verdict_line, started_ms, minutes, wall_ms));
            } else if head.len() < 40 && stored_lower.starts_with(&head) {
                let matches: Vec<String> = full.iter().filter(|f| f.starts_with(&head)).cloned().collect();
                if matches.len() == 1 {
                    resolved_runs.push((id, lane, model, verdict_line, started_ms, minutes, wall_ms));
                } else {
                    ambiguous.push(unresolved(&lane, &model, &word_of, id, conn, &stored_lower, matches)?);
                }
            }
            // A sibling full row returned only for its identity contributes to `full` and is
            // neither resolved nor ambiguous itself.
        } else if (7..40).contains(&stored_lower.len()) && (head.starts_with(&stored_lower) || stored_lower.starts_with(&head)) {
            let identities: Vec<String> = identities_of.get(&stored_lower).cloned().unwrap_or_default();
            if identities.is_empty() {
                if resolves_via_git(&stored_lower, &mut git_resolved) {
                    resolved_runs.push((id, lane, model, verdict_line, started_ms, minutes, wall_ms));
                } else {
                    unattributed.push(unresolved(&lane, &model, &word_of, id, conn, &stored_lower, identities)?);
                }
            } else if identities.len() == 1
                && (identities[0] == head || identities[0].starts_with(&head))
            {
                resolved_runs.push((id, lane, model, verdict_line, started_ms, minutes, wall_ms));
            } else {
                ambiguous.push(unresolved(&lane, &model, &word_of, id, conn, &stored_lower, identities)?);
            }
        }
    }
    let runs = resolved_runs;
    let any_resolved = !runs.is_empty();
    let mut newest: HashMap<String, HeadReviewCandidate> = HashMap::new();
    for (id, lane, model, verdict_line, started_ms, minutes, wall_ms) in runs {
        let word = verdict_line
            .as_deref()
            .and_then(frank_session::session::lane_report::verdict_word)
            .unwrap_or_default();
        if word != "PASS" && word != "FAIL" && word != "FINDINGS" {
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
            let rows = stmt
                .query_map(params![id], |row| {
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
                blocking = rows.iter().any(|(priority, _)| finding_blocks(priority.as_deref()));
            }
            rows.into_iter().map(|(_, text)| text).collect::<Vec<_>>()
        };
        // An INVALID FINDINGS row (no finding rows) neither counts nor supersedes. A bare FAIL
        // does count for grouping (it is stored with empty findings) but never blocks below.
        if word == "FINDINGS" && findings.is_empty() {
            continue;
        }
        // FINDINGS with rows but none priority 0/1 re-reads as a PASS with follow-ups: it
        // supersedes as PASS and holds nothing.
        let word = if word == "FINDINGS" && !blocking { "PASS" } else { word.as_str() };
        let lane_key = lane.clone().unwrap_or_default();
        let settle = started_ms
            .and_then(|started| {
                wall_ms
                    .map(|wall_ms| started.saturating_add(wall_ms))
                    .or_else(|| minutes.map(|minutes| started.saturating_add((minutes * 60_000.0) as i64)))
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
        match newest.get(&key) {
            Some(existing) if existing.order > candidate.order => {}
            _ => {
                newest.insert(key, candidate);
            }
        }
    }
    let mut blockers: Vec<HeadReviewCandidate> = newest
        .into_values()
        .filter(|candidate| {
            (candidate.word == "FAIL" || candidate.word == "FINDINGS")
                && !candidate.findings.is_empty()
        })
        .collect();
    blockers.sort_by(|a, b| a.order.cmp(&b.order));
    let blocker = blockers.into_iter().next().map(|blocker| HeadReviewBlocker {
        lane: blocker.lane.unwrap_or_default(),
        model: blocker.model.unwrap_or_else(|| "unknown".to_owned()),
        word: blocker.word,
        findings: blocker.findings.join("; "),
    });
    let status = if !ambiguous.is_empty() {
        "ambiguous"
    } else if !unattributed.is_empty() && !any_resolved {
        "unattributed"
    } else {
        "resolved"
    };
    Ok(HeadReviewOutcome {
        status,
        blocker,
        ambiguous,
        unattributed,
    })
}

/// Builds one unresolved row, loading its findings like the blocker path so the caller can name it.
fn unresolved(lane: &Option<String>, model: &Option<String>, word: &str, id: i64, conn: &Connection, stored_head: &str, identities: Vec<String>) -> Result<HeadReviewUnresolved, rusqlite::Error> {
    let findings = if word == "PASS" { String::new() } else {
        let mut stmt = conn.prepare("SELECT priority, file_path, line_start, title FROM review_findings WHERE run_id = ?1 ORDER BY ordinal ASC")?;
        let rows = stmt.query_map(params![id], |row| Ok(format!("{} {}:{} | {}", row.get::<_, Option<String>>(0)?.unwrap_or_default(), row.get::<_, Option<String>>(1)?.unwrap_or_default(), row.get::<_, Option<i64>>(2)?.map_or_else(String::new, |n| n.to_string()), row.get::<_, Option<String>>(3)?.unwrap_or_default())))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?.join("; ")
    };
    Ok(HeadReviewUnresolved { lane: lane.clone().unwrap_or_default(), model: model.clone().unwrap_or_else(|| "unknown".to_owned()), word: word.to_owned(), findings, stored_head: stored_head.to_owned(), identities })
}
