use crate::spawn_host::SpawnHost;
use frank_archive::session_archive::{reported_head, review_head};
use frank_lanes::children::{ChildStatus, LaneReport, is_unfinished_end};
use frank_loader::Seat;
use frank_loader::playbook::PlaybookFile;
use frank_loader::workflow_check::{DEFAULT_WORDS, Subject, check};
use frank_session::session::lane_report::{
    ending_verdict_line, report_of, reviewer_verdict_line, reviewer_verdict_of, verdict_prose_lines,
    verdict_word,
};
use frank_settings::factory::FactorySettings;
use frank_types::yield_report;
use frank_types::LaneState;

use super::child::failed;

/// The one-line playbook verdict a settled child's task result carries, so the parent sees the
/// same `check-playbook-steps` line `frank lane check` prints, from the same check over the
/// child's transcript. `None` when the brief names no playbook or the check could not run.
pub(super) async fn playbook_verdict(
    host: &dyn SpawnHost,
    playbooks: &[PlaybookFile],
    seat: &Seat,
    report: &LaneReport,
) -> Option<String> {
    let transcript = report.transcript.as_ref()?;
    let seat_has_todo = super::seat_has_todo(host, Some(seat)).ok()?;
    let factory = host.settings().get::<FactorySettings>().enabled;
    let research_online = host
        .settings()
        .get::<frank_settings::research::ResearchSettings>()
        .online;
    let transcript = transcript.clone();
    let playbooks = playbooks.to_vec();
    let skills = host.skills().to_vec();
    // Off the loop: the check reads and parses the whole transcript, which would stall every lane.
    tokio::task::spawn_blocking(move || {
        let subject = Subject {
            transcript: &transcript,
            playbooks: &playbooks,
            skills: &skills,
            seat_has_todo,
            // The child has settled, so no step is pending.
            active: false,
            factory,
            research_online,
            // This verdict reads the child's own transcript only; `frank lane check` also reads its started children.
            children: &[],
        };
        let mut outcome = check(&subject, false, DEFAULT_WORDS);
        outcome
            .lines
            .pop()
            .filter(|line| line.starts_with("check-playbook-steps"))
    })
    .await
    .ok()
    .flatten()
}

/// The verdict a completed reviewer child's own record gives, through the one total rule the archive
/// stores. This carries no head to bind against (`LaneReport` holds none, `crates/frank-lanes/src/children.rs:961`),
/// so a verdict-line sha is not checked here: head binding lives at the sites that know the head
/// (the archive ingest, `review_facts`, `panel_bind`). The guard reads this value, never display prose:
/// a marker quoted in prose is not a verdict.
pub(super) fn reviewer_verdict(report: &LaneReport) -> Option<String> {
    match report.transcript.as_deref() {
        Some(transcript) => reviewer_verdict_line(transcript),
        None => report
            .data
            .as_ref()
            .and_then(reviewer_verdict_of)
            .or_else(|| report.output.as_deref().and_then(ending_verdict_line)),
    }
}

/// How a reviewer child's missing `VERDICT:` line was tried for; it names the reason the child settles failed.
#[derive(Clone, Copy)]
pub(super) enum Steer {
    /// Revived once with a steer for the line, and the revived text still has none.
    Revived,
    /// Not revived: the run kept no session to steer.
    NoSession,
    /// Not revived: this settle path does not steer. Settling (adopt.rs) holds no handle on Subagents to run a steer, and the children ledger records no depth, which a revive needs.
    NoSteerPath,
}

/// The verdict guard: a reviewer seat child that completed with no verdict from its own record
/// settles failed. `verdict` is that record's verdict from `shape` (the one total rule), never a
/// scan of the display text. Every settle path runs the guard the same way.
pub(super) fn verdict_guard(
    finished: (ChildStatus, String, Option<String>),
    reviewer: bool,
    steer: Steer,
    verdict: &Option<String>,
) -> (ChildStatus, String, Option<String>) {
    if reviewer && matches!(finished.0, ChildStatus::Completed) && verdict.is_none() {
        without_verdict(finished, steer)
    } else {
        finished
    }
}

