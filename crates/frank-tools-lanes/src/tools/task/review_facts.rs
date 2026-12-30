//! The reviewer verdict counts a landing records for its lane, read the same way `review_hold` reads them.

use std::path::Path;

use frank_archive::child_ledger::ChildEntry;
use frank_session::session::store::{Kind, Role};
use frank_session::session::{SessionEntry, SessionManager};
use frank_types::Message;

use super::agents;
use super::land::{ReviewRule, reviewed_head};

/// The children of `seat` that record the claimed head `sha` or its reviewed head `reviewed` (`reviewed_head`: the
/// earlier commit a mechanical commit carries the review of). A review counts for a head only when the head it records
/// (`transcript_head`, the value `review_runs.head_sha` takes) is one of those two. A child that records no head, or
/// another one, counts for nothing.
pub(super) fn reviews_of<'a>(
    children: &'a [ChildEntry],
    seat: &str,
    sha: &str,
    reviewed: &str,
) -> Vec<&'a ChildEntry> {
    children
        .iter()
        .filter(|child| {
            child.seat == seat
                && child
                    .transcript
                    .as_deref()
                    .and_then(frank_archive::session_archive::transcript_head)
                    .is_some_and(|recorded| same_sha(&recorded, sha) || same_sha(&recorded, reviewed))
        })
        .collect()
}

/// Whether two shas name one commit: one is a prefix of the other, both at least 7 characters long, compared in lower
/// case (a claimed sha may be written in upper case; git's own output is lower case).
fn same_sha(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    a.len() >= 7 && b.len() >= 7 && (a.starts_with(&b) || b.starts_with(&a))
}

/// Whether a verdict line naming `named` binds a claim to `sha`/`reviewed`: unnamed, or prefix-consistent with
/// either. A verdict naming another head counts for neither.
fn verdict_on_head(named: Option<String>, sha: &str, reviewed: &str) -> bool {
    named.is_none_or(|named| same_sha(&named, sha) || same_sha(&named, reviewed))
}
/// The sha a child's verdict line names, when its transcript names one.
fn named_verdict_sha(child: &ChildEntry) -> Option<String> {
    let path = child.transcript.as_deref()?;
    frank_session::session::lane_report::transcript_verdict_sha(path)
}
/// The grouping key for newest-verdict-per-model: the child's model, else the model its latest start named
/// (`named_model`), else, for a child with none, its lane alone, so unknown-model reviews never supersede one
/// another. Mirrors the model key of `frank_archive::session_archive::head_review_outcome`.
pub(super) fn model_key(child: &ChildEntry) -> String {
    match child.model.as_deref().filter(|model| !model.is_empty()) {
        Some(model) => model.to_owned(),
        None => match child.named_model.as_deref().filter(|model| !model.is_empty()) {
            Some(model) => model.to_owned(),
            None => format!("\u{0}lane:{}", child.lane.as_deref().unwrap_or_default()),
        },
    }
}

/// The numeric part of a child id: the whole id parsed as `u64`, else the digits after the last
/// `-` (so `lane-example` reads 12345; a dotted label such as `auto.research` falls back to 0),
/// fallback 0.
fn numeric_id(child: &ChildEntry) -> u64 {
    child
        .id
        .parse::<u64>()
        .ok()
        .or_else(|| child.id.rsplit('-').next().and_then(|tail| tail.parse::<u64>().ok()))
        .unwrap_or(0)
}

/// The order newest-per-model is decided by, the archive's `(settle, id, lane)`: settle time is
/// `started + duration_ms` when `duration_ms` is present and `started` is set, else `started`,
/// else 0 (no duration and an unset `started`). `ChildEntry` carries no `minutes` field, so the
/// archive's `minutes * 60000` fallback has no source here. Then the numeric child
/// id (see [`numeric_id`]), then the id string, then the lane. On exact key equality the
/// later-scanned candidate wins (`>=` replace), matching the archive reduction.
pub(super) fn order_key(child: &ChildEntry) -> (u64, u64, String, String) {
    let settle = match child.duration_ms {
        Some(duration_ms) if child.started != 0 => child.started.saturating_add(duration_ms),
        Some(_) => 0,
        None => child.started,
    };
    (
        settle,
        numeric_id(child),
        child.id.clone(),
        child.lane.clone().unwrap_or_default(),
    )
}

/// The child's counted verdict word: PASS, FAIL or FINDINGS from its transcript. FINDINGS
/// counts even when the child left no structured findings: a bare FINDINGS marker is still a
/// veto, matching archive ingest, which synthesizes a P1 finding for it. `None` for BLOCKED
/// and no word: uncounted words neither count nor supersede an older counted verdict, in
/// tier, counts and head review alike. Completed-ness is the caller's check.
pub(super) fn counted_word(child: &ChildEntry) -> Option<String> {
    let word = child
        .transcript
        .as_ref()
        .and_then(|path| frank_session::session::lane_report::transcript_verdict_word(path))?;
    match word.as_str() {
        "PASS" | "FAIL" | "FINDINGS" => Some(word),
        _ => None,
    }
}

