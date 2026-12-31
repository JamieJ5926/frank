use std::path::Path;

use frank_archive::session_archive::head_sha_of;
use frank_lanes::children::{ChildId, ChildRow};

use super::brief_check::{CommitCache, models_match};

/// Whether `model` is a `task.cheapReviewers` id exactly, or that entry minus its first path segment.
pub(super) fn model_is_cheap(model: &str, cheap_reviewers: &[String]) -> bool {
    !model.is_empty()
        && cheap_reviewers.iter().any(|cheap| {
            !cheap.is_empty()
                && (model == cheap
                    || cheap.split_once('/').is_some_and(|(_first, rest)| model == rest))
        })
}

/// Whether a lane label marks a cheap review, the same test `tools/review-ready.py` applies to
/// `lane_runs.label`: case-insensitively starting with `cheap-review` or `cheapreview`. Only a
/// label the caller explicitly named counts: a label derived from a goal that starts `cheap
/// review…` is nobody's cheap-review marking, so a derived label never fires here.
fn is_cheap_label(row: &ChildRow) -> bool {
    row.label_explicit && is_cheap_text(&row.label)
}

fn is_cheap_text(label: &str) -> bool {
    let text = label.trim().to_ascii_lowercase();
    text.starts_with("cheap-review") || text.starts_with("cheapreview")
}

/// Refuses a reviewer or verifier brief whose head already has a verdict from `owner` (PASS or FAIL always; BLOCKED
/// unless the brief names that child), or a PASS or FAIL of `seat` on it from any launcher with the same model, or a
/// same-model child of `seat` still running on it from any launcher.
/// Heads match by commit in `dir` (`same_commit`). A child that did not complete gave no verdict. A cheap verdict
/// (`task.cheapReviewers`, or an explicit `cheap-review` label) never refuses: it is triage.
pub(super) fn head_problems(
    seat: &str,
    brief: &str,
    verifier: bool,
    model: Option<&str>,
    owner: Option<&ChildId>,
    rows: &[ChildRow],
    dir: &Path,
    cheap_reviewers: &[String],
) -> Vec<String> {
    let Some(head) = head_sha_of(brief).ok().flatten() else {
        return vec![format!(
            "a {seat} brief must name the head it reviews: write `the head` followed by the sha (`the head 0123abcd...`), because the review gate binds a verdict to the exact head"
        )];
    };
    // The running check counts a reviewer from any launcher (any parent, or none); the settled
    // verdict below stays owner-bound. A cheap reviewer never refuses either way.
    let mut commits = CommitCache::new(dir);
    let mut running_shas: Vec<&str> = vec![head.as_str()];
    running_shas.extend(
        rows.iter()
            .filter(|row| row.seat == seat && row.phase.result().is_none())
            .map(|row| row.head.as_str())
            .filter(|sha| !sha.is_empty()),
    );
    commits.prefetch(running_shas);
    let running = rows.iter().find(|row| {
        row.seat == seat
            && row.phase.result().is_none()
            && !is_cheap_label(row)
            && !model_is_cheap(&row.model, cheap_reviewers)
            && !row.head.is_empty()
            && models_match(model, &row.model)
            && commits.same_commit(&row.head, &head)
    });
    let mut verdicts = super::panel_bind::head_verdicts(seat, &head, verifier, owner, rows, &mut commits);
    verdicts.retain(|(row, _)| {
        !is_cheap_label(row) && !model_is_cheap(&row.model, cheap_reviewers)
    });
    // A PASS or FAIL from any launcher on this head and model refuses too; the cheap exclusions apply to it as well.
    let mut any_owner = super::panel_bind::any_owner_pass_fail(seat, &head, verifier, model, rows, &mut commits);
    any_owner.retain(|(row, _)| {
        !is_cheap_label(row) && !model_is_cheap(&row.model, cheap_reviewers)
    });
    // a PASS or FAIL refuses whatever the brief names; a BLOCKED one refuses only when the brief does not name it.
    // A settled PASS/FAIL wins over a running refusal, which wins over a BLOCKED one and refuses even when
    // the brief names the running child.
    let refusing = any_owner
        .iter()
        .chain(verdicts.iter())
        .find(|(_, word)| word.as_str() != "BLOCKED");
    if refusing.is_none()
        && let Some(row) = running
    {
        let name = row.lane.as_deref().unwrap_or(row.id.as_str());
        return vec![format!(
            "this head already has a {seat} still running on {name} ({}): verdict in progress; do not launch a second {seat} on the same head with the same model; a different model on this head, or the same model on a different head, is a new review",
            row.model
        )];
    }
    let refusing = refusing.or_else(|| verdicts.iter().find(|(row, _)| !names_child(brief, row)));
    let Some((row, word)) = refusing else {
        return Vec::new();
    };
    let name = row.lane.as_deref().unwrap_or(row.id.as_str());
    vec![format!(
        "this head already has a verdict from {name} ({word}): use it instead of launching a second {seat} on the same head; a different head is a new review, and a child that ended without a verdict is not counted"
    )]
}

/// Whether `brief` names `child` by its lane or its id.
fn names_child(brief: &str, child: &ChildRow) -> bool {
    child
        .lane
        .as_deref()
        .is_some_and(|lane| mentions(brief, lane))
        || mentions(brief, child.id.as_str())
}

/// Whether `brief` names `name` as a whole token. A letter, digit, `-` or `.` directly before the name, or a
/// letter, digit or `-` directly after it, makes the token longer, so `lane-12` does not name `lane-example` and
/// `Frank unit.Review` does not name `Frank unit.Review.Probe`. A dot after the name is part of the token only when a letter,
/// digit or `-` follows it, so `lane-12.` at the end of a sentence still names `lane-12`.
fn mentions(brief: &str, name: &str) -> bool {
    let continues = |c: char| c.is_alphanumeric() || c == '-';
    brief.match_indices(name).any(|(at, _)| {
        let before = brief[..at].chars().next_back();
        let mut after = brief[at + name.len()..].chars();
        let after_continues = match after.next() {
            Some('.') => after.next().is_some_and(continues),
            Some(c) => continues(c),
            None => false,
        };
        !before.is_some_and(|c| continues(c) || c == '.') && !after_continues
    })
}