/// Whether a settled report needs the one verdict steer: a failed lane, whose shape text is what
/// it wrote before it failed rather than a verdict, or a completed lane whose record gave no
/// verdict. A cancelled lane never auto-revives here; nor do budget, running or unknown states.
pub(super) fn needs_verdict_steer(report: &LaneReport, reviewer: bool) -> bool {
    matches!(report.state, LaneState::Failed)
        || (matches!(report.state, LaneState::Completed) && shape(report, reviewer).1.is_none())
}

/// The state a reviewer seat child settles in when its final text has no `VERDICT:` line and the
/// steer could not give one, named by `steer`. The child is `failed`, the reason is its error, and
/// its own text follows the reason, so the parent acts on a state rather than a completed report
/// with no verdict.
pub(super) fn without_verdict(
    finished: (ChildStatus, String, Option<String>),
    steer: Steer,
) -> (ChildStatus, String, Option<String>) {
    let reason = match steer {
        Steer::Revived => {
            "The reviewer's last message has no VERDICT: line, even after the steer that asked for one (task.reviewVerdictSteer)."
        }
        Steer::NoSession => {
            "The reviewer's last message has no VERDICT: line, and its session was not saved, so it could not be steered for one."
        }
        Steer::NoSteerPath => {
            "The reviewer's last message has no VERDICT: line, and it settled on a path that does not steer one (a daemon handover read-back or a write agent:// revive), so it settles failed (task.reviewVerdictSteer)."
        }
    };
    let output = if finished.1.is_empty() {
        reason.to_owned()
    } else {
        format!("{reason}\n\n{}", finished.1)
    };
    (ChildStatus::Failed, output, Some(reason.to_owned()))
}

/// The state a reviewer seat child settles in when its report names a VERDICT but no reviewed head: the
/// `Reviewed head: <sha>` line, with the full 40-character sha, is what the archive binds the review to.
/// The child is `failed`, the reason tells the reviewer which line to add, and its own text follows it.
fn without_head(text: String) -> (ChildStatus, String, Option<String>) {
    let reason = "The reviewer's report has a VERDICT: line but no reviewed head. Add the line `Reviewed head: <sha>` with the full 40-character sha of the commit you reviewed; the review binds to that head only through that line.";
    let output = if text.is_empty() {
        reason.to_owned()
    } else {
        format!("{reason}\n\n{text}")
    };
    (ChildStatus::Failed, output, Some(reason.to_owned()))
}

/// Whether a reviewer's report names a full head the archive binds: `reported_head` read, then `review_head`
/// (a 40-character sha), the archive's own two rules. The text is the one the archive reads for the head
/// (`report_of` over the transcript). A child with no transcript is read from its last text.
fn names_reviewed_head(report: &LaneReport) -> bool {
    let text = report
        .transcript
        .as_deref()
        .and_then(report_of)
        .or_else(|| report.output.clone())
        .unwrap_or_default();
    review_head(reported_head(&text).as_deref(), None).is_some()
}

/// The text a completed lane, or one that ended unfinished, hands its parent: its yield's text
/// (`yield_report`), else its last assistant text. Empty when neither exists. The yield comes first because
/// a row read over the wire holds only the first line of the output.
pub(crate) fn completed_text(report: &LaneReport) -> String {
    yield_report(&report.data)
        .or_else(|| frank_types::yield_payload_text(&report.data))
        .or_else(|| report.output.clone())
        .unwrap_or_default()
}