/// The reviewer verdicts `review_hold` reads for `sha`, counted over every reviewer child that records the reviewed
/// head: `(passes, fails)`. Both counts come from the newest counted completed verdict per model (see
/// `model_key`/`order_key`/`counted_word`): `passes` is one per model whose newest counted verdict is PASS (a
/// superseded PASS counts for nothing), `fails` is one per model whose newest counted verdict is FAIL or FINDINGS,
/// plus one per incomplete child (running, or ended non-completed), as before, so a newer PASS from the
/// same model supersedes an older FAIL and a newer FAIL supersedes an older PASS. BLOCKED and no-word
/// children are uncounted: they neither count nor supersede. `trunk` is the trunk ref a
/// mechanical merge brings in.
pub fn review_counts(
    transcript: Option<&Path>,
    cwd: &Path,
    sha: &str,
    rule: &ReviewRule,
    trunk: &str,
) -> (i64, i64) {
    // The hold refuses a claim that is not a full sha, so a stored count of one must not record a match either.
    if sha.len() != 40 {
        return (0, 0);
    }
    let reviewed = reviewed_head(cwd, sha, trunk);
    let children = transcript
        .map(|path| frank_archive::child_ledger::read(&agents::dir_of_path(path)))
        .unwrap_or_default();
    // A verdict naming another head is no verdict here: skip the child, neither pass nor fail.
    let mut fails = 0_i64;
    let mut newest: std::collections::HashMap<String, ((u64, u64, String, String), String)> =
        std::collections::HashMap::new();
    for child in reviews_of(&children, &rule.seat, sha, &reviewed)
        .into_iter()
        .filter(|child| verdict_on_head(named_verdict_sha(child), sha, &reviewed))
    {
        if child.duration_ms.is_none() || child.status != "completed" {
            fails += 1;
            continue;
        }
        let Some(word) = counted_word(child) else {
            continue;
        };
        let key = model_key(child);
        let order = order_key(child);
        match newest.get(&key) {
            Some((existing, _)) if *existing > order => {}
            _ => {
                newest.insert(key, (order, word));
            }
        }
    }
    let passes = newest.values().filter(|(_, word)| word == "PASS").count() as i64;
    fails += newest
        .values()
        .filter(|(_, word)| word != "PASS")
        .count() as i64;
    (passes, fails)
}

/// Whether a reviewer child's accepted yields carry any findings entry (`findings` arrays of
/// `accepted_yield_datas`, the same set archive ingest reads in `review.rs`): a completed BLOCKED
/// carrying findings is BLOCKEDF, which vetoes beside a PASS; a finding-free BLOCKED does not
/// (the `tools/review-gate.sh` invariant). Every accepted yield counts, so an earlier yield's
/// finding is never erased by a later clean one. A transcript that cannot be read carries no
/// findings here; the caller refuses a no-PASS BLOCKED on its word alone either way.
pub(super) fn yield_has_findings(child: &ChildEntry) -> bool {
    let Some(text) = transcript_text(child) else {
        return false;
    };
    frank_session::session::lane_report::accepted_yield_datas(&frank_session::session::lane_report::round_transcript(&text, None))
        .iter()
        .any(|data| data["findings"].as_array().is_some_and(|entries| !entries.is_empty()))
}

