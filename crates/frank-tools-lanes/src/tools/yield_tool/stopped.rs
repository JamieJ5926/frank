use std::cell::Cell;

use frank_archive::claim_check::{
    CallCounts, ClaimVerdict, ProcessGitView, YieldClaim, check_claim_with_paths, landing_claim, parse_ready_line,
};

use super::code_shape::{self, code_lane_refusal};
use super::{
    BlockedGuard, OutputSchema, ReportCheck, YieldLimits, blocked_refusal, evidence_refusal,
    json_report, opener_refusal, text_fallback_allowed,
};
use crate::empty_lane::is_empty_prose;
use crate::judge::parse_acceptance;

/// The facts a stopped text is judged on, each resolved by the caller from the lane's own host.
pub struct StoppedText<'a> {
    pub text: &'a str,
    pub openers: &'a [String],
    pub output: Option<&'a OutputSchema>,
    pub blocked: Option<&'a BlockedGuard>,
    pub can_write: bool,
    pub counts: CallCounts,
    pub git: &'a ProcessGitView,
    /// The commit the lane's worktree started at, `None` for a shared checkout or a run that is not a lane.
    pub start_head: Option<&'a str>,
    pub written: &'a [String],
    pub named_ref: &'a str,
    pub brief: &'a str,
    pub report_check: Option<&'a ReportCheck>,
    pub limits: YieldLimits,
}

/// The refusal a lane's stopped text earns from the same checks `yield` runs on the text it accepts, or `None` when the text is a result.
pub async fn stopped_text_refusal(stopped: &StoppedText<'_>) -> Option<String> {
    if !text_fallback_allowed(stopped.output) {
        return Some(
            "the lane declares an `output` schema, which prose cannot satisfy: call yield with the result object"
                .to_owned(),
        );
    }
    if let Some(check) = stopped.report_check
        && !parse_acceptance(stopped.brief).is_empty()
        && !is_empty_prose(stopped.text)
        && let Some(message) = evidence_refusal(
            check,
            stopped.limits,
            &Cell::new(0),
            stopped.brief,
            stopped.text,
        )
        .await
    {
        return Some(message);
    }
    // The same code-lane rule a `yield` runs, before the opener check and the no-claim return below accept free prose.
    // A JSON `{"report": ...}` reply is judged on its report text only for a code lane whose report opens
    // `ALREADY-FIXED`; every other reply is judged on its raw text, as before this branch.
    let code_lane = code_shape::brief_is_code_lane(stopped.brief);
    let object = json_report(stopped.text, code_lane);
    let report = object
        .as_ref()
        .and_then(|object| object.get("report"))
        .and_then(|report| report.as_str())
        .filter(|report| code_lane && opens_already_fixed(report))
        .unwrap_or(stopped.text);
    if let Some(message) = code_lane_refusal(
        Some(stopped.brief),
        report,
        &stopped.git.cwd,
        &stopped.git.trunk,
        stopped.start_head,
    )
    .await
    {
        return Some(message);
    }
    // A seat that declares no openers is ungated, as its `yield` is.
    let openers = code_shape::report_openers(stopped.brief, stopped.openers);
    if !stopped.openers.is_empty()
        && let Some(message) = opener_refusal(Some(report), &openers, true, true, code_lane)
    {
        return Some(message);
    }
    if let Some(guard) = stopped.blocked
        && let Some(message) = blocked_refusal(guard, report, stopped.brief).await
    {
        return Some(message);
    }
    let sha = landing_claim(report, stopped.can_write)?;
    let (counts, named_ref) = (stopped.counts, stopped.named_ref.to_owned());
    let (git, written) = (stopped.git.clone(), stopped.written.to_vec());
    let claim = YieldClaim::Landing { sha };
    // Off the async thread: the check runs git subprocesses, as `execute` does it.
    let Ok(verdict) = tokio::task::spawn_blocking(move || {
        check_claim_with_paths(&claim, counts, &named_ref, &git, &written)
    })
    .await
    else {
        return Some("the READY claim could not be checked: the git check did not run".to_owned());
    };
    // A check that cannot run or cannot adjudicate refuses the text rather than keeping it.
    match verdict {
        ClaimVerdict::Refuse { reason, .. } => Some(format!("the READY claim was refused: {reason}")),
        ClaimVerdict::NotAdjudicated { reason, .. } => {
            Some(format!("the READY claim could not be adjudicated: {reason:?}"))
        }
        ClaimVerdict::Accept => None,
    }
}

/// Whether a report's first line opens `ALREADY-FIXED` in any letter case, the first-line rule `code_lane_refusal` applies.
fn opens_already_fixed(report: &str) -> bool {
    parse_ready_line(report.lines().next().unwrap_or_default())
        .is_some_and(|(word, _)| word.eq_ignore_ascii_case("ALREADY-FIXED"))
}
