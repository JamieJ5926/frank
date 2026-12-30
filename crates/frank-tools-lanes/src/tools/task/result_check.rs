//! The second look at a finished job. A verifier lane tries the result and settles a verdict, which
//! the chat reads in `frank-runtime`'s `runtime::result_check`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use frank_lanes::children::{LaneReport, LaneSpawn, SpawnBudget};
use frank_session::session::lane_report::{
    VerifierSignals, verdict_of_verifier_signals, verdict_word, verifier_verdict_word,
};
use frank_settings::lanes::LanesSettings;
use frank_settings::task::TaskSettings;
use frank_settings::tools::ToolsSettings;
use frank_types::{ApprovalMode, JsonObject, LaneState};
use serde_json::Value;
use std::path::Path;
use tokio_util::sync::CancellationToken;

use super::agents;
use super::brief_check::{self, Scope};
use super::cancel::{self, Followed};
use super::params::{TaskItem, agent_of};
use super::subagents::Subagents;

/// The custom type of the message that sends failed work back to the model.
pub const RESULT_CHECK_TYPE: &str = "result-check";

/// The custom type of the last line the person reads after a check.
pub const RESULT_CHECK_VERDICT_TYPE: &str = "result-check-verdict";

/// What the second look settled. `Passed` and `Failed` carry the verifier's report with its machine
/// lines cut.
#[derive(Debug, PartialEq, Eq)]
pub enum ResultCheck {
    Passed(String),
    Failed(String),
    NotChecked(String),
    Cancelled,
}

/// Counts the checks this process starts, so two checks never share an agent id.
static CHECKS: AtomicU64 = AtomicU64::new(0);

impl Subagents {
    /// Whether the `task` call with `arguments` starts a child that may write. An item whose seat is
    /// a writer under `brief_check::seat_scope` counts, and so does one whose seat is not found. A
    /// call whose seats cannot be read counts too, so the result is checked.
    pub fn task_writes(&self, arguments: &JsonObject) -> bool {
        let Some(items) = arguments.get("tasks").and_then(Value::as_array) else {
            return false;
        };
        let host = self.source.current();
        let settings = host.settings();
        let Ok(defaults) = host.resolve_tool_names(&settings.default_tools) else {
            return true;
        };
        let reader_roles = &settings.get::<ToolsSettings>().reader_roles;
        let ceiling = self.ceiling();
        items.iter().any(|item| {
            let Ok(item) = serde_json::from_value::<TaskItem>(item.clone()) else {
                return true;
            };
            let agent = agent_of(&item);
            let seat = host.seats().seats.iter().find(|seat| seat.name == agent);
            brief_check::seat_scope(host.catalog(), seat, &defaults, reader_roles, ceiling.as_deref())
                == Scope::Writer
        })
    }

    /// Starts the verifier lane on `brief` in `cwd`, its own copy of the project, and waits for its
    /// verdict. `boxed` is whether the OS box can confine the lane here: a boxed lane runs with no approval
    /// question (`yolo`) and carries `result_check`, so the runtime confines it; an unboxed one asks as any lane does.
    /// The lane's agent id keeps the daemon from mailing its report to the chat, and the lane is not allocated in the child
    /// registry, so the chat does not deliver it as a child result. Its calls are journaled to this
    /// chat's session, so their tokens count in the chat's totals. The `Subagents` is the one
    /// `Chat::new_subagents` builds over the chat's own registries, lane slot and journal, so the
    /// lane runs on the chat's daemon connection and writes to the chat's session.
    pub async fn check_result(&self, brief: &str, cwd: &Path, boxed: bool, cancel: &CancellationToken) -> ResultCheck {
        let Some(spawner) = self.lane_spawner() else {
            return ResultCheck::NotChecked(
                "Frank could not start a second agent in this mode".to_owned(),
            );
        };
        let host = self.source.current();
        let settings = host.settings();
        let verifier = settings.get::<LanesSettings>().verifier_seat.clone();
        let Some(seat) = host.seats().seats.iter().find(|seat| seat.name == verifier) else {
            return ResultCheck::NotChecked(format!("there is no agent type named {verifier} to check with"));
        };
        let id = format!(
            "ResultCheck-{}-{}",
            agents::now_ms(),
            CHECKS.fetch_add(1, Ordering::Relaxed)
        );
        let journal = self.journal.borrow().clone();
        let root = journal.as_ref().map(|session| session.borrow().header().id.clone());
        let spawned = spawner.spawn(LaneSpawn {
            task: brief.to_owned(),
            verbatim: true,
            delegation: Some(self.delegation()),
            gate_handoff: self.child_gate_handoff(),
            result_check: boxed,
            approval_target: self.approval_target(),
            role: Some(seat.name.clone()),
            parent: None,
            label: id.clone(),
            report_to: None,
            trust: None,
            queued_at_ms: i64::try_from(frank_types::now_ms()).ok(),
            model: None,
            model_grants: BTreeMap::new(),
            role_routes: BTreeMap::new(),
            chain: Vec::new(),
            thinking: None,
            approval_mode: boxed.then_some(ApprovalMode::Yolo),
            priority: None,
            write: false,
            isolated: false,
            shared: true,
            cwd: Some(cwd.to_path_buf()),
            hub_cwd: Some(cwd.to_path_buf()),
            agent: Some(id.clone()),
            concurrency: root
                .clone()
                .map(|root| (root, settings.get::<TaskSettings>().max_concurrency)),
            transcripts: self.children_dir(),
            resume: None,
            board: self.board.borrow().as_ref().map(|mount| mount.parent.clone()),
            profile: host.profile_override().map(str::to_owned),
            machine: None,
            context: None,
            delegable: None,
            width: None,
            width_cap: None,
            reviewers: None,
            tools: self.ceiling().map(|names| {
                names
                    .into_iter()
                    .map(|name| name.as_str().to_owned())
                    .collect()
            }),
            budget: SpawnBudget::default(),
            review_head: None,
            revive: None,
        });
        let lane = match spawned {
            Ok(spawned) => spawned.lane,
            Err(error) => {
                return ResultCheck::NotChecked(format!("the second agent could not start: {}", error.message()));
            }
        };
        match cancel::follow(&*spawner, &lane, root.as_deref(), cancel).await {
            Followed::Cancelled(_) => ResultCheck::Cancelled,
            Followed::Report(report) => match *report {
                Err(error) => ResultCheck::NotChecked(error),
                Ok(report) => {
                    if let (Some(journal), Some(root)) = (journal, root.as_deref())
                        && let Err(error) = journal_calls(&journal, root, &id, &report)
                    {
                        return ResultCheck::NotChecked(format!(
                            "the check ran but its calls were not saved: {error:#}"
                        ));
                    }
                    settle(&report)
                }
            },
        }
    }
}