/// The child's whole saved transcript, compressed or not; `None` when it has none that reads.
fn transcript_text(child: &ChildEntry) -> Option<String> {
    let path = child.transcript.as_deref()?;
    let resolved = frank_session::session::store_caps::resolve_transcript(path)
        .unwrap_or_else(|| path.to_path_buf());
    let bytes = frank_session::session::store_caps::read_transcript(&resolved).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Whether a completed yielded child is a real PASS for the review hold: completed, with
/// transcript-verdict PASS. The reviewer loop's finding-free-BLOCKED skip requires a PASS winner
/// of this shape, never a bare verdict word over a different outcome.
pub(super) fn is_completed_pass(child: &ChildEntry) -> bool {
    child.duration_ms.is_some()
        && child.status == "completed"
        && child
            .transcript
            .as_deref()
            .is_some_and(|path| frank_session::session::lane_report::transcript_verdict_word(path).as_deref() == Some("PASS"))
}

/// Whether a completed BLOCKED winner carries no findings (the `tools/review-gate.sh`
/// BLOCKEDF rule): skipped in the hold only beside a completed PASS winner.
pub(super) fn is_finding_free_blocked(child: &ChildEntry) -> bool {
    child.duration_ms.is_some()
        && child.status == "completed"
        && child.transcript.as_deref().is_some_and(|path| frank_session::session::lane_report::transcript_verdict_word(path).as_deref() == Some("BLOCKED"))
        && !yield_has_findings(child)
}

/// The findings a reviewer left for the head it refused: its report text, cut to `cap` bytes on a character
/// boundary. A reviewer that left no report text says so, so a refusal never ends on a bare colon.
pub fn reviewer_findings(path: &Path, cap: usize) -> String {
    const NONE: &str = "the reviewer left no report text";
    let Some(report) = frank_session::session::lane_report::report_of(path) else {
        return NONE.to_string();
    };
    let report = report.trim();
    if report.is_empty() {
        return NONE.to_string();
    }
    if report.len() <= cap {
        return report.to_string();
    }
    let mut cut = cap;
    while cut > 0 && !report.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut findings = report[..cut].to_string();
    findings.push_str(&format!(" … (findings cut at {cap} bytes)"));
    findings
}

/// The reviewers that ran on one head, as the `yield` refusal reads them.
pub(crate) struct HeadReview {
    /// Whether any reviewer child, running or settled, recorded the head.
    pub reviewed: bool,
    /// The ids of the reviewer children that recorded the head and whose newest counted completed verdict per model
    /// is FAIL or counted FINDINGS: a newer PASS from the same model supersedes an older FAIL, so it is not listed.
    pub failing: Vec<String>,
    /// The review rounds started by reviving a reviewer: the most `REVIEW_ROUND` entries any one reviewer child
    /// holds, whatever head it recorded. Reviewers revived side by side are one round.
    pub revived: usize,
}

/// The reviewer children (`seat`) that record the reviewed head of `head` (`reviewed_head`), read from the ledger in
/// `dir`. `trunk` is the trunk ref a mechanical merge brings in.
pub(crate) fn head_review(dir: &Path, cwd: &Path, head: &str, seat: &str, trunk: &str) -> HeadReview {
    let reviewed = reviewed_head(cwd, head, trunk);
    let children = frank_archive::child_ledger::read(dir);
    let mut review = HeadReview {
        reviewed: false,
        failing: Vec::new(),
        revived: children
            .iter()
            .filter(|child| child.seat == seat)
            .filter_map(transcript_text)
            .map(|text| frank_session::session::lane_report::reopened_rounds(&text))
            .max()
            .unwrap_or(0),
    };
    let mut newest: std::collections::HashMap<String, ((u64, u64, String, String), &ChildEntry, Option<String>)> =
        std::collections::HashMap::new();
    for child in reviews_of(&children, seat, head, &reviewed) {
        // A verdict naming another head does not veto (or clear) this one.
        if !verdict_on_head(named_verdict_sha(child), head, &reviewed) {
            continue;
        }
        review.reviewed = true;
        if child.duration_ms.is_none() || child.status != "completed" {
            continue;
        }
        let Some(word) = counted_word(child) else {
            continue;
        };
        let key = model_key(child);
        let order = order_key(child);
        match newest.get(&key) {
            Some((existing, _, _)) if *existing > order => {}
            _ => {
                newest.insert(key, (order, child, Some(word)));
            }
        }
    }
    let mut winners: Vec<_> = newest
        .into_values()
        .filter(|(_, _, word)| matches!(word.as_deref(), Some("FAIL" | "FINDINGS")))
        .collect();
    winners.sort_by(|a, b| a.0.cmp(&b.0));
    review.failing = winners.into_iter().map(|(_, child, _)| child.id.clone()).collect();
    review
}

/// How many `task` calls in `session`'s journal launched a child of `seat`: the non-error spawn results (the ones
/// with `details.children`) where an agent equal to `seat` got a lane. A `task wait` on that child lists it again in
/// `details.results` but launches nothing, so it counts nothing.
pub(crate) fn review_batches(session: &SessionManager, seat: &str) -> usize {
    let Ok(entries) =
        session.entries_of_kinds(false, |kind| kind == Kind::Message(Role::ToolResult))
    else {
        return 0;
    };
    entries
        .iter()
        .filter_map(|entry| match &**entry {
            SessionEntry::Message(entry) => match &entry.message {
                Message::ToolResult(result)
                    if result.tool_name == super::NAME.as_str() && !result.is_error =>
                {
                    result.details.as_ref()
                }
                _ => None,
            },
            _ => None,
        })
        .filter(|details| launched_seat(details, seat))
        .count()
}

/// Whether a `task` result's details say it launched a child of `seat`: a `details.children` row with a lane whose
/// id is an agent equal to `seat` in `details.results`.
fn launched_seat(details: &serde_json::Value, seat: &str) -> bool {
    let rows = |key: &str| details.get(key).and_then(|rows| rows.as_array()).into_iter().flatten();
    rows("children")
        .filter(|child| child.get("lane").is_some_and(|lane| !lane.is_null()))
        .any(|child| {
            rows("results").any(|row| {
                row.get("id") == child.get("id") && row.get("agent").and_then(|agent| agent.as_str()) == Some(seat)
            })
        })
}
