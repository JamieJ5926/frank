//! The code-lane yield rule: a lane whose brief carries the line `deliverable: code` may end its
//! yield only on `READY <sha>`, `BLOCKED <reason>`, `ALREADY-FIXED <sha>` whose commit is
//! already an ancestor of the trunk, or `ROUTINE <reason>` for a job that needed no commit (HEAD
//! equal to the lane's start head or already in trunk, worktree clean). Before this module, `prepare_data`'s `None` arm in
//! `crates/frank-tools-lanes/src/tools/yield_tool.rs` accepted any report that made no landing
//! claim, so a code lane could settle completed on free prose that named neither a landing nor a
//! valid blocker.

use std::path::Path;

use frank_archive::claim_check::{opener_word, parse_ready_line};
use frank_proc::silence_limit::run_bounded;

use super::blocked::{brief_is_shared_checkout, contained_in_trunk};
use super::{GIT, GIT_DEADLINE};

/// The opener a code lane may also end on: its sha is checked against the trunk, so the opener gate
/// lets it past the configured openers for a code lane only.
const ALREADY_FIXED: &str = "ALREADY-FIXED";

/// Whether the lane's brief names the `code` deliverable: a line whose trimmed text is exactly
/// `deliverable: code`, the line `spawn_facts::brief_lines` appends to a spawned item's goal.
pub(super) fn brief_is_code_lane(brief: &str) -> bool {
    brief.lines().any(|line| line.trim() == "deliverable: code")
}

/// Whether the lane's brief names the `research` deliverable, the one a read-only seat gets: a line whose
/// trimmed text is exactly `deliverable: research`. Such a lane ships no commit, so nothing it dropped hides unshipped code.
pub fn brief_is_research_lane(brief: &str) -> bool {
    brief.lines().any(|line| line.trim() == "deliverable: research")
}

/// Whether `word` matches the configured `opener`: equal words, or, for a code lane (`code_lane`),
/// `ALREADY-FIXED` in any letter case, which the code-lane check then validates. A non-code lane
/// matches `ALREADY-FIXED` only as written, even when it configured the opener.
pub(super) fn opener_matches(word: &str, opener: &str, code_lane: bool) -> bool {
    let opener = opener_word(opener);
    opener == word
        || (code_lane
            && word.eq_ignore_ascii_case(ALREADY_FIXED)
            && opener.eq_ignore_ascii_case(ALREADY_FIXED))
}

/// The openers a report is gated on and named in a refusal: the configured list, plus
/// `ALREADY-FIXED` for a code lane when the list lacks it. A non-code lane keeps the configured list.
pub(super) fn report_openers(brief: &str, openers: &[String]) -> Vec<String> {
    let mut list = openers.to_vec();
    if brief_is_code_lane(brief)
        && !list
            .iter()
            .any(|open| opener_word(open).eq_ignore_ascii_case(ALREADY_FIXED))
    {
        list.push(ALREADY_FIXED.to_owned());
    }
    list
}

/// What a code lane's report opens with, read from its first line by the same grammar as the
/// opener gate and the landing claim.
enum CodeShape {
    /// The report opens `READY` or `BLOCKED`, which the yield tool already checks or routes.
    BlockedOrReady,
    /// The report opens `ALREADY-FIXED` with the token that follows, or an empty token.
    AlreadyFixed(String),
    /// The report opens `ROUTINE`; `reasoned` says a token follows it.
    Routine { reasoned: bool },
    /// Any other first line: a report a code lane may not end on.
    Other,
}

fn code_report_shape(report: &str) -> CodeShape {
    let line = report.lines().next().unwrap_or_default();
    let Some((word, token)) = parse_ready_line(line) else {
        return CodeShape::Other;
    };
    if word == "BLOCKED" || word.eq_ignore_ascii_case("ready") {
        CodeShape::BlockedOrReady
    } else if word.eq_ignore_ascii_case(ALREADY_FIXED) {
        CodeShape::AlreadyFixed(token.unwrap_or_default())
    } else if word == "ROUTINE" {
        CodeShape::Routine {
            reasoned: token.is_some(),
        }
    } else {
        CodeShape::Other
    }
}

/// Whether the report's first line opens none of the openers a code lane may end on.
pub(super) fn opens_no_code_opener(report: &str) -> bool {
    matches!(code_report_shape(report), CodeShape::Other)
}

/// Whether `sha` names a commit already an ancestor of `trunk`. A blank sha, a token that is not
/// hex within git's 4..=40 range, and a commit outside trunk's history all answer false. The git
/// subprocess runs on a blocking thread, as every other git call here does, so a code lane's
/// `ALREADY-FIXED` report does not stop the daemon's runtime thread.
async fn already_fixed_in_trunk(cwd: &Path, sha: &str, trunk: &str) -> bool {
    let sha = sha.trim();
    if !(4..=40).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let (cwd, sha, trunk) = (cwd.to_path_buf(), sha.to_owned(), trunk.to_owned());
    tokio::task::spawn_blocking(move || contained_in_trunk(&cwd, &sha, &trunk))
        .await
        .unwrap_or(false)
}