/// Appends the calls of the check lane to the chat's journal, each under the lane's name as a
/// `task` child's calls are (`run_child`).
fn journal_calls(
    journal: &std::cell::RefCell<frank_session::session::SessionManager>,
    root: &str,
    id: &str,
    report: &LaneReport,
) -> anyhow::Result<()> {
    for mut call in report.calls.iter().cloned() {
        let lane = format!("{root}#{id}");
        call.lane = Some(match call.lane.take() {
            Some(below) => format!("{lane}.{below}"),
            None => lane,
        });
        journal.borrow_mut().append_call(&call)?;
    }
    Ok(())
}

/// The verdict of a settled check lane. Only a completed lane has one; a lane that failed, ran out of
/// budget or did not finish says why.
fn settle(report: &LaneReport) -> ResultCheck {
    match report.state {
        LaneState::Completed => {}
        LaneState::Cancelled => return ResultCheck::Cancelled,
        LaneState::Failed => {
            return ResultCheck::NotChecked(
                report
                    .error
                    .clone()
                    .filter(|error| !error.trim().is_empty())
                    .unwrap_or_else(|| "the second agent stopped with an error".to_owned()),
            );
        }
        LaneState::Budget => {
            return ResultCheck::NotChecked(
                report
                    .error
                    .clone()
                    .filter(|error| !error.trim().is_empty())
                    .unwrap_or_else(|| "the second agent ran out of its budget".to_owned()),
            );
        }
        _ => return ResultCheck::NotChecked("the second agent did not finish".to_owned()),
    }
    let full = super::result::completed_text(report);
    let word = verdict_of(report, &full);
    let text = for_people(&full);
    if text.is_empty() {
        return ResultCheck::NotChecked("the second agent gave no answer".to_owned());
    }
    match word.as_deref() {
        Some("PASS") => ResultCheck::Passed(text),
        Some("FAIL") => ResultCheck::Failed(text),
        Some("BLOCKED") => ResultCheck::NotChecked(text),
        _ => ResultCheck::NotChecked("the second agent gave no answer".to_owned()),
    }
}

/// The verdict word of a check lane: its transcript's word, else the word of its yield's `status` and
/// the `VERDICT` line of `text`, its full report, read with the verifier verdict rules.
fn verdict_of(report: &LaneReport, text: &str) -> Option<String> {
    report
        .transcript
        .as_deref()
        .and_then(verifier_verdict_word)
        .or_else(|| {
            let status = report
                .data
                .as_ref()
                .and_then(|data| data.get("status"))
                .and_then(Value::as_str)
                .map(|status| status.trim().to_uppercase());
            let report_word = verdict_word(text);
            verdict_of_verifier_signals(&VerifierSignals {
                status_present: status.is_some(),
                status_pass: status.as_deref() == Some("PASS"),
                status_fail: status.as_deref() == Some("FAIL"),
                status_blocked: status.as_deref() == Some("BLOCKED"),
                report_fail: report_word.as_deref() == Some("FAIL"),
                report_blocked: report_word.as_deref() == Some("BLOCKED"),
                ..VerifierSignals::default()
            })
            .map(str::to_owned)
        })
}

/// The report as the person reads it: the last `VERDICT` line, every `CHECKLIST` line and the seat
/// canary line are for machines and are cut, and so is a verdict word that opens the text (see
/// `cut_verdict_word`).
fn for_people(report: &str) -> String {
    let lines: Vec<&str> = report.lines().collect();
    let last_verdict = lines
        .iter()
        .rposition(|line| line.trim_start().starts_with("VERDICT"));
    let kept = lines
        .iter()
        .enumerate()
        .filter(|(index, line)| {
            let line = line.trim();
            Some(*index) != last_verdict && !line.starts_with("CHECKLIST") && !is_canary(line)
        })
        .map(|(_, line)| *line)
        .collect::<Vec<_>>()
        .join("\n");
    cut_verdict_word(kept.trim()).trim().to_owned()
}

/// Cuts a verdict word that opens `text`, `PASS`, `FAIL` or `BLOCKED` when a colon or a full stop
/// follows it, with the white space after the mark.
fn cut_verdict_word(text: &str) -> &str {
    for word in ["PASS", "FAIL", "BLOCKED"] {
        if let Some(rest) = text.strip_prefix(word)
            && let Some(rest) = rest.strip_prefix([':', '.'])
        {
            return rest.trim_start();
        }
    }
    text
}

/// Whether `line` is a seat canary: `SEAT-` then an upper-case name.
fn is_canary(line: &str) -> bool {
    line.strip_prefix("SEAT-").is_some_and(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
    })
}
