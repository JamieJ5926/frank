//! The `BLOCKED` guard of `yield`: the cases that hand a child's `BLOCKED` yield back, and the journal read
//! that counts how often each case has already been refused.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use frank_archive::claim_check::{landing_sha, parse_ready_line};
use frank_config::text::{YieldText, fill};
use frank_lanes::children::ChildRegistry;
use frank_proc::silence_limit::run_bounded;
use frank_session::session::store::{Kind, Role};
use frank_session::session::{SessionEntry, SessionManager};
use frank_settings::Settings;
use frank_tool_trait::types::AgentToolResult;
use frank_types::{JsonObject, Message, ToolResultMessage, UserContent};
use serde_json::Value;

use super::results::{bump, error_result, resolved_report};
use super::{
    CASE_GIT_UNREAD, CASE_NO_MESSAGE, CASE_REVIEW_FAIL, CASE_RUNNING, CASE_UNREVIEWED, GIT, GIT_DEADLINE,
};

/// The report's opening line: the first non-blank line, after one leading `Playbook:` line. Only the
/// opening is read, so a `BLOCKED` line quoted deeper in a report (a child's report, a refusal text)
/// does not make the report a BLOCKED one.
pub fn opening_line(report: &str) -> Option<&str> {
    let mut lines = report.lines().filter(|line| !line.trim().is_empty());
    let first = lines.next()?;
    if first.trim_start().starts_with("Playbook:") {
        lines.next()
    } else {
        Some(first)
    }
}

/// Whether `report` opens `BLOCKED`: its opening line's first word is `BLOCKED`, after one leading
/// `Playbook:` line. Every `BLOCKED` report goes through `settle_blocked`'s owed cases.
pub(super) fn report_is_blocked(report: &str) -> bool {
    opening_line(report).is_some_and(|line| parse_ready_line(line).is_some_and(|(word, _)| word == "BLOCKED"))
}

/// Whether an accepted `yield`'s payload (its result's `details.data`) is a `BLOCKED` report. A payload with no
/// report is no `BLOCKED` one.
pub fn yield_is_blocked(data: &Value) -> bool {
    yield_report_text(data).as_deref().is_some_and(report_is_blocked)
}

/// The report an accepted `yield`'s payload (its result's `details.data`) carries. The payload is an object, or
/// the last reply's text when the call was bare; the report is read out of both as `prepare_data` reads it.
/// Roles whose contract puts the whole report in `details` (diagnose, planner, designer) carry no `report` key,
/// and [`resolved_report`] stops at verdict fields, so read that `details` string here too: the hand-in check
/// that calls this reads the report those seats actually wrote. `None` for a payload with no report.
pub fn yield_report_text(data: &Value) -> Option<String> {
    match data {
        // `true`, so an `ALREADY-FIXED` report in a JSON text is read out of it like the other openers.
        Value::String(text) => match json_report(text, true) {
            Some(object) => object.get("report").and_then(Value::as_str).map(str::to_owned),
            None => Some(text.clone()),
        },
        payload => resolved_report(payload).or_else(|| {
            payload
                .get("details")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned)
        }),
    }
}

/// The object a JSON-text yield carries, when its `report`'s first line opens with `READY`, `ROUTINE`
/// or `BLOCKED`. Any other text is no report here and stays the data string. (`results.rs`.)
pub(super) fn json_report(text: &str, code_lane: bool) -> Option<JsonObject> {
    let Value::Object(object) = serde_json::from_str::<Value>(text.trim()).ok()? else {
        return None;
    };
    let report = object.get("report").and_then(Value::as_str)?;
    let opens = opening_line(report).is_some_and(|line| {
        parse_ready_line(line).is_some_and(|(word, _)| {
            matches!(word.as_str(), "READY" | "ROUTINE" | "BLOCKED")
                || (code_lane && word.eq_ignore_ascii_case("ALREADY-FIXED"))
        })
    });
    opens.then_some(object)
}

/// The refusals of one case after which its next `BLOCKED` yield is accepted: the third `BLOCKED` of
/// that case goes through. Precedent: `NO_GATE_RUN_RETRIES` in `frank-archive/src/gate_record.rs`.
pub(super) const BLOCKED_REFUSALS: usize = 2;