/// Whether HEAD of the worktree at `cwd` is exactly `start`, the commit the lane's worktree was
/// allocated at. A git call that fails or runs past `GIT_DEADLINE` answers false.
fn head_is(cwd: &Path, start: &str) -> bool {
    run_bounded(
        std::process::Command::new(GIT)
            .args(["--no-optional-locks", "-C"])
            .arg(cwd)
            .args(["rev-parse", "--verify", "--quiet", "HEAD"]),
        GIT_DEADLINE,
    )
    .is_ok_and(|out| out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == start)
}

/// Why a reasoned `ROUTINE` may not end a code lane, or `None` when the lane left nothing behind:
/// HEAD is the lane's `start_head` (no commit of its own on the commit it started at) or an ancestor
/// of `trunk`, and the worktree is clean. A shared checkout is told not to commit, and its HEAD and
/// edits are its parent's, so neither test applies there. A git status that fails does not count as clean.
/// Git runs on a blocking thread, as in `already_fixed_in_trunk`.
async fn routine_refusal(
    cwd: &Path,
    trunk: &str,
    start_head: Option<&str>,
    shared_checkout: bool,
) -> Option<&'static str> {
    if shared_checkout {
        return None;
    }
    let (cwd, trunk) = (cwd.to_path_buf(), trunk.to_owned());
    let start_head = start_head.filter(|start| !start.trim().is_empty()).map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let at_start = start_head.as_deref().is_some_and(|start| head_is(&cwd, start));
        if !at_start && !contained_in_trunk(&cwd, "HEAD", &trunk) {
            Some("ROUTINE needs HEAD at the lane's start commit or in the trunk, and HEAD is neither")
        } else if !worktree_is_clean(&cwd) {
            Some("ROUTINE needs a clean worktree, and it has uncommitted edits or untracked files")
        } else {
            None
        }
    })
    .await
    .unwrap_or(Some(
        "ROUTINE could not be checked: the git check did not run",
    ))
}

/// Whether `git status` in `cwd` succeeds within `GIT_DEADLINE` and lists nothing, untracked files included.
fn worktree_is_clean(cwd: &Path) -> bool {
    run_bounded(
        std::process::Command::new(GIT)
            .args(["--no-optional-locks", "-C"])
            .arg(cwd)
            .args(["status", "--porcelain", "--untracked-files=normal"]),
        GIT_DEADLINE,
    )
    .is_ok_and(|out| out.status.success() && out.stdout.is_empty())
}

/// The refusal a code lane's yield draws, or `None` when the lane may end on `report`: its brief
/// is not a code lane, or the report opens `READY`, `BLOCKED`, `ALREADY-FIXED <sha>` with a
/// commit already in trunk, or `ROUTINE <reason>` with HEAD at `start_head` or in trunk and a clean
/// worktree. Only an `ALREADY-FIXED` report with a hex sha and a reasoned `ROUTINE` run git.
pub(super) async fn code_lane_refusal(
    brief: Option<&str>,
    report: &str,
    cwd: &Path,
    trunk: &str,
    start_head: Option<&str>,
) -> Option<String> {
    if !brief.is_some_and(brief_is_code_lane) {
        return None;
    }
    let why = match code_report_shape(report) {
        CodeShape::BlockedOrReady => return None,
        CodeShape::AlreadyFixed(sha) => {
            if already_fixed_in_trunk(cwd, &sha, trunk).await {
                return None;
            }
            if sha.trim().is_empty() {
                "ALREADY-FIXED names no commit".to_owned()
            } else {
                format!("ALREADY-FIXED {sha} names no commit that is an ancestor of the trunk")
            }
        }
        CodeShape::Routine { reasoned: false } => "ROUTINE names no reason".to_owned(),
        CodeShape::Routine { reasoned: true } => {
            routine_refusal(cwd, trunk, start_head, brief_is_shared_checkout(brief))
                .await?
                .to_owned()
        }
        CodeShape::Other => "the first line opens none of the accepted openers".to_owned(),
    };
    Some(format!(
        "yield rejected the result: this is a code lane (its brief carries `deliverable: code`), \
         so {why}. Finish the work or name a valid blocker: open the report's first line with \
         `READY <sha>`, `BLOCKED <reason>`, `ALREADY-FIXED <sha>` whose commit is an ancestor \
         of the trunk, or `ROUTINE <reason>` for a job that needed no commit (HEAD at the lane's \
         start commit or already in trunk, worktree clean). The turn continues: call yield again with one of those."
    ))
}