/// The completed text with the record's verdict. Only the last prose line opening with `VERDICT:`
/// can be replaced (for example, a PASS over a P1 finding). If there is no such line, add the
/// canonical verdict outside any example. The guard uses the verdict beside the text in `shape`'s
/// return, never the display text.
fn completed_with_yield_verdict(report: &LaneReport, verdict: &Option<String>) -> String {
    let mut text = completed_text(report);
    let Some(canonical) = verdict else {
        return text;
    };
    let written = verdict_prose_lines(&text)
        .map(str::trim)
        .filter(|line| {
            line.trim_start_matches(['*', '_'])
                .get(..8)
                .is_some_and(|start| start.eq_ignore_ascii_case("VERDICT:"))
        })
        .last();
    if let Some(line) = written {
        if verdict_word(line) != verdict_word(canonical) {
            // The trimmed line still borrows from `text`; replace its body, not its whitespace.
            let start = line.as_ptr() as usize - text.as_ptr() as usize;
            let end = start + line.len();
            text.replace_range(start..end, canonical);
        }
        return text;
    }

    let original_len = text.len();
    if !text.is_empty() && !text.ends_with(['\r', '\n']) {
        text.push('\n');
    }
    let start = text.len();
    text.push_str(canonical);
    if verdict_prose_lines(&text)
        .last()
        .is_some_and(|line| line.as_ptr() == text[start..].as_ptr())
    {
        return text;
    }

    // An unclosed fence hid the appended line. Keep the example intact and put the verdict first.
    text.truncate(original_len);
    format!("{canonical}\n\n{text}")
}

/// Reads a daemon lane's report into the status, output and error its child row shows, carrying the
/// canonical verdict of a completed reviewer's own record beside the text. Only a reviewer seat's
/// completed report has its display verdict normalized.
pub(super) fn shape(
    report: &LaneReport,
    reviewer: bool,
) -> ((ChildStatus, String, Option<String>), Option<String>) {
    match report.state {
        LaneState::Completed if reviewer => {
            let verdict = reviewer_verdict(report);
            let text = completed_with_yield_verdict(report, &verdict);
            let finished = if verdict.is_some() && !names_reviewed_head(report) {
                without_head(text)
            } else {
                (ChildStatus::Completed, text, None)
            };
            (finished, verdict)
        }
        LaneState::Completed => ((ChildStatus::Completed, completed_text(report), None), None),
        // An unfinished end (no yield, or todo items open) keeps the report it handed in, or else the last text
        // it wrote, and the parent reads that text under the reason line. Other failed lanes show their error alone.
        LaneState::Failed => {
            let error = report.error.clone().unwrap_or_else(|| {
                "The child stopped with an error and gave no message.".to_owned()
            });
            let text = completed_text(report);
            let finished = match text.trim() {
                text if !text.is_empty() && is_unfinished_end(&error) => (
                    ChildStatus::Failed,
                    format!("{error}\n\n{text}"),
                    Some(error),
                ),
                _ => failed(error),
            };
            (finished, None)
        }
        // A cancelled lane's error names who cancelled it. Its task result reads that reason, then the
        // last text the lane wrote, as a failed lane's does.
        LaneState::Cancelled => {
            let reason = report
                .error
                .clone()
                .unwrap_or_else(|| "The child was cancelled and gave no reason.".to_owned());
            let output = match report
                .output
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                Some(text) => format!("{reason}\n\n{text}"),
                None => reason.clone(),
            };
            ((ChildStatus::Cancelled, output, Some(reason)), None)
        }
        LaneState::Budget => (
            budgeted(
                report.error.clone().unwrap_or_default(),
                report.output.clone(),
            ),
            None,
        ),
        // A report is built only from a settled row, so these two are unreachable; a state this
        // build cannot read is reported as a failure rather than dropped.
        LaneState::Running | LaneState::Unknown => (
            failed(format!(
                "The child's lane reported the state {}.",
                report.state.as_str()
            )),
            None,
        ),
    }
}

/// A child whose budget is spent ends `budget`, whatever else its turn held. Its output is the last
/// text it wrote, then the limit that ran out, and its error names the limit alone. A spent
/// tool-call budget opens the report `BLOCKED maxToolCalls <n>`, unless the child's own text already
/// opens with `BLOCKED` or `ISSUES`, so the parent reads the stop before the child's words.
fn budgeted(message: String, output: Option<String>) -> (ChildStatus, String, Option<String>) {
    let text = super::budget::cap_report(&message, output.as_deref());
    (ChildStatus::Budget, text, Some(message))
}