/// What the refusal of a `BLOCKED` yield reads: the children, the journal, the settings and the repo.
pub struct BlockedGuard {
    pub(super) children: Arc<ChildRegistry>,
    pub(super) session: Rc<RefCell<SessionManager>>,
    pub(super) settings: Settings,
    pub(super) review_seat: String,
    pub(super) cwd: std::path::PathBuf,
    pub(super) trunk: String,
    /// The commit the lane's worktree started at, `None` for a shared checkout or a run that is not a lane.
    pub(super) start_head: Option<String>,
    /// Whether the lane may commit. A read-only lane cannot commit, so it made no commit of its own.
    pub(super) can_write: bool,
    /// Whether the seat has the `hub` tool and a mount, so a refusal can ask it to message.
    pub(super) can_message: bool,
    /// Whether the seat has the `task` tool, so a refusal can ask it to launch reviewers.
    pub(super) can_review: bool,
    /// The shipped yield text, for the `no-message` refusal.
    pub(super) yield_text: YieldText,
}

impl BlockedGuard {
    /// The guard a caller builds from its own facts: `build` makes the lane's `yield` one, and the daemon
    /// makes one for a lane that stopped on its text (`can_message` false there: a lane that stopped
    /// cannot message), so both ask `owed` the same question.
    pub fn for_lane(
        children: Arc<ChildRegistry>,
        session: Rc<RefCell<SessionManager>>,
        settings: Settings,
        review_seat: String,
        cwd: std::path::PathBuf,
        trunk: String,
        start_head: Option<String>,
        can_write: bool,
        can_review: bool,
        yield_text: YieldText,
    ) -> Self {
        Self {
            children,
            session,
            settings,
            review_seat,
            cwd,
            trunk,
            start_head,
            can_write,
            can_message: false,
            can_review,
            yield_text,
        }
    }

    /// The case this `BLOCKED` yield is refused for and its text, or `None` when nothing is owed. The cases
    /// are checked in order and the first that holds wins. `head` is the commit `read_head` read; with none
    /// there is nothing to review.
    pub(super) async fn owed(
        &self,
        brief: &str,
        sent_hub: bool,
        head: Option<String>,
    ) -> Option<(&'static str, String)> {
        if self.children.running_count() > 0 {
            return Some((CASE_RUNNING, self.running_children_text()));
        }
        if self.can_review
            && let Some(head) = head
            && let Some(owed) = self.owed_review(brief, head).await
        {
            return Some(owed);
        }
        if self.can_message && !sent_hub {
            return Some((CASE_NO_MESSAGE, no_message_text(&self.yield_text)));
        }
        None
    }

    /// The `running-children` refusal: the children still running, named by id, lane and seat from the
    /// registry snapshot, or by their count when a row names none of them. A `BLOCKED` yield is refused
    /// with this whenever a child runs.
    pub(super) fn running_children_text(&self) -> String {
        let rows: Vec<String> = self
            .children
            .snapshot()
            .iter()
            .filter(|row| row.phase.result().is_none())
            .map(|row| {
                let lane = row.lane.as_deref().unwrap_or("no lane yet");
                let seat = if row.seat.is_empty() {
                    "no seat"
                } else {
                    row.seat.as_str()
                };
                format!("{} (lane {lane}, seat {seat})", row.id.as_str())
            })
            .collect();
        let named = if rows.is_empty() {
            format!("{} child(ren) are still running", self.children.running_count())
        } else {
            format!("children still running: {}", rows.join(", "))
        };
        format!(
            "BLOCKED refused: {named}. Wait for them with the task tool's wait, then yield again. \
             A BLOCKED yield is refused while a child runs."
        )
    }

    /// The review and gate case of `owed`: a failing review with rounds left on `head`, or a gate-green `head`
    /// that no reviewer ran on. `None` when neither holds. The unreviewed case needs a lane that may commit, and a
    /// commit in `head`, outside trunk, that the lane's start commit does not hold: one this job made. A read-only
    /// lane cannot commit, so it owes no unreviewed review. A git that cannot say whether trunk holds `head` is a
    /// refusal of its own: a review may be owed that nobody could look up.
    async fn owed_review(&self, brief: &str, head: String) -> Option<(&'static str, String)> {
        use crate::tools::task::review_facts::{head_review, review_batches};
        if frank_loader::brief::says_no_review(brief) {
            return None;
        }
        let dir = crate::tools::task::agents::dir_of(&self.session.borrow())?;
        let (cwd, trunk, seat) = (self.cwd.clone(), self.trunk.clone(), self.review_seat.clone());
        let start = self.start_head.clone();
        let writer = self.can_write;
        let checked = tokio::task::spawn_blocking(move || {
            if trunk_holds(&cwd, &head, &trunk)? {
                return Ok(None);
            }
            let review = head_review(&dir, &cwd, &head, &seat, &trunk);
            let green = !review.reviewed
                && frank_archive::gate_record::held(&cwd, &head).is_ok()
                && writer
                && made_since(&cwd, &head, &trunk, start.as_deref())?;
            Ok(Some((review, green)))
        })
        .await
        .unwrap_or_else(|error| Err(format!("the check did not run: {error}")));
        let (review, gate_green) = match checked {
            Ok(Some(found)) => found,
            Ok(None) => return None,
            Err(why) => return Some(git_unread(&why)),
        };
        let rounds = frank_settings::priority::review_rounds(&self.settings, brief);
        if !review.failing.is_empty() && rounds > 0 {
            let batches = review_batches(&self.session.borrow(), &self.review_seat) + review.revived;
            if batches < usize::try_from(rounds).unwrap_or(usize::MAX) {
                return Some((
                    CASE_REVIEW_FAIL,
                    format!(
                        "BLOCKED refused: reviewer(s) {} returned FAIL on the head and review round \
                         {batches} of {rounds} is not spent. Fix each finding, gate, and launch the \
                         reviewers again on the new head.",
                        review.failing.join(", ")
                    ),
                ));
            }
        }
        (gate_green && !review.reviewed).then(|| {
            (
                CASE_UNREVIEWED,
                "BLOCKED refused: the branch has a gate-green head and no reviewer ran on it. \
                 Launch the reviewers and the verifier now."
                    .to_owned(),
            )
        })
    }
}

/// The `git-unread` refusal: git did not say which head this is, or whether trunk holds it. `why` names the
/// command and the folder.
pub(super) fn git_unread(why: &str) -> (&'static str, String) {
    (
        CASE_GIT_UNREAD,
        format!(
            "BLOCKED refused: git could not say whether this head still owes a review: {why}. \
             Find out why git does not answer there, then yield again."
        ),
    )
}

/// The `no-message` refusal text. It opens with the `take_named_default` rule so a unit that
/// stopped on a reversible choice learns to take its named default, record it on a `Decisions:`
/// line and finish; a real user-only choice still asks its parent or root with one hub message.
fn no_message_text(text: &YieldText) -> String {
    let rule = fill(
        &text.take_named_default,
        &[("userOnlyChoices", text.user_only_choices.as_str())],
    );
    fill(
        &text.no_message,
        &[
            ("takeNamedDefault", rule.as_str()),
            ("userOnlyChoices", text.user_only_choices.as_str()),
        ],
    )
}

/// Whether `brief` is the shared-checkout lane tree: its text tells the lane it edits its
/// parent's checkout directly, has no worktree and no branch, and must disclose each path the
/// work touches so the parent can commit them. A writer under that brief opens with `READY`
/// alone on purpose -- it has no branch to commit to -- so the READY-without-sha refusal below
/// must not fire on its compliant report. The two worktree trees name a branch and `READY <sha>`;
/// they never carry this text, and the brief arrives verbatim (recorded or seeded), so this is
/// the checkout signal the refusal reuses instead of new spawn wiring.
pub fn brief_is_shared_checkout(brief: Option<&str>) -> bool {
    brief.is_some_and(|text| text.contains("You edit your parent's checkout directly"))
}

/// The refusal a `READY`-without-sha yield from a run that may commit draws, or `None` when the report
/// makes no such claim: past `limit` consecutive failures the child stops, naming the count. `abort`
/// ends the child; `error_result` keeps the turn going.
pub(super) fn ready_without_sha<Abort: FnOnce(String) -> AgentToolResult>(
    report: Option<&str>,
    claimed: &Option<String>,
    fail: &std::cell::Cell<u32>,
    limit: u32,
    abort: Abort,
) -> Option<Result<(), AgentToolResult>> {
    let text = report?;
    if claimed.is_some() {
        return None;
    }
    let line = text.trim_start().lines().next().unwrap_or_default();
    let opens_ready = parse_ready_line(line).is_some_and(|(word, _)| word.eq_ignore_ascii_case("ready"))
        && landing_sha(line).is_none();
    if !opens_ready {
        return None;
    }
    let failures = bump(fail);
    if failures > limit {
        return Some(Err(abort(format!(
            "yield stopped this child: {failures} READY yield(s) in a row named no commit. \
             The parent gets a failure, not an accepted report.\n\
             The report the refused yield carried:\n{text}"
        ))));
    }
    Some(Err(error_result(
        "yield rejected the result: the first line names READY but no commit: a run that \
         may commit must open `READY <sha>` or yield a BLOCKED/ROUTINE report. The turn \
         continues: commit the work and call yield again with a real READY <sha> or a \
         BLOCKED/ROUTINE report."
            .to_owned(),
        false,
    )))
}

/// Whether a hub result placed a send. Named sends list under `queued` each recipient `Hub::deliver` appended
/// to; fan-out sends report a positive `queued` count. A parked or failed recipient is in `failed` alone,
/// and an op that sends nothing has no `queued` value.
pub(super) fn hub_delivered(result: &ToolResultMessage) -> bool {
    result.content.iter().any(|part| {
        let UserContent::Text(text) = part else {
            return false;
        };
        serde_json::from_str::<Value>(&text.text).is_ok_and(|value| {
            value.get("queued").is_some_and(|queued| {
                queued.as_array().is_some_and(|queued| !queued.is_empty())
                    || queued.as_u64().is_some_and(|queued| queued > 0)
            })
        })
    })
}

/// Whether `head` is an ancestor of `trunk`: a head already in trunk owes no review and no gate. A git that
/// cannot answer reads as no.
pub fn contained_in_trunk(cwd: &std::path::Path, head: &str, trunk: &str) -> bool {
    trunk_holds(cwd, head, trunk).unwrap_or(false)
}

/// `contained_in_trunk`, with a git that did not start or ran past `GIT_DEADLINE` as an error.
fn trunk_holds(cwd: &std::path::Path, head: &str, trunk: &str) -> Result<bool, String> {
    run_bounded(
        std::process::Command::new(GIT)
            .arg("-C")
            .arg(cwd)
            .args(["merge-base", "--is-ancestor", head, trunk]),
        GIT_DEADLINE,
    )
    .map(|out| out.status.success())
}

/// Whether `head` holds a commit outside `trunk` that `start` does not hold: a commit this lane made on its own
/// checkout. With no `start` (a shared checkout, whose start is not recorded) every such head counts. A git that
/// did not start, ran past `GIT_DEADLINE` or failed is an error.
fn made_since(cwd: &std::path::Path, head: &str, trunk: &str, start: Option<&str>) -> Result<bool, String> {
    let Some(start) = start else {
        return Ok(true);
    };
    let range = format!("{start}..{head}");
    let out = run_bounded(
        std::process::Command::new(GIT)
            .arg("-C")
            .arg(cwd)
            .args(["rev-list", "--count", range.as_str(), "--not", trunk]),
        GIT_DEADLINE,
    )?;
    if !out.status.success() {
        return Err(format!(
            "`git -C {} rev-list --count {range} --not {trunk}` failed: {}",
            cwd.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let count: u64 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .map_err(|error| format!("`git rev-list --count` printed no count: {error}"))?;
    Ok(count > 0)
}

/// What the journal holds since the lane's last accepted `yield`: whether it sent a hub message, and the case
/// of each refused `yield` since then. A `hub` result that placed a send counts as a sent message (`hub_delivered`),
/// and so does an `irc:relay` row; the hub result is the record of the send even when its journal relay failed
/// (`journalErrors`).
pub(super) struct SinceAccepted {
    pub(super) sent_hub: bool,
    pub(super) refused: Vec<String>,
}

/// Reads the lane's journal back from its newest entry to the last accepted `yield`, which ends the run.
pub(super) fn since_accepted(session: &SessionManager) -> anyhow::Result<SinceAccepted> {
    let entries = session.entries_of_kinds(true, |kind| {
        matches!(kind, Kind::Unknown | Kind::Message(Role::ToolResult))
    })?;
    let mut past = SinceAccepted {
        sent_hub: false,
        refused: Vec::new(),
    };
    for entry in entries.iter().rev() {
        match &**entry {
            SessionEntry::Unknown(entry)
                if entry.kind == "custom"
                    && entry.rest.get("customType").and_then(Value::as_str)
                        == Some(crate::msg::irc::CUSTOM_TYPE) =>
            {
                past.sent_hub = true;
            }
            SessionEntry::Message(entry) => match &entry.message {
                Message::ToolResult(result)
                    if result.tool_name == crate::tools::hub::NAME.as_str()
                        && !result.is_error
                        && hub_delivered(result) =>
                {
                    past.sent_hub = true;
                }
                Message::ToolResult(result) if result.tool_name == super::NAME.as_str() => {
                    if !result.is_error {
                        break;
                    }
                    if let Some(case) = result
                        .details
                        .as_ref()
                        .and_then(|details| details.get("yield"))
                        .and_then(|yielded| yielded.get("case"))
                        .and_then(Value::as_str)
                    {
                        past.refused.push(case.to_owned());
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    Ok(past)
}

