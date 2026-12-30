//! One lane's turn: `run`, the hold for its children, and `converse`.

use frank_types::{AssistantContent, UserMessage, UserMessageContent};

use super::*;
use super::git::resolves_to;
use crate::lanes::settle::{self, stop_lane_logged};
use crate::orch::MailOwed;
use crate::orch::report_line::ReportLine;
use frank_types::yield_report;
use frank_lanes::children::with_length_cut;
use frank_session::session::lane_report::{TODO_LEFT, todo_left, with_todo_left};

#[path = "turn_holding.rs"]
mod holding;
#[path = "turn_gate.rs"]
mod gate;

/// The wake line of a turn that only delivers child results while other children run. It asks for no
/// work, so a parent that ends the turn again draws no tool-use interrupt. Its opening is the one
/// `frank-decision` knows wake lines by (`HARNESS_OPENINGS`).
const RESULTS_WAKE: &str = "This lane runs again after its last run ended with children outstanding; the results of the finished children follow with this turn. Other children still run, and the lane runs again when they finish.";

/// Stops the lane's processes on a blocking thread, so the stop's sleeps stay off the executor.
/// The underlying `stop_lane_processes` sweep collects matched processes and their
/// `lane_descendants` (freezing them so none can fork), then sends SIGTERM/SIGCONT and SIGKILL
/// past the grace. Returns whether reap still needs to scan: the sweep stopped a process or failed.
pub(super) async fn sweep_lane(scope: String, lane: String, grace: Duration) -> bool {
    tokio::task::spawn_blocking(move || stop_lane_logged(&scope, &lane, grace))
        .await
        .unwrap_or(true)
}

/// The project `cwd` belongs to, when it lands here: its main checkout and that checkout's factory settings,
/// when the factory is on with a check command. The settings are read from the main checkout, never the
/// lane's worktree, so a lane cannot change the check that judges it. Blocking: the caller runs it off the
/// daemon's thread or where it already blocks.
pub(super) fn project_landing(cwd: &Path) -> anyhow::Result<Option<(PathBuf, frank_settings::factory::FactorySettings)>> {
    let checkout = frank_fs::git_worktree::linked_worktree(cwd).map_or_else(|| cwd.to_path_buf(), |linked| linked.main);
    let setup = Setup::read_in(checkout.clone(), None)?;
    for warning in &setup.loaded.warnings {
        eprintln!("frank-daemon: {warning}");
    }
    let factory = setup.loaded.settings.get::<frank_settings::factory::FactorySettings>();
    Ok(factory.lands_here().then(|| (checkout, factory.clone())))
}

/// The `frank land` a plain project's READY head lands by, when `project_landing` finds the project lands
/// here. `None` when the project does not land here, or its settings or the `frank` binary do not load.
async fn project_lander(cwd: &Path) -> Option<frank_settings::task::ProjectLander> {
    let cwd = cwd.to_path_buf();
    let found = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<frank_settings::task::ProjectLander>> {
        let Some((checkout, _)) = project_landing(&cwd)? else {
            return Ok(None);
        };
        Ok(Some(frank_settings::task::ProjectLander {
            frank: worker_process::frank_binary()?,
            checkout,
        }))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|found| found);
    match found {
        Ok(project) => project,
        Err(error) => {
            eprintln!("frank-daemon: the project's settings did not load, so its READY head cannot land by frank land: {error:#}");
            None
        }
    }
}

/// Whether the project `cwd` belongs to lands here onto a branch: its factory is on with a check command and
/// `factory.finish` is not `pullRequest`, so its work stays on this machine. Read from the main checkout, as
/// `project_lander` reads it. A settings file that does not load is logged and reads as not so: the lane branch
/// is pushed as usual.
async fn project_lands_on_branch(cwd: &Path) -> bool {
    let cwd = cwd.to_path_buf();
    let found = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
        Ok(project_landing(&cwd)?.is_some_and(|(_, factory)| factory.finish != "pullRequest"))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|found| found);
    match found {
        Ok(lands) => lands,
        Err(error) => {
            eprintln!("frank-daemon: the project's settings did not load, so its lane branch is pushed as usual: {error:#}");
            false
        }
    }
}

/// The directory a settle's READY sha is looked up in: `cwd`, or the main checkout when `cwd` is no
/// working checkout of the run's repo (`ProcessGitView::repo_dir`). Git runs off the daemon thread.
async fn claim_repo_dir(cwd: &Path, session: Option<&Path>) -> PathBuf {
    let dir = cwd.to_path_buf();
    let session = session.map(Path::to_path_buf);
    let joined = tokio::task::spawn_blocking(move || {
        let record = session.as_deref().and_then(frank_session::session::store::read_landed_base);
        frank_archive::claim_check::ProcessGitView::new(dir, record, String::new(), Vec::new(), None)
            .repo_dir()
            .to_path_buf()
    })
    .await;
    joined.unwrap_or_else(|_| cwd.to_path_buf())
}

/// The blocked and dropped todo items a hand-in leaves for its parent, one line each, or `None` when there are none.
/// A blocked item includes its reason when present; a dropped item may include its optional reason.
fn closed_todos_note(phases: &[frank_tool_api::todo::TodoPhase]) -> Option<String> {
    use frank_tool_api::todo::TodoStatus;
    let lines: Vec<String> = phases
        .iter()
        .flat_map(|phase| &phase.tasks)
        .filter_map(|task| match (&task.status, &task.blocker) {
            (TodoStatus::Blocked, Some(reason)) => Some(format!("- blocked: {}: {reason}", task.content)),
            (TodoStatus::Blocked, None) => Some(format!("- blocked: {}", task.content)),
            (TodoStatus::Abandoned, Some(reason)) => Some(format!("- dropped: {}: {reason}", task.content)),
            (TodoStatus::Abandoned, None) => Some(format!("- dropped: {}", task.content)),
            _ => None,
        })
        .collect();
    (!lines.is_empty()).then(|| format!("Todo items left unfinished:\n{}", lines.join("\n")))
}

/// The yield payload `data` as the parent of a lane whose output is `output` reads it. A yielded object reaches
/// the parent whole, with its findings. Its `report` takes the output when the two differ, as `flag_yield_data`
/// does, because the parent reads the report as the output. A yield that is not an object takes the output text
/// in its place.
pub(super) fn data_with_output(output: Option<&str>, data: &Option<serde_json::Value>) -> Option<serde_json::Value> {
    match (output, data) {
        (Some(text), Some(serde_json::Value::Object(map)))
            if yield_report(data).is_some_and(|report| report != text) =>
        {
            let mut map = map.clone();
            map.insert("report".to_owned(), serde_json::Value::String(text.to_owned()));
            Some(serde_json::Value::Object(map))
        }
        (Some(text), data)
            if !matches!(data, Some(serde_json::Value::Object(_)))
                && yield_report(data).as_deref() != Some(text) =>
        {
            Some(serde_json::Value::String(text.to_owned()))
        }
        _ => data.clone(),
    }
}

/// The words a seat's stopped text or `yield` report may open with: its `task.resultOpeners` entry.
/// A seat the table does not name gets the union of the entries it has; an empty table accepts nothing.
fn seat_openers(settings: &frank_settings::Settings, seat: &str) -> Vec<String> {
    let table = &settings.get::<TaskSettings>().result_openers;
    table.get(seat).cloned().unwrap_or_else(|| {
        let mut union: Vec<String> = table.values().flatten().cloned().collect();
        union.sort();
        union.dedup();
        union
    })
}

/// Whether a reply of the session other than `last` is longer than `STUB_GUARD_CHARS` and `opens` as
/// a report, so `last` may only point back at it. Also `true` when the session cannot be read.
fn earlier_report(session: Option<&Path>, last: &str, opens: impl Fn(&str) -> bool) -> bool {
    let Some(session) = session.and_then(|path| SessionManager::open_read_only(path).ok()) else {
        return true;
    };
    let mut skipped_last = false;
    for message in session.branch_messages_newest_first() {
        let Ok(message) = message else { return true };
        let Message::Assistant(reply) = message else {
            continue;
        };
        let text: String = reply
            .content
            .iter()
            .filter_map(|content| match content {
                AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect();
        if !skipped_last && text.trim() == last.trim() {
            skipped_last = true;
        } else if text.chars().count() > STUB_GUARD_CHARS && opens(&text) {
            return true;
        }
    }
    false
}

/// Stops a lane's processes when its run future drops before the settle disarms it, as the settle
/// itself never runs then.
struct SettleGuard {
    scope: String,
    lane: String,
    grace: Duration,
    done: bool,
}

impl SettleGuard {
    fn disarm(&mut self) {
        self.done = true;
    }
}

impl Drop for SettleGuard {
    fn drop(&mut self) {
        if !self.done {
            crate::lanes::settle::spawn_stop_lane(
                self.scope.clone(),
                self.lane.clone(),
                self.grace,
            );
        }
    }
}

/// Marks a lane's counts as sending while it lives, so a send that ends by any path clears the mark.
struct Sending<'a> {
    runtime: &'a LaneRuntime,
    lane: &'a str,
}

impl<'a> Sending<'a> {
    fn begin(runtime: &'a LaneRuntime, lane: &'a str) -> Self {
        if let Some(counts) = runtime.counts.borrow_mut().get_mut(lane) {
            counts.sending = true;
        }
        Self { runtime, lane }
    }
}

impl Drop for Sending<'_> {
    fn drop(&mut self) {
        // A failed borrow is skipped, so a panic unwind cannot abort.
        if let Ok(mut counts) = self.runtime.counts.try_borrow_mut()
            && let Some(counts) = counts.get_mut(self.lane)
        {
            counts.sending = false;
        }
    }
}

/// A held lane's report, sent when its hold ends without a wake. A wake run sends its own.
struct HeldReport {
    runtime: Rc<LaneRuntime>,
    lane: String,
    hold_id: u64,
    sender: tokio::sync::watch::Sender<Option<LaneReport>>,
    /// Taken to disarm.
    report: Option<LaneReport>,
}

impl Drop for HeldReport {
    fn drop(&mut self) {
        let Some(report) = self.report.take() else {
            return;
        };
        // A failed borrow is skipped, so a panic unwind cannot abort; dropping the sender then ends the waits.
        let Ok(live) = self.runtime.live.try_borrow() else {
            return;
        };
        // A wake or a successor hold on the same entry owns the report now. A new entry has its own
        // channel, so this one's waiters are still answered here.
        if live.get(&self.lane).is_some_and(|entry| {
            entry.report.same_channel(&self.sender)
                && entry.hold.as_ref().is_none_or(|hold| hold.id != self.hold_id)
        }) {
            return;
        }
        drop(live);
        self.sender.send_if_modified(|value| {
            if value.is_some() {
                return false;
            }
            *value = Some(report);
            true
        });
    }
}

impl LaneRuntime {
    pub(super) async fn run(self: Rc<Self>, job: Job) {
        let Job {
            lane,
            task,
            seat,
            queued_at_ms,
            model,
            mut chain,
            mut thinking,
            approval_mode,
            approval_target,
            cwd,
            workspace,
            lane_folder,
            cancel,
            shell,
            mail,
            concurrency,
            lane_index,
            transcripts,
            resume,
            rerun_waits,
            board_parent,
            profile,
            trust,
            context: job_context,
            tools,
            jobs_journal,
            delegation,
            budget,
            mut ready,
        } = job;
        let mut accum = Accum::default();
        let mut lane_chat = None;
        let mut leaf_before = None;
        let mut first_stop = None;
        // Set when the worker takes the lane, so a cancel that settles the row mid-turn still lets the
        // turn's facts be written (the row reads Cancelled by turn end, so `was_running` is false then).
        let mut claimed = false;
        let journal = jobs_journal.clone();
        let grace = Duration::from_millis(
            self.settings
                .get::<frank_settings::bash::BashSettings>()
                .kill_grace_ms,
        );
        // Armed before the first await, so a run dropped before its settle still stops the lane's processes.
        let mut settle_guard = SettleGuard {
            scope: self.lane_scope(),
            lane: lane.clone(),
            grace,
            done: false,
        };
        let result = async {
            let _permit = match concurrency {
                Some(slots) => match self.group_permit(&lane, slots, &cancel).await? {
                    Some(permit) => Some(permit),
                    None => return Ok(None),
                },
                None => None,
            };
            let mut model = model;
            self.take_move(&lane, &mut model, &mut chain, &mut thinking);
            let mut model = self
                .start_step(&lane, &seat, model, &mut chain, resume.is_some(), &cwd, profile.as_deref(), trust)
                .await;
            // Given back while the lane waits for children or jobs; the drop gives it back however
            // the run ends.
            let provider = self.provider_slot(&lane, model.as_deref());
            tokio::select! {
                () = provider.0.hold() => {}
                () = cancel.cancelled() => return Ok(None),
            }
            self.take_move(&lane, &mut model, &mut chain, &mut thinking);
            // The worker takes the lane here, so a lane a start or a revive left `starting` or `resuming`
            // reads `running` (`Orch::claim`). Any other answer means no worker can run the lane: it fails with
            // that answer, and a settle of a lane that already ended changes nothing.
            match self.orch.borrow_mut().claim(&lane) {
                crate::orch::registry::Claim::Granted => claimed = true,
                other => anyhow::bail!("lane {lane} cannot start a worker: {other:?}"),
            }
            // The lane's start commit: its worktree's, else the row's (the same source the settle push reads).
            let start_head = workspace
                .as_ref()
                .and_then(|workspace| workspace.start_sha())
                .map(str::to_owned)
                .or_else(|| self.orch.borrow().lane(&lane).and_then(|row| row.start_head.clone()));
            self.converse(&mut Converse {
                lane: &lane,
                start_head,
                task: &task,
                seat: &seat,
                model: model.as_deref(),
                provider_slot: Rc::clone(&provider.0),
                queued_at_ms,
                chain: &chain,
                thinking,
                approval_mode,
                approval_target,
                cwd: &cwd,
                transcripts: &transcripts,
                lane_folder,
                cancel: &cancel,
                accum: &mut accum,
                ready: &mut ready,
                chat: &mut lane_chat,
                leaf_before: &mut leaf_before,
                first_stop: &mut first_stop,
                shell,
                lane_index: lane_index.as_deref(),
                mount: mail.as_ref().map(|mail| msg::Mount { hub: Arc::clone(&mail.hub), agent: mail.agent.clone() }),
                resume: resume.as_deref(),
                rerun_waits,
                board_parent: &board_parent,
                profile: profile.as_deref(),
                trust,
                context: job_context.as_deref(),
                tools,
                jobs_journal,
                delegation,
                budget,
            }).await
        }.await;
        // The turn is over. Only a hold that can still be woken reads a steer or hub mail sent from here on, so
        // with none to come both are refused as for an ended lane, before the settle's awaits.
        let wakes = !cancel.is_cancelled()
            && result.is_ok()
            && accum.stop_error.is_none()
            && self.counts.borrow().get(&lane).is_none_or(|counts| counts.yield_abort.is_none())
            && (self.holding_children(&lane, &lane_chat) || self.mail_waiting(mail.as_ref()).await);
        if !wakes {
            self.refuse_steers(&lane, mail.as_ref().map(|mail| (&*mail.hub, mail.agent.as_str())));
        }
        let yield_offered = lane_chat
            .as_ref()
            .is_some_and(|chat| chat.tool_names().iter().any(|name| name == "yield"));
        // A yield the lane submitted is its result even when later work cleared it: restore it first.
        if let Some(counts) = self.counts.borrow_mut().get_mut(&lane) {
            counts.restore_submitted();
        }
        let yielded = self
            .counts
            .borrow()
            .get(&lane)
            .is_some_and(|counts| counts.data.is_some());
        // The todo reminder refused a hand-in and no `yield` was accepted after it.
        let refused = !yielded
            && self
                .counts
                .borrow()
                .get(&lane)
                .is_some_and(|counts| counts.refused.is_some());
        let session_path = lane_chat.as_ref().and_then(|chat| chat.session_file());
        // `earlier_left`: an earlier hand-in's `todo-left` lines still stand, as no `yield` was accepted after them.
        let (picked, earlier_left) = match session_path.clone() {
            Some(path) => tokio::task::spawn_blocking(move || {
                let session = SessionManager::open_read_only(&path).ok()?;
                let picked = frank_session::session::delivered_report_since(
                    &session,
                    leaf_before.as_deref(),
                )
                .ok()
                .flatten();
                let earlier_left = !yielded && todo_left(&session).is_ok_and(|lines| lines.is_some());
                Some((picked, earlier_left))
            })
            .await
            .ok()
            .flatten()
            .unwrap_or_default(),
            None => (None, false),
        };
        let already_delivered = self
            .counts
            .borrow()
            .get(&lane)
            .is_some_and(|counts| counts.settled_output.is_some());
        let resubmit_note = !already_delivered
            && picked.is_none()
            && accum
                .output
                .as_deref()
                .is_some_and(frank_session::session::is_resubmit_note);
        let todo_reminders = lane_chat
            .as_ref()
            .is_some_and(|chat| chat.todo_reminders_on());
        let open_todos = lane_chat.as_ref().map_or_else(Vec::new, |chat| chat.open_todos());
        // The report the run ends on: its accepted `yield`, or else its last text, judged as the hand-in it would be.
        let final_report = self
            .counts
            .borrow()
            .get(&lane)
            .and_then(|counts| counts.data.clone())
            .unwrap_or_else(|| serde_json::Value::from(accum.last_text.as_str()));
        // A `yield` an earlier run of the lane delivered, or one that owed nothing when it was made, stands
        // whatever the lane did after it.
        let stands = yielded
            && (already_delivered
                || self
                    .counts
                    .borrow()
                    .get(&lane)
                    .is_some_and(|counts| counts.hand_in_owes == Some(false)));
        // The error for what the job still owes its todo list with that report: `Ok` is that verdict, `Err` a lookup
        // that failed. Both fail the lane, but only the verdict is a missing hand-in.
        let owed = match &lane_chat {
            Some(chat) if !stands => chat
                .owed_todos(&final_report)
                .await
                .map_err(|error| format!("{error:#}"))
                .transpose(),
            _ => None,
        };
        // Read before the outcome: a todo stop is not failed while a child of its own still wakes the lane, whose
        // next settle judges it. A run further below may wake nothing, so it does not put the failure off.
        let wake_due = lane_chat
            .as_ref()
            .is_some_and(|chat| chat.running_children() > 0 || chat.pending_completions() > 0);
        let holding_now = self.holding_children(&lane, &lane_chat);
        // The text a stop without yield is accepted as the report, captured when the arm is chosen so
        // the output below reads the message that passed the check, not a different picked one. It
        // must pass every check a `yield` of it would, so a refusal leaves the lane ended without yield.
        // A text accepted at the first stop already passed them.
        let accepted_text = if owed.is_some() {
            None
        } else if first_stop.is_some() {
            first_stop
        } else if refused && frank_session::session::ends_with_verdict(&accum.last_text) {
            // The verdict arm below takes this text, and `picked` may still be the refused hand-in's.
            Some(accum.last_text.clone())
        } else if yield_offered && !yielded && !holding_now {
            match self
                .stopped_text(
                    &lane,
                    session_path.as_deref(),
                    &accum.last_text,
                    &cwd,
                    profile.as_deref(),
                    trust,
                    &task,
                    lane_chat
                        .as_ref()
                        .is_some_and(|chat| {
                            chat.tool_names()
                                .iter()
                                .any(|name| name == frank_tools_lanes::tools::task::NAME.as_str())
                        }),
                )
                .await
            {
                Ok(text) => Some(text),
                Err(reason) => {
                    eprintln!("frank-daemon: lane {lane} text not kept as its result: {reason}");
                    None
                }
            }
        } else {
            None
        };
        // A refused hand-in with no accepted text after it is no finished run: its payload is the report. An accepted
        // text takes its place, as an accepted `yield` does, so a wake run does not read it again.
        let refused_end = refused && accepted_text.is_none();
        if refused
            && !refused_end
            && let Some(counts) = self.counts.borrow_mut().get_mut(&lane)
        {
            counts.refused = None;
        }
        let mut outcome = if cancel.is_cancelled() {
            // The stuck sweep names its reason on the counts before it cancels: that run failed, so it is restarted.
            let stuck = self.counts.borrow_mut().get_mut(&lane).and_then(|counts| counts.stuck.take());
            match stuck {
                Some(reason) => LaneOutcome::Failed(reason),
                None => LaneOutcome::Cancelled(self.cancelled_reason(&lane)),
            }
        } else {
            match result {
                Ok(Some(message)) => LaneOutcome::Budget(message),
                Ok(None) => match accum.stop_error.clone().or_else(|| {
                    self.counts
                        .borrow()
                        .get(&lane)
                        .and_then(|counts| counts.yield_abort.clone())
                }).or_else(|| {
                    owed.clone()
                        .filter(|_| !wake_due)
                        .map(|owed| match owed {
                            Ok(error) if !refused_end => {
                                with_length_cut(accum.length_cut.as_ref(), &error)
                            }
                            Ok(error) | Err(error) => error,
                        })
                }) {
                    Some(error) => LaneOutcome::Failed(error),
                    // A refused hand-in that no later `yield` or accepted text replaced leaves the lane unfinished: its
                    // report is the one it handed in.
                    None if refused_end => LaneOutcome::Failed(
                        ended_without_yield_error(&seat, accum.output.as_deref()).to_owned(),
                    ),
                    // A seat that was not offered `yield` still ends on its last text. A seat that
                    // was, and stopped without calling it, is not done: the root would read the
                    // prose as a finished report.
                    None if resubmit_note => LaneOutcome::Failed("report not delivered".to_owned()),
                    // A seat that stopped on its verdict line gave its verdict in text: its last text is its
                    // result, and failing it would throw the review away.
                    None if yield_offered
                        && !yielded
                        && frank_session::session::ends_with_verdict(&accum.last_text) =>
                    {
                        LaneOutcome::Completed
                    }
                    // a seat whose last text, at its first stop or once its nudges are spent, opens with a status
                    // word its own yield accepts gave its result in text, so keep it as the report and let the
                    // settle's READY, gate and review checks run on it exactly as they run on a yielded one.
                    None if accepted_text.is_some() => LaneOutcome::Completed,
                    None if yield_offered && !yielded => LaneOutcome::Failed(with_length_cut(
                        accum.length_cut.as_ref(),
                        ended_without_yield_error(&seat, accum.output.as_deref()),
                    )),
                    None => LaneOutcome::Completed,
                },
                Err(error) => LaneOutcome::Failed(format!("{error:#}")),
            }
        };
        // A cancelled or failed turn's partial reply must survive in the saved session, or a
        // resume never replays it. Providers return the partial on `Ok` after a cancel, and the
        // chat's sink appends it then; but a turn dropped before its `MessageEnd` (or a reply
        // the sink could not save) leaves the partial only in the accumulator. `append_report`
        // is the only text-carrying append `Chat` exposes, so the partial lands as a Stop reply:
        // a trailing assistant message is ordinary history for resume, and losing the words is
        // worse than that marking. `partial_needs_append` skips it when the session's last
        // assistant text already carries it, so a saved reply is not written twice; when the
        // session cannot be read it still appends, since a duplicate costs less than the loss.
        // A worker-process lane has no chat here, so nothing writes for it in the daemon: that
        // residual stays with the killed child's own session file.
        if matches!(outcome, LaneOutcome::Cancelled(_) | LaneOutcome::Failed(_))
            && let Some(chat) = &lane_chat
        {
            let partial = accum
                .partial_text()
                .or_else(|| accum.output.clone())
                .filter(|text| !text.trim().is_empty());
            let session_last = match &session_path {
                Some(path) => {
                    let path = path.clone();
                    tokio::task::spawn_blocking(move || {
                        super::accum::session_last_assistant_text(Some(&path))
                    })
                    .await
                    .ok()
                    .flatten()
                }
                None => None,
            };
            if super::accum::partial_needs_append(partial.as_deref(), session_last.as_deref())
                && let Some(text) = &partial
                && let Err(error) = chat.append_report(text)
            {
                eprintln!("frank-daemon: lane {lane} partial reply not saved: {error:#}");
            }
        }
        if let LaneOutcome::Failed(message) = &outcome
            && let Some(ready) = ready.take()
        {
            let _ = ready.send(Err(message.clone()));
        }
        let cancelled_or_failed = cancel.is_cancelled()
            || matches!(outcome, LaneOutcome::Cancelled(_) | LaneOutcome::Failed(_));
        let state = match &outcome {
            LaneOutcome::Completed => LaneState::Completed,
            LaneOutcome::Failed(_) => LaneState::Failed,
            LaneOutcome::Cancelled(_) => LaneState::Cancelled,
            LaneOutcome::Budget(_) => LaneState::Budget,
        };
        let mut error = match &outcome {
            LaneOutcome::Failed(message) | LaneOutcome::Budget(message) => Some(message.clone()),
            LaneOutcome::Cancelled(reason) => Some(reason.clone()),
            _ => None,
        };
        if state == LaneState::Failed
            && error
                .as_deref()
                .is_none_or(|text| text.trim().is_empty())
        {
            error = Some("(empty error)".to_string());
        }
        // A wake run that ends without a new yield keeps the result the lane already delivered, so
        // that result is neither posted nor landed again.
        let carried = matches!(outcome, LaneOutcome::Completed)
            && self
                .counts
                .borrow()
                .get(&lane)
                .is_some_and(|counts| counts.settled_output.is_some());
        // A reviewer seat's yield keeps its verdict in `explanation`, so that text is the result before
        // any prose the lane wrote earlier.
        let explanation = self
            .counts
            .borrow()
            .get(&lane)
            .and_then(|counts| yield_explanation(&counts.data));
        // The report of the hand-in a todo reminder refused: the run's result when no `yield` or text is accepted after it.
        let refused_report = self
            .counts
            .borrow()
            .get(&lane)
            .and_then(|counts| counts.refused.clone())
            .and_then(|refused| {
                let refused = Some(refused);
                yield_report(&refused).or_else(|| frank_types::yield_payload_text(&refused))
            });
        let mut output = match &outcome {
            LaneOutcome::Completed if carried => self
                .counts
                .borrow()
                .get(&lane)
                .and_then(|counts| counts.settled_output.clone()),
            LaneOutcome::Completed => explanation.or_else(|| {
                // A seat without `yield` reports in its final reply; `picked` can be older narration.
                accepted_text.clone().or_else(|| {
                    accum.output.clone().filter(|text| {
                        !yield_offered && !yielded && !frank_session::session::is_resubmit_note(text)
                    })
                }).or_else(|| picked.clone()).or_else(|| {
                    self.counts
                        .borrow()
                        .get(&lane)
                        .and_then(|counts| {
                            yield_report(&counts.data)
                                .or_else(|| frank_types::yield_payload_text(&counts.data))
                        })
                        .or_else(|| accum.output.clone())
                })
            }),
            // The reply is only in memory when its line could not be written: the session's pick is older text.
            LaneOutcome::Failed(message) if message.starts_with(frank_runtime::runtime::TRANSCRIPT_UNWRITTEN) => explanation
                .or_else(|| {
                    self.counts.borrow().get(&lane).and_then(|counts| yield_report(&counts.data))
                })
                .or_else(|| accum.output.clone()),
            // The report the lane handed in, or else the last text it wrote, is kept, so the root can read what
            // it found; the lane is failed.
            LaneOutcome::Failed(message) if is_unfinished_end(message) => explanation
                .or_else(|| {
                    self.counts.borrow().get(&lane).and_then(|counts| yield_report(&counts.data))
                })
                .or_else(|| refused_report.clone())
                .or_else(|| picked.clone())
                .or_else(|| accum.output.clone()),
            // A cancelled lane keeps its last text too, so its task result reads the reason and then what it wrote.
            LaneOutcome::Cancelled(_) => picked
                .clone()
                .or_else(|| refused_report.clone())
                .or_else(|| accum.output.clone()),
            LaneOutcome::Budget(_) => picked.clone().or_else(|| {
                self.counts
                    .borrow()
                    .get(&lane)
                    .and_then(|counts| {
                        yield_report(&counts.data)
                            .or_else(|| frank_types::yield_payload_text(&counts.data))
                    })
                    .or_else(|| refused_report.clone())
                    .or_else(|| accum.output.clone())
            }),
            _ => None,
        };
        // A hand-in that completes, a `yield` or an accepted stop, names the todo items it left blocked or dropped, with
        // any reasons they keep. Nothing is appended when there are none, or when todo reminders are off.
        if matches!(outcome, LaneOutcome::Completed)
            && !carried
            && (yielded || accepted_text.is_some())
            && todo_reminders
            && let Some(chat) = &lane_chat
        {
            let note = closed_todos_note(&chat.todo_phases());
            // The `todo-left` entry keeps the lines in the transcript, which `--report`, the stored report and a restart
            // read. A stop that left nothing writes an empty one only to end an earlier hand-in's lines.
            if (note.is_some() || earlier_left)
                && let Err(error) = chat.append_custom(TODO_LEFT, note.as_deref().unwrap_or_default())
            {
                eprintln!("frank-daemon: lane {lane} todo-left lines not saved: {error:#}");
            }
            if note.is_some() {
                output = with_todo_left(output, note.as_deref());
                // A parent outside the daemon reads the payload on the lane's row ahead of any output, so the note goes
                // there too, and into `submitted`, which a wake run's settle restores the payload from. A stop has no
                // payload, and gets none here.
                if yielded && let Some(counts) = self.counts.borrow_mut().get_mut(&lane) {
                    counts.data = data_with_output(output.as_deref(), &counts.data);
                    counts.submitted.clone_from(&counts.data);
                }
            }
        }
        // A scheduled run whose report opens with BLOCKED did not finish its work: its report is its answer,
        // and the run settles failed (counted by the schedule, and not restarted).
        let blocked = matches!(outcome, LaneOutcome::Completed)
            && !carried
            && self.schedules().is_last_lane(&lane)
            && output.as_deref().and_then(super::report::verdict_word) == Some("BLOCKED");
        let (mut outcome, state, mut error, cancelled_or_failed) = if blocked {
            let opening = output
                .as_deref()
                .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
                .unwrap_or_default();
            let reason = format!("{}: {opening}", super::revival::SCHEDULED_BLOCKED);
            (
                LaneOutcome::Failed(reason.clone()),
                LaneState::Failed,
                Some(reason),
                true,
            )
        } else {
            (outcome, state, error, cancelled_or_failed)
        };
        // Before the settle, so the parent has the verdict when this result wakes it.
        self.step_on_review(&lane, &seat, session_path.clone()).await;
        // The lane's branch is never moved at a settle: a commit the lane made on a detached HEAD is
        // named by no ref until the wip save below parents it, which reaches it from frank/wip/<lane>.
        // The READY-claim check under it fronts only for a claim on a ref or on that pending HEAD
        // (resolved, so an abbreviated form of the HEAD backs like the full hash).
        // The lane's write grant: a `READY <sha>` from a lane that cannot commit is no landing claim.
        let write = self.orch.borrow().lane(&lane).is_some_and(|row| row.write);
        let written = self
            .counts
            .borrow()
            .get(&lane)
            .map(|counts| counts.written.paths())
            .unwrap_or_default();
        // `provisional_ready` records a claim credited here only because it names the pending
        // detached HEAD; a child may still move HEAD before the save, so the post-save check
        // below re-validates that stored sha instead of whatever HEAD then holds.
        let mut provisional_ready: Option<String> = None;
        if matches!(outcome, LaneOutcome::Completed)
            && !carried
            && let Some(text) = output.clone()
            && let Some(sha) = frank_archive::claim_check::landing_claim(&text, write)
            && !sha_on_any_ref(&claim_repo_dir(&cwd, session_path.as_deref()).await, &sha, &self.claim_repos(), &written).await
        {
            let pending = workspace
                .as_ref()
                .filter(|workspace| workspace.has_worktree())
                .and_then(|w| git_peer::read_head(&w.cwd()).ok().map(|head| (w.cwd().to_path_buf(), head)));
            let on_pending_head = match &pending {
                Some((dir, head)) => resolves_to(dir, &sha, head).await,
                None => false,
            };
            if on_pending_head {
                provisional_ready = Some(sha);
            } else {
                let marked = flag_unbacked(&text, &format!("{sha} is not on any ref"));
                if let Some(counts) = self.counts.borrow_mut().get_mut(&lane) {
                    flag_yield_data(&mut counts.data, &marked);
                }
                output = Some(marked);
            }
        }
        // Only a top-level lane (depth 0) is checked and landed here; a nested lane's `READY <sha>`
        // result goes to its parent. A sha on no ref was marked above, so its first line no longer
        // reads `READY` and the lander is not offered it.
        let top_level = self
            .orch
            .borrow()
            .lane(&lane)
            .is_some_and(|row| row.depth == 0);
        // The lane's own merged settings, from its host generation (`cwd` + `profile`), the one the
        // yield check reads: a trusted project layer on the lane's repository (`task.carGated`)
        // applies at settle and auto-land, not the daemon start cwd's settings. A load failure
        // leaves it off, so no ungated head skips its gate check.
        let lane_task: Option<TaskSettings> = if matches!(outcome, LaneOutcome::Completed) && !carried {
            match self.host_shared_off_thread(&cwd, profile.as_deref(), trust).await {
                Ok((_, shared)) => Some(shared.generation().settings().get::<TaskSettings>().clone()),
                Err(error) => {
                    eprintln!("frank-daemon: lane {lane} settings did not load: {error:#}");
                    None
                }
            }
        } else {
            None
        };
        let (mut gated, mut review_counts) = (None, None);
        if matches!(outcome, LaneOutcome::Completed)
            && !carried
            && top_level && !self.gate_handoff(&lane)
            && let Some(text) = output.clone()
            && let Some(sha) = frank_archive::claim_check::landing_claim(&text, write)
        {
            let gate = frank_archive::claim_check::GateLedger {
                steps: frank_settings::gate::steps_file(&self.agent_dir),
                lander: self.settings.get::<TaskSettings>().land_script.clone(),
                mode: frank_archive::claim_check::GateMode::Final,
                car_gated: lane_task.as_ref().is_some_and(|task| task.car_gated),
            };
            let ungated = gate.lander.is_empty();
            let gate_ran = !ungated && cwd.join(&gate.lander).is_file();
            let (held, verdict) = settle::gate_check(cwd.clone(), sha.clone(), gate).await;
            gated = settle::gated_sha(held, gate_ran, &sha, &verdict);
            match verdict {
                Err(reason) => {
                    let marked = flag_unbacked(&text, &reason.to_string());
                    if let Some(counts) = self.counts.borrow_mut().get_mut(&lane) {
                        flag_yield_data(&mut counts.data, &marked);
                    }
                    output = Some(marked);
                }
                Ok(_) if ungated => {
                    output = Some(format!(
                        "{text}\n\n{}",
                        frank_archive::claim_check::UNGATED_NOTE
                    ));
                }
                Ok(_) => {}
            }
        }
        let label = self
            .orch
            .borrow()
            .lane(&lane)
            .and_then(|row| row.label.clone())
            .unwrap_or_default();
        // A claim credited only for naming the pending detached HEAD has no ref for the
        // lander's `branches_at` to find, so point the lane branch at it before auto-land: a
        // gated head the lane itself committed on a detached HEAD is the lane's own head, and
        // the branch tip moves only to that gated sha. The wip save below parents whatever
        // HEAD then holds, so the leftover commit still lands on frank/wip/<lane> and the
        // branch is never moved past the gated sha by the settle itself. Any gate verdict the
        // gate check recorded names that sha (`gated` is `Some` only when the repo holds it),
        // green or not: a claim whose gate did not pass still has no ref for the lander's
        // branch lookup after the save, so the branch is pointed here exactly as for green.
        if matches!(outcome, LaneOutcome::Completed)
            && !carried
            && let Some(sha) = provisional_ready.clone()
            && gated.is_some()
            && let Some(dir) = workspace.as_ref().and_then(|w| w.worktree())
        {
            let branch = git_peer::workspace_branch(self.orch.borrow().lane(&lane).and_then(|row| row.branch.as_deref()), &lane);
            let gate_sha = sha.clone();
            let _ = tokio::task::spawn_blocking(move || {
                settle::sync_branch_to(&dir, &branch, &gate_sha);
            })
            .await;
        }
        // A project that lands onto a branch here keeps its work on this machine, so the lane branch is not
        // pushed at settle. A project whose `task.landScript` lands it is not one of those.
        // Approval mode `project` sends nothing out without a yes, so a lane under it (its spawn's mode, else
        // `tools.approvalMode`) never pushes either.
        let push_on_settle = self.settings.get::<LanesSettings>().push_on_settle
            && approval_mode.unwrap_or(self.settings.get::<ToolsSettings>().approval_mode) != frank_types::ApprovalMode::Project
            && !(self.settings.get::<TaskSettings>().land_script.is_empty() && project_lands_on_branch(&cwd).await);
        let mut landing: Option<land::Landing> = None;
        if matches!(outcome, LaneOutcome::Completed)
            && !carried
            && top_level && !self.gate_handoff(&lane)
            && mail.as_ref().is_none_or(|mail| mail.post_report)
            && self.settings.get::<TaskSettings>().auto_land
            && (self.settings.get::<LanesSettings>().pool_land
                || !super::refill::pool_unit_running(&self, &label))
            && let Some(text) = output.as_mut()
            && let Some(claimed) = frank_archive::claim_check::landing_claim(text.as_str(), write)
        {
            let transcript = self
                .orch
                .borrow()
                .lane(&lane)
                .and_then(|row| row.transcript.clone());
            let search = self.settings.get::<frank_settings::session_search::SessionSearchSettings>();
            let mut review = land::ReviewRule::of(self.settings.get::<LanesSettings>())
                .with_archive_result(
                    frank_archive::session_archive::archive_path(
                        &self.agent_dir,
                        search.archive_path.as_deref(),
                    )
                    .map_err(|error| error.to_string()),
                );
            let mut scripts = LandingScripts::of(self.settings.get::<TaskSettings>());
            // `task.carGated` is project-settable: the lane's own repository's value decides.
            scripts.car_gated = lane_task.as_ref().is_some_and(|task| task.car_gated);
            if scripts.lander.is_empty() {
                scripts.project = project_lander(&cwd).await;
            }
            // The brief of a lane its project lands names the seat that reviews its commit, so the hold counts
            // that seat whatever `lanes.reviewSeat` was when the daemon started or is now.
            if scripts.project.is_some()
                && let Some(seat) = frank_loader::brief::gate_reviewer(&land::brief_of(&task, transcript.as_deref()))
            {
                review.seat = seat.to_owned();
            }
            // A `task.carGated` head skipped its own gate, which is what publishes the lane
            // branch to origin: push the branch here, waited, so the lander resolves
            // `origin/<branch>` at the head it lands. The settle push below still runs for the
            // wip ref and every lane that did not skip its gate.
            let pushed = if scripts.car_gated
                && write
                && push_on_settle
                && let Some(path) = workspace.as_ref().and_then(|workspace| workspace.worktree())
                && !self.orch.borrow().lane(&lane).is_some_and(|row| {
                    self.settings
                        .get::<LanesSettings>()
                        .read_only_seats
                        .iter()
                        .any(|name| name == &row.seat)
                })
            {
                let start = workspace
                    .as_ref()
                    .and_then(|workspace| workspace.start_sha())
                    .map(str::to_owned)
                    .or_else(|| {
                        self.orch
                            .borrow()
                            .lane(&lane)
                            .and_then(|row| row.start_head.clone())
                    });
                self.push_lane_branch(&lane, path, start, true, false).await
            } else {
                None
            };
            if let Some(error) = pushed {
                let message = format!(
                    "autoLand: pushing the lane branch to origin before the car-gated landing failed: {error}"
                );
                text.push_str("\n\n");
                text.push_str(&message);
                landing = Some(land::Landing::Refused {
                    reason: message.clone(),
                    text: message,
                    may_have_landed: false,
                    status: frank_archive::session_archive::lane_facts::LandStatus::Refused,
                });
            } else {
                let trunk = frank_settings::land::trunk_ref(&self.settings);
                match self.land_request(&task, transcript.as_deref(), &review, &scripts, &trunk, write) {
                    Ok(request) => {
                        landing = land::land_deferred(
                            &cwd,
                            text,
                            &request,
                            Duration::from_secs(self.settings.get::<LanesSettings>().land_timeout_secs),
                        )
                        .await;
                        review_counts =
                            settle::review_counts(transcript, cwd.clone(), claimed, review, trunk).await;
                    }
                    Err(error) => {
                        landing = Some(land::Landing::Refused {
                            reason: error.to_owned(),
                            text: error.to_owned(),
                            may_have_landed: false,
                            status: frank_archive::session_archive::lane_facts::LandStatus::Refused,
                        });
                    }
                }
            }
        }
        // The sink already put every reply's spend on the row as it landed, so only what no event
        // reported is left to record here, and this is the write that persists the row.
        let spent = accum.unreported();
        if !spent.is_empty() {
            self.orch.borrow_mut().spend(&lane, spent);
        }
        let mut stopped_action = None;
        // A cancelled lane posts no report mail, whatever text it kept and whether or not a job was stopped.
        let notice_only = matches!(outcome, LaneOutcome::Cancelled(_));
        // An unfinished end (no yield, todo items open, or no todo list) keeps its text as its row report; its mail
        // is the stopped-jobs notice alone, unless it is a todo end (`mailed` below).
        let ended_unfinished =
            matches!(&outcome, LaneOutcome::Failed(message) if is_unfinished_end(message));
        // A lane that stopped or handed in while it still owed its todo list, or whose refused hand-in no later
        // `yield` or accepted text replaced, was held for it already: it is not restarted, and its parent gets this
        // one result, the error naming what it owes and the report it handed in or else its last text.
        let todo_end = ended_unfinished && (owed.is_some() || refused_end);
        let mut ended_notice: Option<String> = None;
        if let Some(chat) = &lane_chat {
            match chat.jobs().stop_running().await {
                Ok(stopped) if !stopped.is_empty() => {
                    let list = stopped_jobs_list(
                        &stopped,
                        self.settings.get::<LanesSettings>().notice_command_chars,
                    );
                    let notice = format!(
                        "Stopped at run end, still running: {list}. A lane ends its background jobs when its run ends."
                    );
                    if ended_unfinished {
                        ended_notice = Some(notice.clone());
                    }
                    let marked = match output.take() {
                        Some(text) => format!("{text}\n\n{notice}"),
                        None => notice,
                    };
                    if matches!(outcome, LaneOutcome::Completed)
                        && let Some(counts) = self.counts.borrow_mut().get_mut(&lane)
                    {
                        flag_yield_data(&mut counts.data, &marked);
                    }
                    output = Some(marked);
                    stopped_action = Some(format!("settled, stopped at run end: {list}"));
                }
                Ok(_) => {}
                Err(error) => eprintln!("frank-daemon: lane {lane} jobs not stopped: {error:#}"),
            }
        }
        // The lane's own worktree, taken before the workspace is consumed: git and the stop below act here, never on `cwd`.
        let own_worktree_path = workspace.as_ref().and_then(|workspace| workspace.worktree());
        let worktree_dirty = settle::worktree_dirty(own_worktree_path.clone().unwrap_or_default(), own_worktree_path.is_some()).await;
        // Before the head is read, so the row names the commit that holds whatever the lane left
        // uncommitted. Git hashes the lane's files on a blocking thread: on this one it would stop
        // every session until it finished.
        let settle = crate::lane_workspace::Settle::of(self.settings.get::<LanesSettings>());
        let (mut workspace, saved, saved_on_wip, save_failed) = match workspace {
            Some(workspace) => {
                commit_leftovers_off_loop(&lane, workspace, settle.clone()).await
            }
            None => (None, None, false, None),
        };
        // The pre-save detached-HEAD front above only credits a claim backed by a ref at the
        // end of the settle. The gate-green branch move above names a gated claimed sha from
        // the start, so a later commit the lane made before the settle cannot leave that claim
        // stranded on a commit the branch move never took: the save parents whatever HEAD then
        // holds on frank/wip/<lane>, and a green claimed sha stays the lane branch tip. A
        // failed save or a claim the branch move never took re-marks the claim here, after the
        // save, whenever it still names the sha credited before it.
        if matches!(outcome, LaneOutcome::Completed)
            && !carried
            && provisional_ready.is_some()
            && let Some(sha) = provisional_ready.clone()
            && let Some(text) = output.clone()
            && frank_archive::claim_check::landing_claim(&text, write).is_some_and(|claimed| claimed == sha)
            && !sha_on_any_ref(&claim_repo_dir(&cwd, session_path.as_deref()).await, &sha, &self.claim_repos(), &written).await
        {
            let marked = flag_unbacked(&text, &format!("{sha} is not on any ref"));
            if let Some(counts) = self.counts.borrow_mut().get_mut(&lane) {
                flag_yield_data(&mut counts.data, &marked);
            }
            output = Some(marked);
        }
        // A wall cut ends a write lane on its own branch, and its result names that head, so its push
        // is waited for. A lane with no worktree has no branch to hand over and keeps the plain message.
        let wall_capped = lane_chat
            .as_ref()
            .and_then(|chat| chat.lane_wall_secs())
            .filter(|_| {
                own_worktree_path.is_some()
                    && matches!(&outcome, LaneOutcome::Budget(message) if message == &budget::message_grace())
            });
        // Any cap's handover names the pushed head, so its push is waited for too.
        let budget_cut = own_worktree_path.is_some() && matches!(outcome, LaneOutcome::Budget(_));
        // The lane's commits reach origin before its worktree can go, so a lost worktree keeps its work. A read-only lane never pushes, nor a `lanes.readOnlySeats` seat even under a write grant.
        let mut push_error = None;
        let read_only_seat = self.orch.borrow().lane(&lane).is_some_and(|row| self.settings.get::<LanesSettings>().read_only_seats.iter().any(|name| name == &row.seat));
        if write && !read_only_seat && let Some(path) = own_worktree_path.clone().filter(|_| push_on_settle) {
            let start = workspace.as_ref().and_then(|workspace| workspace.start_sha()).map(str::to_owned).or_else(|| self.orch.borrow().lane(&lane).and_then(|row| row.start_head.clone()));
            // A completed lane's result tells its parent the branch is on origin, so its push is waited
            // for too. With no origin remote no push was asked for, so its failure is only logged.
            let waited = budget_cut || (matches!(outcome, LaneOutcome::Completed) && self.has_origin(path.clone()).await);
            push_error = self.push_lane_branch(&lane, path, start, waited, saved_on_wip).await;
        }
        let with_own = |output: Option<String>, line: String| {
            match output.filter(|text| !text.trim().is_empty()) {
                Some(text) => format!("{text}\n\n{line}"),
                None => line,
            }
        };
        // A completed lane has no handover line, so its failed push goes under its result and, after the
        // settle, on its row. A carried result was already delivered, so only the row says it.
        let unpushed = push_error
            .as_deref()
            .filter(|_| matches!(outcome, LaneOutcome::Completed))
            .map(|error| format!("push failed: {}", error.replace(['\r', '\n'], " ")));
        if let Some(line) = &unpushed {
            eprintln!("frank-daemon: lane {lane} branch {line}");
            if !carried {
                output = Some(with_own(output.take(), line.clone()));
            }
        }
        // A claim repo's uncommitted notes are committed and pushed for every lane, read-only ones
        // too. A failure is noted and never fails the settle.
        let policy = {
            let task = self.settings.get::<TaskSettings>();
            VaultPolicy {
                push: task.claim_push,
                push_timeout: Duration::from_secs(u64::from(task.claim_push_timeout_secs)),
                push_poll: Duration::from_millis(u64::from(task.claim_push_poll_ms.max(1))),
                max_file_mb: u64::from(task.claim_max_file_mb),
                skip_dirs: task.claim_skip_dirs.clone(),
            }
        };
        for repo in self.claim_repos() {
            let (task_lane, task_repo, task_policy) = (lane.clone(), repo, policy.clone());
            let task_trailer = settle.trailer.clone();
            let committed = tokio::task::spawn_blocking(move || {
                commit_vault_leftovers(&task_repo, &task_lane, &task_policy, &task_trailer)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|committed| committed);
            if let Err(error) = committed {
                crate::lane_workspace::eprintln_once(&format!("frank-daemon: vault commit: {error:#}"));
            }
        }
        match &saved {
            // Every save goes to frank/wip/<lane>: the row keeps naming the lane branch, and its
            // head is read from the branch ref, which a settle never moves. Reading the branch ref
            // matters when HEAD is detached past the branch tip: read_head would return that
            // detached commit, which the branch does not hold.
            Some(_) => {
                let row_branch = self.orch.borrow().lane(&lane).and_then(|row| row.branch.clone());
                if let Some(dir) = own_worktree_path.as_ref()
                    && let Ok(tip) = git_peer::branch_tip(dir, &lane, row_branch.as_deref())
                {
                    let branch = git_peer::workspace_branch(row_branch.as_deref(), &lane);
                    self.orch.borrow_mut().set_head(&lane, Some(branch), tip);
                }
            }
            _ => self.record_head(&lane),
        }
        // A lane that ends with children outstanding is held; read before the handover, which a held
        // lane saves at its final settle so the saved report is not stale.
        // The descendants can end during the settle's awaits: text a `send` queued since, or mail, still holds it.
        let holding = self.holding_children(&lane, &lane_chat)
            || wakes
                && (lane_chat.as_ref().is_some_and(|chat| !chat.queued_texts().0.is_empty())
                    || self.mail_waiting(mail.as_ref()).await);
        // A lane a cap ended hands over: the result names where the work is and what is left, so the
        // next lane or a revive continues from there instead of from zero.
        if matches!(outcome, LaneOutcome::Budget(_)) {
            let push_note = push_error.as_deref().or((!write || read_only_seat || !push_on_settle).then_some("local only (no push attempted)"));
            // The running helpers this lane leaves are named on the handover line itself, because a
            // lane's row keeps only the first line of its report, which is what its parent reads.
            let (helpers, handed_to) = self.hand_over_helpers(&lane);
            let with_helpers = |line: String| match budget::helpers_line(handed_to.as_deref(), &helpers) {
                Some(text) => format!("{line}; {text}"),
                None => line,
            };
            if let Some(cap) = wall_capped {
                let line = with_helpers(self.wall_handover(
                    &lane,
                    cap,
                    push_note,
                    saved
                        .as_deref()
                        .or_else(|| (saved_on_wip && save_failed.is_some()).then_some("unsaved")),
                ));
                outcome = LaneOutcome::Budget(line.clone());
                error = Some(line.clone());
                output = Some(with_own(output.take(), line));
            } else if let LaneOutcome::Budget(message) = &outcome {
                let line = with_helpers(self.budget_handover(
                    &lane,
                    own_worktree_path.is_some(),
                    push_note,
                    saved.as_deref(),
                    saved_on_wip,
                    save_failed.as_deref(),
                    worktree_dirty,
                    &open_todos,
                ));
                let own = with_own(output.take(), line);
                // A delivered yield keeps its own opening line, which the row and the inbox read.
                output = Some(if picked.is_some() { own } else { budget::cap_report(message, Some(&own)) });
            }
            // A delivered yield is not superseded in the session.
            if picked.is_none()
                && !holding
                && let Some(chat) = &lane_chat
                && let Some(text) = &output
                && let Err(error) = chat.append_report(text)
            {
                eprintln!("frank-daemon: lane {lane} budget report not saved: {error:#}");
            }
        }
        self.worktrees.borrow_mut().remove(&lane);
        // A lane that ends with children outstanding keeps its chat, its hub mail and its
        // worktree for the hold, so its children keep a cwd and the wake run continues with the
        // lane's own identity (a cancelled lane's hold wakes no run); only a lane that fully settles
        // now retires its worktree. A cancelled or failed lane holds too: its children share this
        // worktree, so it may only be retired once they have stopped.
        // A descendant still in the live map holds too: a child that reported can still have a grandchild
        // in this worktree.
        // The settle yields before hold_for_children, and another lane's settle may prune this row in that
        // gap, so the orch hold is set here.
        if holding {
            self.orch.borrow_mut().set_hold(&lane, true);
        }
        let for_settle = if holding { None } else { workspace.take() };
        // Stored before hold_for_children runs, so a wake run that a child's result starts reads it.
        // Only a yield's result is kept: a lane that never yielded reports its wake run's own text.
        if matches!(outcome, LaneOutcome::Completed)
            && !carried
            && let Some(counts) = self.counts.borrow_mut().get_mut(&lane)
            && counts.data.is_some()
        {
            counts.settled_output = output.clone();
        }
        // Only the settle that ends a running lane judges its report and replaces the tally; a carried
        // wake keeps the tally of the report it carries.
        let was_running = self.orch.borrow().lane(&lane).is_some_and(|row| row.state == LaneState::Running);
        // A carried wake run re-reports a BLOCKED result the first settle already posted, so it posts nothing.
        let report = output.as_deref().filter(|_| was_running && !carried);
        // What the outage readers below take as the cause. An unfinished end is no provider's failure, and its
        // error names todo items, whose words can read as one (`Fix the stream idle timeout`).
        let cause = error.as_deref().filter(|_| !ended_unfinished).unwrap_or_default();
        // Decided before the inbox settle closes the pool unit, which a restarted lane must keep.
        let restarting =
            state == LaneState::Failed && !todo_end && self.restart_due(&lane, holding, cause);
        super::refill::settle_inbox(&self, &lane, &label, &outcome, landing.as_ref(), report, restarting).await;
        if was_running && !carried {
            let search = self.settings.get::<frank_settings::session_search::SessionSearchSettings>().clone();
            let lanes = self.settings.get::<LanesSettings>().clone();
            settle::record_settle_state(&self.orch, self.agent_dir.clone(), search.clone(), lane.clone(), state, lanes.clone()).await;
            if seat == lanes.review_seat {
                settle::record_settle_review(&self.orch, self.agent_dir.clone(), search, lane.clone(), state).await;
            }
        }
        if claimed && !carried && top_level {
            let search = self.settings.get::<frank_settings::session_search::SessionSearchSettings>().clone();
            let land_status = settle::land_status(landing.as_ref());
            let facts = settle::SettleFacts { settle_reason: settle::settle_reason(&outcome), gated, review: review_counts, land_status, worktree_dirty, own_worktree: own_worktree_path.is_some() };
            settle::record_settle_facts(self.agent_dir.clone(), search, lane.clone(), own_worktree_path.clone().unwrap_or_default(), facts).await;
        }
        // Also for a lane a cancel settled while it ran, which the writes above leave out, and for a wake run, whose
        // calls the first settle did not have.
        self.record_job_labels(&lane, Some(state));
        let daemon = self
            .settings
            .get::<frank_settings::daemon::DaemonSettings>();
        let release_free_pages = daemon
            .release_free_pages
            .then(|| std::time::Duration::from_secs(daemon.release_free_pages_gap_secs));
        // A carried wake settle that no longer holds children is the lane's final settle, so it runs the stop too.
        let scope = self.lane_scope();
        let reap_stop = if !holding {
            // A process a setsid child started left the group the kill reaches. The lane's marker, or the owner
            // token its shells hold open (macOS hides a system binary's environment), still finds it. This runs
            // before the settle retires the worktree, which renames the directory those processes stand in.
            sweep_lane(scope.clone(), lane.clone(), grace).await
        } else {
            true
        };
        // An ended-without-yield lane's text is its row report only, so a READY line in it is never sent as a claim
        // the claim check did not read; its stopped-jobs notice still goes out.
        // A lane whose transcript write failed keeps its reply and is failed: its mail and file say so first,
        // so a reply opening `READY` does not read as done. So does a todo end, which mails its error even with no text.
        let unsaved = match &outcome {
            LaneOutcome::Failed(message) if message.starts_with(frank_runtime::runtime::TRANSCRIPT_UNWRITTEN) || todo_end => {
                output
                    .as_ref()
                    .map(|reply| format!("{lane} failed: {message}\n\n{reply}"))
                    .or_else(|| todo_end.then(|| format!("{lane} failed: {message}")))
            }
            _ => None,
        };
        // A revive that fails again is not restarted: its one message to the owner names that, and carries
        // the report text the lane settled with, so the failure does not reach the owner as two messages.
        let spent_note = (state == LaneState::Failed
            && self.orch.borrow().lane(&lane).is_some_and(|row| row.revived_from.is_some() && !row.is_task_revive()))
        .then(|| format!("{lane} failed: {}; failed again after one restart", error.as_deref().unwrap_or_default()));
        let mailed: Option<String> = {
            let text = if ended_unfinished && !todo_end {
                ended_notice.clone()
            } else {
                unsaved.clone().or_else(|| output.clone())
            };
            match (spent_note.as_ref(), text) {
                (Some(note), Some(text)) => Some(format!("{note}\n\n{text}")),
                (Some(note), None) => Some(note.clone()),
                (None, text) => text,
            }
        };
        // The settle below stores the report mail this lane owes in the same row write, so a daemon that dies
        // before the send posts it at its next start. No await may come between this and the settle.
        if let Some(mail) = &mail
            && !carried
            && mail.post_report
            && !notice_only
            && let Some(text) = &mailed
            && !self.routine_suppressed(&lane, text)
        {
            let owed = MailOwed {
                to: self.report_recipient(&lane, mail),
                dir: mail.hub.dir().to_path_buf(),
                text: with_outcome(text),
                since_ms: now_ms(),
            };
            self.orch.borrow_mut().owe_mail(&lane, owed);
        }
        // The `--report-to` file gets the text the mail carries; with none, the settle writes the lane's state and
        // reason. A wake run that only kept its report adds no line. No await between this and the settle.
        let report_line = if carried {
            Some(ReportLine::Silent)
        } else {
            mailed.as_ref().filter(|_| !notice_only).map(|text| {
                let (from, to) = match &mail {
                    Some(mail) => (mail.agent.clone(), self.report_recipient(&lane, mail)),
                    None => (lane.clone(), String::new()),
                };
                ReportLine::Post { from, to, text: text.clone() }
            })
        };
        if let Some(line) = report_line {
            self.orch.borrow_mut().set_report_line(&lane, line);
        }
        let posted = LaneSettle::new(
            Rc::clone(&self.orch),
            scope,
            lane.clone(),
            for_settle,
            self.settings.get::<frank_settings::gate::GateSettings>().scratch_root.clone(),
            release_free_pages,
            grace,
        )
        .with_reap_stop(reap_stop)
        .settle(outcome, output.clone());
        settle_guard.disarm();
        // Before the next await, so a revive's new file is never the one removed.
        if holding {
            self.keep_queued_for_hold(&lane);
        } else {
            self.forget_queued(&lane);
        }
        if posted.is_some()
            && let Some(line) = unpushed
        {
            self.orch.borrow_mut().set_error_full(&lane, line);
        }
        // The settle cut the row's error to its first 200 characters, and a parent outside the daemon reads the open
        // items off the row.
        if posted.is_some()
            && todo_end
            && let Some(error) = &error
        {
            self.orch.borrow_mut().set_error_full(&lane, error.clone());
        }
        // Only the settle that wrote the row has a report to save; its text is the one the row got, unclipped.
        let report_file = self.settle_report(&lane, posted.as_deref()).await;
        if let Some(file) = report_file {
            crate::lanes::report_file::save_report(file).await;
        }
        self.forget_retired();
        if was_running && !carried {
            self.orch.borrow_mut().clear_judge(&lane);
        }
        // Only the settle that wrote the row names the stop: a row already cancelled keeps its action.
        if posted.is_some()
            && let Some(action) = stopped_action
        {
            self.orch.borrow_mut().set_action(&lane, action);
        }
        if posted.is_some()
            && let Some(commit) = &saved
        {
            self.note_saved(&lane, commit, saved_on_wip);
        }
        if let Some(error) = &save_failed {
            self.note_save_failed(&lane, error);
        }
        // The judge runs after the row is terminal, so it can never delay the settle. It scores the
        // lane's original brief, not this run's prompt (a wake, resume or revive text has no
        // acceptance bullets). The brief is the first user message of the lane's transcript.
        let transcript = self
            .orch
            .borrow()
            .lane(&lane)
            .and_then(|row| row.transcript.clone());
        match transcript {
            Some(transcript) => judge_flags::spawn(judge_flags::Judging {
                orch: Rc::clone(&self.orch),
                agent_dir: self.agent_dir.clone(),
                cwd: cwd.clone(),
                archive_path: self.settings.get::<frank_settings::session_search::SessionSearchSettings>().archive_path.clone(),
                judge: self.settings.get::<JudgeSettings>().clone(),
                credentials: self
                    .generation
                    .setup
                    .global_only
                    .settings
                    .get::<JudgeSettings>()
                    .clone(),
                secrets: self.settings.get::<frank_settings::secrets::SecretsSettings>().clone(),
                lane: lane.clone(),
                transcript,
                settle: self.orch.borrow().lane(&lane).map_or(0, |row| row.settles),
                report: output
                    .clone()
                    .filter(|_| state == LaneState::Completed && !carried && posted.is_some()),
                sha: output
                    .as_deref()
                    .and_then(|text| frank_archive::claim_check::landing_claim(text, write)),
            }),
            None if state == LaneState::Completed
                && output.is_some()
                && self.settings.get::<JudgeSettings>().at_settle =>
            {
                eprintln!(
                    "frank-daemon: lane {lane} settle judge skipped: the lane has no transcript"
                );
            }
            None => {}
        }
        // The slot is back; the pool can take it while the rest of the settle bookkeeping runs.
        if state == LaneState::Failed && revive::is_provider_failure(cause) {
            self.settle_provider_failure(&lane, task.clone(), mail.as_ref(), holding);
        }
        let restarted = if restarting { self.revive_failed(&lane, task).await } else { None };
        // After the restart, so the pool's next dispatch sees the restarted lane holding the unit.
        super::refill::spawn_top_up(&self.clone());
        if let Some(mail) = &mail
            && state == LaneState::Failed
            && !blocked
        {
            let failed = error.as_deref().unwrap_or_default();
            let recipient = self.report_recipient(&lane, mail);
            match (&restarted, &spent_note) {
                (Some(new), _) => {
                    send_report_off_loop(
                        &mail.hub,
                        &mail.agent,
                        &recipient,
                        &format!("{lane} failed: {failed}; restarted as {new}"),
                        &lane,
                    )
                    .await;
                }
                // A posted report carries this note as its one message to the recipient; a report that is not
                // posted (a `task` child's) gets the note sent here. The root chat gets it once, when it differs.
                (None, Some(note)) => {
                    if !mail.post_report {
                        send_report_off_loop(&mail.hub, &mail.agent, &recipient, note, &lane).await;
                    }
                    let root = mail.hub.root();
                    if recipient != root {
                        send_report_off_loop(&mail.hub, &mail.agent, &root, note, &lane).await;
                    }
                }
                (None, None) if revive::is_provider_failure(cause) => {
                    send_report_off_loop(
                        &mail.hub,
                        &mail.agent,
                        &recipient,
                        &format!("{lane} failed: {failed}"),
                        &lane,
                    )
                    .await;
                }
                (None, None) => {}
            }
        }
        // A scheduled run's result is counted on its row; a restarted run hands the row to its restart.
        if self.schedules().is_last_lane(&lane) {
            let min_interval = self.schedule_min_interval_ms();
            match (&restarted, &state) {
                (Some(new), _) => self.schedules().retarget(&lane, new, min_interval).await,
                (None, LaneState::Completed) => {
                    self.schedules().settle_run(&lane, None, min_interval).await;
                }
                (None, LaneState::Failed) => {
                    self.schedules().settle_run(&lane, error.as_deref(), min_interval).await;
                }
                _ => {}
            }
        }
        if let Some(mail) = &mail {
            // A wake run can end in the second its first run did: that run's short report goes out before
            // this one is posted or the agent closes.
            self.send_waiting_reports(&mail.agent).await;
            let mut batched = false;
            if !carried {
                match (mail.post_report, mailed.as_deref()) {
                    (true, Some(text)) if !notice_only => {
                        batched = self.post_report(&lane, mail, text, !holding).await;
                    }
                    // A `task` child's report is collected by its `task` call, not posted, so the IRC tab
                    // notes it here; a posted report was already noted by the hub's delivery.
                    (false, Some(text)) => {
                        mail.hub.note(&mail.agent, &mail.owner, text, true, None);
                    }
                    _ => {}
                }
            }
            // A restart took this agent id over (the same hub id, bound before this settle): closing it would park
            // the restarted lane's row and refuse its mail.
            if !holding && !batched && restarted.is_none() {
                mail.hub.close_agent(&mail.agent);
            }
        }
        let counts = self.counts.borrow().get(&lane).cloned().unwrap_or_default();
        let model = self
            .orch
            .borrow()
            .lane(&lane)
            .and_then(|row| row.model.clone());
        let report = LaneReport {
            lane: lane.clone(),
            model,
            state,
            write,
            output: output.clone(),
            error,
            tokens: accum.tokens,
            cost_micros: accum.cost_micros(),
            turns: Some(counts.turns),
            tools: Some(counts.tools),
            last_tool: counts.last_tool.clone(),
            data: data_with_output(output.as_deref(), &counts.data),
            calls: self.collected_calls(&self.orch.borrow(), &lane),
            transcript: self
                .orch
                .borrow()
                .lane(&lane)
                .and_then(|row| row.transcript.clone()),
        };
        // A completed lane that holds children is not finished for its waiters: the hold sends the report.
        let mut held_report = None;
        if holding && report.state == LaneState::Completed {
            held_report = Some(report);
        } else if let Some(live) = self.live.borrow().get(&lane) {
            live.report.send_replace(Some(report));
        }
        if let Some(counts) = self.counts.borrow_mut().get_mut(&lane) {
            counts.calls.clear();
            counts.calls.shrink_to_fit();
        }
        self.cancel_settled_children(&lane, lane_chat.as_deref(), cancelled_or_failed);
        match lane_chat {
            Some(chat) if holding => {
                self.hold_for_children(&lane, chat, mail, workspace, cancelled_or_failed, held_report);
            }
            Some(chat) => {
                let ended = self.live.borrow_mut().remove(&lane);
                if let Some(live) = ended {
                    self.release_lane_host(&live);
                }
                self.orch.borrow_mut().set_hold(&lane, false);
                // The memory pass the teardown starts reads the lane id, so it is held until the teardown ends.
                let _lane_id = chat.lane_id_scope(&lane);
                chat.session_end().await;
                chat.release().await;
                chat.spawn_close_memory();
            }
            None => {
                let ended = self.live.borrow_mut().remove(&lane);
                if let Some(live) = ended {
                    self.release_lane_host(&live);
                }
                self.orch.borrow_mut().set_hold(&lane, false);
                if let Some(path) = &journal {
                    discard_journal(path);
                }
            }
        }
        crate::inbox::reconcile_lane(&self, &lane).await;
        self.raise_if_unread(&lane);
    }

    /// Whether a `task` child's result still reaches a turn of `lane`: it runs here, is held or waits
    /// for its resume, and nothing has cancelled it.
    /// The running helper children a budget-ended lane leaves, as `(id, label)`, and the successor the lane
    /// has, if any. With a successor they are reparented to it; without one each helper with a live chat is
    /// steered to save and finish. Nothing is cancelled, and no helper is left unnamed.
    fn hand_over_helpers(&self, lane: &str) -> (Vec<(String, Option<String>)>, Option<String>) {
        let successor = self.orch.borrow().successor_anywhere(lane);
        let helpers: Vec<(String, Option<String>)> = self
            .orch
            .borrow()
            .children_of(lane)
            .into_iter()
            .filter(|row| row.state == LaneState::Running)
            .map(|row| (row.id.clone(), row.label.clone()))
            .collect();
        match &successor {
            Some(next) => {
                for (id, _) in &helpers {
                    self.orch.borrow_mut().reparent(id, next);
                }
            }
            None => {
                let text = format!("your parent lane {lane} ended on its budget: save and finish - commit and push what you have, then yield a hand-over that says what is done and what is left");
                for (id, _) in &helpers {
                    let chat = self.live.borrow().get(id).and_then(|live| live.chat.clone());
                    if let Some(chat) = chat
                        && let Err(error) = chat.steer(&text)
                    {
                        eprintln!("frank-daemon: lane {id}: helper steer not queued: {error}");
                    }
                }
            }
        }
        (helpers, successor)
    }

    /// A lane whose chat is built takes over the running helpers of the budget-ended lane it replaces: the
    /// lane its row names as `revived_from`, or one that shares its transcript. Those helpers are reparented
    /// to this lane. Settled children stay where they are.
    fn adopt_helpers(&self, lane: &str) {
        let mut orch = self.orch.borrow_mut();
        let Some(own) = orch.lane(lane) else { return };
        let predecessors: Vec<String> = orch
            .roster()
            .into_iter()
            .filter(|row| row.state == LaneState::Budget && row.id != lane)
            .filter(|row| {
                own.revived_from.as_deref() == Some(row.id.as_str())
                    || (row.transcript.is_some() && row.transcript == own.transcript)
            })
            .map(|row| row.id.clone())
            .collect();
        let helpers: Vec<String> = predecessors
            .iter()
            .flat_map(|predecessor| {
                orch.children_of(predecessor)
                    .into_iter()
                    .filter(|child| child.state == LaneState::Running)
                    .map(|child| child.id.clone())
                    .collect::<Vec<_>>()
            })
            .collect();
        for helper in &helpers {
            orch.reparent(helper, lane);
        }
    }

    pub(crate) fn takes_child_results(&self, lane: &str) -> bool {
        self.resume_queue.borrow().contains_key(lane)
            || self.live.borrow().get(lane).is_some_and(|live| {
                !live.cancel.is_cancelled() && !live.hold.as_ref().is_some_and(|hold| hold.stopped)
            })
    }

    /// Raises the quiet inbox items of `lane`'s children once no turn of it takes their results.
    fn raise_if_unread(&self, lane: &str) {
        if !self.takes_child_results(lane) {
            crate::inbox::parent_ended(lane);
        }
    }

    /// Makes `send` refuse `lane` as not running, and its hub agent `mail` take no more mail, for a lane whose
    /// chat no turn reads again. `held` stays unset, so this stopped hold keeps nothing and nothing wakes it.
    fn refuse_steers(&self, lane: &str, mail: Option<(&Hub, &str)>) {
        if let Some((hub, agent)) = mail {
            hub.set_state(agent, AgentState::Finishing);
        }
        let id = self.next_hold.get();
        self.next_hold.set(id.wrapping_add(1));
        if let Some(entry) = self.live.borrow_mut().get_mut(lane) {
            entry.hold = Some(Hold { id, mail: None, workspace: None, stopped: true });
        }
    }

    /// Keeps a finished lane's chat alive while the children it started still run or their
    /// results are undelivered. When a child settles with nothing else running, the hold starts
    /// the wake run that delivers the result; when everything has drained it releases and closes
    /// the chat and drops the lane's live entry, retiring the worktree it kept. The poll stops
    /// early once this task no longer owns the hold: a wake, a cancel, or a successor's own
    /// hold took it, taking the teardown and the sweep with it.
    pub(super) fn hold_for_children(
        self: &Rc<Self>,
        lane: &str,
        chat: Rc<Chat>,
        mail: Option<LaneMail>,
        workspace: Option<LaneWorkspace>,
        cancelled: bool,
        held_report: Option<LaneReport>,
    ) {
        // The hold's identity is minted before it enters the entry, so the task below is
        // spawned already knowing which hold is its own. A cancel or a wake's take removes
        // it, and a successor's own hold carries a different id; either ends this task's
        // ownership whatever `held` and the chat say.
        let hold_id = self.next_hold.get();
        self.next_hold.set(hold_id.wrapping_add(1));
        let mut sender = None;
        let mailbox = self.open_hold_mail(mail.as_ref(), cancelled);
        {
            let mut live = self.live.borrow_mut();
            if let Some(entry) = live.get_mut(lane) {
                sender = Some(entry.report.clone());
                entry.held = true;
                self.orch.borrow_mut().set_hold(lane, true);
                entry.hold = Some(Hold {
                    id: hold_id,
                    mail,
                    workspace,
                    stopped: cancelled,
                });
            }
        }
        let runtime = Rc::clone(self);
        let lane = lane.to_owned();
        let held_report = sender.zip(held_report).map(|(sender, report)| HeldReport {
            runtime: Rc::clone(self),
            lane: lane.clone(),
            hold_id,
            sender,
            report: Some(report),
        });
        crate::slow_step::spawn_named("turn_hold", async move {
            // Declared first so it drops last: after the teardown and the leftover commit.
            let mut held_report = held_report;
            let child_reap_poll = Duration::from_millis(
                runtime
                    .settings()
                    .get::<LanesSettings>()
                    .child_reap_poll_ms
                    .max(1),
            );
            let mut settled = chat.child_settled_watch();
            let mut clear = holding::HoldClear::new(&runtime, &lane, &chat, hold_id);
            let hold_grace = Duration::from_millis(
                runtime
                    .settings()
                    .get::<frank_settings::bash::BashSettings>()
                    .kill_grace_ms,
            );
            let still_held = || {
                runtime.live.borrow().get(&lane).is_some_and(|live| {
                    live.held
                        && live
                            .chat
                            .as_ref()
                            .is_some_and(|held| Rc::ptr_eq(held, &chat))
                })
            };
            // The task owns the hold only while the entry still carries this hold's id. A
            // wake takes the hold out of the entry the moment it re-arms the lane, before the
            // successor's converse runs or clears `held`; a cancel takes it too, and sweeps
            // from its own teardown. A successor's own hold carries a different id, so the
            // old task cannot tell a re-held same-chat entry from its own by chat and `held`
            // alone. When ownership is gone the successor's settle or hold (or the cancel's
            // teardown) sweeps and retires the entry, so this task must do neither.
            let owns_hold = || {
                runtime.live.borrow().get(&lane).is_some_and(|live| {
                    live.hold
                        .as_ref()
                        .is_some_and(|hold| hold.id == hold_id)
                })
            };
            loop {
                // The inbox is read on a blocking thread, before the state below is read.
                let unread = match &mailbox {
                    Some(mailbox)
                        if !cancelled && chat.running_children() == 0 && chat.pending_completions() == 0 =>
                    {
                        let unread = mailbox.unpointed_off_loop().await;
                        // A wake or a cancel during the read took the hold.
                        if !still_held() || !owns_hold() {
                            return;
                        }
                        unread
                    }
                    _ => Vec::new(),
                };
                let paused = crate::admission::pause_refusal(&runtime.daemon_dir).is_some();
                // The children and their descendants share this worktree: the hold waits until no
                // child lane is still active and no descendant run is still in the live map.
                let live_ids: Vec<String> = runtime.live.borrow().keys().cloned().collect();
                let still = children_busy(&runtime.orch.borrow(), &lane, &chat, &live_ids);
                // With no child running or undelivered, only this hold reads the lane's mail and queued text: a
                // descendant's report, a `hub send` or a `send` made while the turn settled wakes it here.
                let idle = !paused && chat.running_children() == 0 && chat.pending_completions() == 0;
                let mut unread_wake = (idle && !cancelled)
                    .then(|| {
                        let mail = mailbox.as_ref().map(|mailbox| (mailbox, unread.as_slice()));
                        runtime.wake_for_unread(&lane, &chat, mail)
                    })
                    .flatten();
                // Mail or text a refused wake left, or a report not sent yet, keeps the hold for another poll.
                let batched = || mailbox.as_ref().is_some_and(|mailbox| runtime.report_batched(mailbox));
                // A paused daemon starts no wake: text a `send` queued before the pause, or unread mail, keeps the
                // hold, and the first poll after the resume wakes the lane for it.
                let mut owed = unread_wake.is_some()
                    || batched()
                    || (paused && !cancelled && (!chat.queued_texts().0.is_empty() || !unread.is_empty()));
                let step = hold_step(chat.running_children(), chat.pending_completions(), paused);
                // Before the hold ends, its agent takes no more mail, so a later send is refused. One last look
                // then finds what arrived before that; a paused daemon starts no wake, so that mail keeps the hold.
                if step == HoldStep::End && !still && !owed && !cancelled {
                    if let Some(mailbox) = &mailbox {
                        mailbox.set_state(AgentState::Finishing);
                    }
                    if !paused {
                        // Once per hold, and read here: nothing may run between this read and the end.
                        let unread = mailbox.as_ref().map(|mailbox| (mailbox, mailbox.unpointed()));
                        let mail = unread.as_ref().map(|(mailbox, unread)| (*mailbox, unread.as_slice()));
                        unread_wake = runtime.wake_for_unread(&lane, &chat, mail);
                        owed = unread_wake.is_some() || batched();
                    } else {
                        owed = mailbox.as_ref().is_some_and(|mailbox| !mailbox.unpointed().is_empty());
                    }
                    if owed && let Some(mailbox) = &mailbox {
                        mailbox.set_state(AgentState::Running);
                    }
                }
                if unread_wake == Some(true) {
                    clear.armed = false;
                    if let Some(held) = &mut held_report {
                        held.report = None;
                    }
                    return;
                }
                match step {
                    HoldStep::End if !still && !owed => break,
                    // A cancelled lane wakes no run: its children's results are not delivered.
                    HoldStep::Wake if cancelled => {
                        if !still {
                            break;
                        }
                    }
                    HoldStep::Wake => {
                        // A child settled and its result is undelivered: the wake run delivers
                        // it and takes the hold over. A wake the daemon cannot start now is
                        // retried on the next poll, once the hold is still ours.
                        if let Err(error) = runtime.wake_lane(&lane) {
                            eprintln!("frank-daemon: lane {lane} hold wake not started: {error}");
                            tokio::time::sleep(child_reap_poll).await;
                            if !still_held() || !owns_hold() {
                                runtime.raise_if_unread(&lane);
                                return;
                            }
                            continue;
                        }
                        clear.armed = false; // the wake run's converse clears `held` itself
                        if let Some(held) = &mut held_report {
                            held.report = None; // and its settle sends the report
                        }
                        return;
                    }
                    HoldStep::End | HoldStep::Wait => {}
                }
                tokio::select! {
                    () = tokio::time::sleep(child_reap_poll) => {},
                    _ = settled.changed() => {},
                }
                if !still_held() || !owns_hold() {
                    runtime.raise_if_unread(&lane);
                    return;
                }
            }
            // The loop ended after a wake took the hold or a cancel freed it: the successor
            // owns the entry, the chat and the processes now (or the cancel's teardown does),
            // so teardown must not remove or sweep them.
            if !owns_hold() {
                runtime.raise_if_unread(&lane);
                return;
            }
            // The entry leaves the live map before the teardown awaits, as the non-holding path does:
            // a cancel or a steer that lands during them finds no lane and no hold to act on.
            let hold = runtime
                .live
                .borrow_mut()
                .remove(&lane)
                .and_then(|entry| entry.hold);
            runtime.orch.borrow_mut().set_hold(&lane, false);
            runtime.forget_queued(&lane);
            runtime.raise_if_unread(&lane);
            // The hold ends without a wake, so nothing else stops the lane's processes. This runs before the
            // workspace is retired below.
            sweep_lane(runtime.lane_scope(), lane.clone(), hold_grace).await;
            // The memory pass the teardown starts reads the lane id, so it is held until the teardown ends.
            let _lane_id = chat.lane_id_scope(&lane);
            chat.session_end().await;
            chat.release().await;
            chat.spawn_close_memory();
            drop(chat);
            if let Some(hold) = hold {
                // The hold ends without a wake: the hub agent it kept goes with it, and the
                // worktree that outlived the run for the children is retired.
                if let Some(mail) = hold.mail {
                    runtime.send_waiting_reports(&mail.agent).await;
                    mail.hub.close_agent(&mail.agent);
                }
                // The children wrote into the worktree after the settle's commit: commit that too.
                let settle =
                    crate::lane_workspace::Settle::of(runtime.settings().get::<LanesSettings>());
                let (mut workspace, saved, saved_on_wip, save_failed) = match hold.workspace {
                    Some(workspace) => {
                        commit_leftovers_off_loop(&lane, workspace, settle).await
                    }
                    None => (None, None, false, None),
                };
                if let Some(commit) = &saved {
                    runtime.note_saved(&lane, commit, saved_on_wip);
                }
                if let Some(error) = &save_failed {
                    runtime.note_save_failed(&lane, error);
                }
                settle::keep_if_revivable(
                    &runtime.orch.borrow(),
                    &lane,
                    workspace.as_mut(),
                    &runtime.settings().get::<frank_settings::gate::GateSettings>().scratch_root,
                );
            }
        });
    }

    /// Puts the model `lane` was pinned to while it waited in place of the one its launch carried, with no
    /// chain beside it, and the level the pin left on the row. A lane that ran before and keeps its model
    /// keeps its session's level.
    pub(super) fn take_move(
        &self,
        lane: &str,
        model: &mut Option<String>,
        chain: &mut Vec<String>,
        thinking: &mut Option<ThinkingLevel>,
    ) {
        let orch = self.orch.borrow();
        let Some(row) = orch.lane(lane).filter(|row| {
            row.launch_model.is_some() && (row.launch_model != *model || row.transcript.is_none())
        }) else {
            return;
        };
        if row.launch_model != *model {
            model.clone_from(&row.launch_model);
            chain.clear();
        }
        *thinking = row
            .thinking
            .as_deref()
            .and_then(ThinkingLevel::from_name)
            .or(*thinking);
    }

    /// Build the lane's chat, run its task to the end, and say what the turn produced.
    pub(super) async fn converse(
        self: &Rc<Self>,
        run: &mut Converse<'_>,
    ) -> anyhow::Result<Option<String>> {
        let Converse {
            lane,
            task,
            seat,
            model,
            queued_at_ms,
            chain,
            profile,
            trust,
            thinking,
            approval_mode,
            approval_target,
            cwd,
            transcripts,
            lane_folder,
            cancel,
            accum,
            chat: chat_slot,
            leaf_before,
            shell,
            lane_index,
            mount,
            resume,
            rerun_waits,
            board_parent,
            context: job_context,
            tools,
            jobs_journal,
            delegation,
            budget: caps,
            ready,
            provider_slot,
            first_stop,
            start_head,
        } = run;
        let lane = *lane;
        let provider_slot = &*provider_slot;
        let release = || provider_slot.release();
        let requester = self
            .orch
            .borrow()
            .lane(lane)
            .and_then(|row| row.label.clone())
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| lane.to_owned());
        // A read-only lane (its row's `write` is false) that is not resumed runs as a `frank -p` child
        // when `lanes.workerProcess` is on. A resumed lane's history is in its session file, which the
        // child cannot read, so it keeps the in-process path. The child lane has no chat, so this
        // returns before the chat is built or held.
        if self.settings.get::<LanesSettings>().worker_process
            && resume.is_none()
            // A lane carrying a chain or routes runs in-process: a `-p` child resolves its own route and
            // level.
            && chain.is_empty()
            && self.orch.borrow().lane(lane).is_some_and(|row| !row.write && row.role_routes.is_empty())
            // A `-p` child cannot swap models.
            && self.live.borrow().get(lane).is_none_or(|live| live.step.is_none())
        {
            // The child is started here, so the spawner's `ready` is answered before the run, as the
            // chat path does once its send starts.
            if let Some(ready) = ready.take() {
                let _ = ready.send(Ok(()));
            }
            let session_dir = self.generation().setup.sessions_root(None)?;
            let stamp = || {
                if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
                    counts.last_event_at = Some(now_ms());
                }
            };
            return worker_process::run(
                worker_process::Turn {
                    approval_mode: *approval_mode,
                    approvals: approval_target.as_ref().map(|target| (target, requester.as_str())),
                    cwd,
                    session_dir: &session_dir,
                    model: *model,
                    task,
                    context: job_context.as_deref(),
                    max_wall: caps.wall_secs.map(Duration::from_secs),
                    shell: shell.as_ref(),
                },
                cancel,
                accum,
                &stamp,
            )
            .await;
        }
        let depth = self.real_depth(lane);
        let gate_handoff = self.gate_handoff(lane);
        let result_check = self.result_check(lane);
        let spawner: Rc<dyn LaneSpawner> = Rc::new(LaneChildren {
            runtime: Rc::clone(self),
            lane: lane.to_owned(),
        });
        // Set for the wake of a lane held again after a restart, which has no chat yet.
        let mut restart_wake = false;
        let held: Option<Rc<Chat>> = {
            let mut live = self.live.borrow_mut();
            match live.get_mut(lane) {
                Some(lane_live) if lane_live.held => {
                    // The lane's last run ended with children running, so the hold kept the
                    // chat. This run continues it: the steers and the children's completions
                    // queued on it since are this run's turns, and the session carries the
                    // child calls the hold's runs journaled in the meantime.
                    lane_live.held = false;
                    self.orch.borrow_mut().set_hold(lane, false);
                    restart_wake = lane_live.chat.is_none();
                    lane_live.chat.clone()
                }
                _ => None,
            }
        };
        let chat = if let Some(held) = &held {
            Rc::clone(held)
        } else {
            // The brief a read-only lane's `# Target` paths come from. A resumed lane's `task` is the
            // text of the resumed turn, so its launch brief is read from the session it resumes. The parse
            // runs on a blocking thread: every lane a restart resumes reads its own file at once.
            let original = match *resume {
                Some(path) => {
                    let path = path.to_path_buf();
                    tokio::task::spawn_blocking(move || {
                        SessionManager::open_read_only(&path)?.original_brief()
                    })
                    .await??
                }
                None => None,
            };
            let brief = original.as_deref().unwrap_or(*task);
            // A resumed lane takes the same (cwd, profile) generation as a fresh one, so its build reuses
            // the products the generation already holds instead of reading them again.
            let host = Some(
                self.host_shared_off_thread(cwd, profile.as_deref(), *trust)
                    .await?,
            );
            let chat = Rc::new(
                Chat::new_lane(
                    Some(cwd),
                    transcripts,
                    *model,
                    chain,
                    *profile,
                    *trust,
                    *thinking,
                    Some(seat),
                    depth,
                    // A lane no `task` call spawned indexes its calls under its own lane id, the
                    // id its `lane_runs` row carries, so its cost is not left unattributed.
                    (*lane_index).or(Some(lane)),
                    self.recorded_trigger(lane),
                    *queued_at_ms,
                    spawner,
                    chat_theme::default_task_look()?,
                    Some(Rc::clone(shell)),
                    mount.clone(),
                    *resume,
                    Some((board_parent.to_owned(), lane.to_owned())),
                    job_context.as_deref(),
                    jobs_journal.clone(),
                    tools.as_deref(),
                    brief,
                    *delegation,
                    *caps,
                    gate_handoff,
                    result_check,
                    host,
                    *approval_mode,
                    approval_target.clone(),
                    &requester,
                    start_head.clone(),
                    lane_folder.clone(),
                )
                .await?,
            );
            self.attach(lane, Rc::clone(&chat));
            // A move made while the chat was built is on the row only.
            let (mut pinned, mut level) = (model.map(str::to_owned), *thinking);
            self.take_move(lane, &mut pinned, &mut Vec::new(), &mut level);
            if let Some(pinned) =
                pinned.filter(|pinned| Some(pinned.as_str()) != *model || level != *thinking)
            {
                let (from, to) = self
                    .switch_model(lane, &chat, &pinned, level, true)
                    .await
                    .map_err(anyhow::Error::msg)?;
                chat.log_manual_swap(&from, &to);
            }
            // A resumed session's ledger names children the rebuilt chat no longer holds; re-follow them
            // so a lane that is itself a parent gets their results.
            if resume.is_some() {
                chat.readopt_children()?;
            }
            self.adopt_helpers(lane);
            chat
        };
        if restart_wake && let Some(mount) = mount.as_ref() {
            self.point_at_mail(lane, &chat, &mount.hub, &mount.agent).await;
        }
        // The chat holds the transcript's lease now, so a restart's hold on it goes.
        self.launch_holds.borrow_mut().remove(lane);
        // The revive that launched this lane waits on this: its first run has a chat to continue.
        if let Some(ready) = ready.take() {
            let _ = ready.send(Ok(()));
        }
        **chat_slot = Some(Rc::clone(&chat));
        self.orch
            .borrow_mut()
            .set_model(lane, format!("{}/{}", chat.provider(), chat.model_id()));
        self.orch
            .borrow_mut()
            .set_thinking(lane, effective_thinking(&chat));
        if let Some(file) = chat.session_file() {
            self.orch.borrow_mut().set_transcript(lane, file);
        }
        let spend = chat.budget();
        let run_cancel = cancel.child_token();
        let running = Arc::new(AtomicBool::new(true));
        // Armed for a lane with no wall cap too: `frank lane budget` may set one while it runs.
        let wall = {
            let grace =
                Duration::from_secs(self.settings().get::<LanesSettings>().budget_grace_secs);
            // A weak handle: the timer must not keep a settled lane's chat alive until its deadline.
            let warn_chat = Rc::downgrade(&chat);
            let warn_lane = lane.to_owned();
            let runtime = Rc::downgrade(self);
            budget::watch_wall(
                spend.clone(),
                chat.watch_lane_wall_secs(),
                grace,
                &run_cancel,
                Arc::clone(&running),
                move || {
                    let (Some(warn_chat), Some(runtime)) = (warn_chat.upgrade(), runtime.upgrade())
                    else {
                        return false;
                    };
                    let axis = budget::SpentKind::Wall.as_str();
                    match warn_chat.steer(&budget::grace_message(axis)) {
                        Ok(_) => {
                            if let Some(counts) = runtime.counts.borrow_mut().get_mut(&warn_lane) {
                                counts.budget_warned.insert(axis);
                            }
                            true
                        }
                        Err(error) => {
                            eprintln!(
                                "frank-daemon: lane {warn_lane}: budget warning not queued: {error}"
                            );
                            false
                        }
                    }
                },
            )
        };
        // A warning still queued when the turn it went into ends was never read: it is dropped, so
        // it cannot reach a later turn of this lane (a wake or a nudge). The tool-call and cost
        // warnings are listed whether or not one was sent, since `clear_queued` skips a text the
        // queue does not hold.
        // It also tells the inbox how the turn ended. `sent_whole` covers the send and its reply; a cancel or a
        // spent budget that cut the turn off is read here.
        let after_turn = |sent_whole: bool| {
            let normal = sent_whole && !run_cancel.is_cancelled() && spend.spent().is_none();
            crate::inbox::parent_turn_ended(lane, &chat, normal);
            let mut warnings = vec![
                budget::grace_message(budget::SpentKind::ToolCalls.as_str()),
                budget::grace_message(super::spend::COST_AXIS),
                budget::RAISED_MESSAGE.to_owned(),
            ];
            if wall.warned() {
                warnings.push(budget::grace_message(budget::SpentKind::Wall.as_str()));
            }
            chat.clear_queued(&warnings, &[]);
        };
        // The chat's `Budget` counts tool calls and requests; nothing in it counts tokens or price,
        // so after each reply lands the sink reads the lane's row and stops the run the way the wall
        // timer does. `spent_cap` words the end.
        let mut spent_cap: Option<&'static str> = None;
        // The lane's open model request is metered on its counts; the chat's stream stamps it on the
        // request's ledger while the sends below run.
        if let Some(counts) = self.counts.borrow().get(lane) {
            chat.set_inflight(Some(counts.inflight.clone()));
        }
        // Cleared when this turn returns, on every exit, so the chat carries no id between turns.
        let _lane_id = chat.lane_id_scope(lane);
        // A model call that runs out of retries on a dropped network waits here, in the provider outage, instead
        // of failing the lane; the probe that outage sends wakes it.
        chat.set_outage_wait(self.step_outage_wait(lane));
        chat.set_step_models(self.step_pair(lane));
        chat.set_request_hold(Some(provider_slot.request_hold()));
        // A resumed lane waits for the job of a foreground bash call the restart cut (bounded by
        // `lanes.yieldJobWaitSecs`) before `cut_tool_results` reads it, so a long foreground command
        // settles instead of being killed by `stop_running()` at run end. Background jobs do not hold
        // the first request. A cut wait does with `rerun_waits`: the send below runs it again first.
        let (mut cut_messages, mut cut_waits, mut cut_jobs) = (Vec::new(), Vec::new(), Vec::new());
        if resume.is_some() {
            let bound = self.settings().get::<LanesSettings>().yield_job_wait_secs;
            let history = chat.history_once()?;
            for job_id in crate::registry::cut_foreground_jobs(&chat, &history) {
                release();
                eprintln!("frank-daemon: lane {lane} waits for job {job_id}, a foreground command the restart cut");
                let _ = if bound > 0 { chat.jobs().settle_within(&job_id, bound as f64, &run_cancel).await }
                    else { chat.jobs().settle_until(&job_id, &run_cancel).await };
                if run_cancel.is_cancelled() { break; }
            }
            let cut = crate::registry::Registry::cut_tool_results(
                &chat, &history, &self.generation().setup.app.text_table.common, self.previous_ran.as_ref(), &run_cancel, *rerun_waits,
            ).await;
            (cut_messages, cut_waits, cut_jobs) = (cut.results, cut.waits, cut.settled_jobs);
        }
        **leaf_before = chat.leaf_id();
        for job_id in cut_jobs {
            frank_tools::jobs::resumed_mark_reported(chat.jobs(), &job_id);
        }
        // The background jobs that survived the restart. A run's end stops every job, so a resumed
        // run that was not restarted (a revive, a rework round) has none.
        let survivors: Vec<String> = if resume.is_some() {
            chat.jobs()
                .summaries()
                .into_iter()
                .filter(|j| j.running && j.mode.is_none())
                .map(|j| j.id)
                .collect()
        } else {
            Vec::new()
        };
        let survivors_running = || {
            chat.jobs()
                .summaries()
                .iter()
                .any(|j| j.running && survivors.contains(&j.id))
        };
        // A held lane runs again here, possibly with a review verdict to act on.
        self.make_step(lane).await;
        let mut waitless = self.step_is(lane, Step::Down);
        // A send may call the provider before its first request's hold (a compaction), so each one
        // takes the permit back first.
        provider_slot::retake(provider_slot, &run_cancel).await;
        let mut sent = {
            let _sending = Sending::begin(self, lane);
            let mut sink = |event: AgentEvent| {
                provider_slot.release_on_wait(&chat, &event);
                self.on_lane_event(lane, &chat, accum, &mut spent_cap, &run_cancel, &event);
            };
            if cut_messages.is_empty() && cut_waits.is_empty() {
                chat.send_from(PromptSource::LaneBrief, task, &run_cancel, &mut sink)
                    .await
            } else {
                cut_messages.push(Message::User(UserMessage {
                    content: UserMessageContent::Text(task.to_owned()),
                    timestamp: now_ms(),
                }));
                chat.send_resumed(cut_messages, cut_waits, &run_cancel, &mut sink)
                    .await
            }
        };
        after_turn(sent.is_ok() && accum.stop_error.is_none() && spent_cap.is_none());
        // A route that fell back ended on a row other than the one the chat started on, so the
        // lane's row names the row that answered it rather than the one it was spawned with.
        self.orch
            .borrow_mut()
            .set_model(lane, format!("{}/{}", chat.provider(), chat.model_id()));
        self.orch
            .borrow_mut()
            .set_thinking(lane, effective_thinking(&chat));
        // A turn that ends with children running, or their results undelivered, is not done. A yield
        // seat waits here: the last child's settle, or a result that has waited
        // `lanes.childResultWaitSecs` while other children run, starts the next turn with every
        // undelivered result, and a queued steer starts one at once. The child is not
        // cancelled and the row stays running. A plain background job ends with the lane too, so the seat waits for those as well, bounded by
        // `lanes.yieldJobWaitSecs`: a job past the bound is stopped and its output reaches the lane
        //. Once nothing is outstanding, a seat whose first stop's text is already a report
        // (`first_stop_report`) is done; any other seat that has not yielded gets a nudge: up to
        // `lanes.yieldNudges` nudges in total (default 2), each quoting its last text, and further
        // nudges only after new tool calls, up to `lanes.yieldNudgeRearms` more. A nudge turn that
        // spawns children waits the same way. A stop error, a yield abort, a spent budget and a
        // cancel all end the lane without the nudge. A seat whose yield still owes its todo list waits
        // here for its children too, so nothing is delivered before its settle judges that yield once
        // more. Any other seat that yielded, or has no `yield`, keeps the hold at the run's tail. A
        // resumed lane with no `yield` waits here only for the jobs that survived the restart: the restart no longer holds its first request for them, and the run's
        // end would stop them. A job this turn starts does not hold it once those are delivered. A job
        // that ended after the turn's last drain (during a Stop hook) is still owed, so it wakes the
        // lane once, seat with `yield` or not.
        let yield_offered = chat.tool_names().iter().any(|name| name == "yield");
        let mut settled_watch = chat.child_settled_watch();
        let child_reap_poll = Duration::from_millis(
            self.settings()
                .get::<LanesSettings>()
                .child_reap_poll_ms
                .max(1),
        );
        let yield_nudges = self.settings().get::<LanesSettings>().yield_nudges;
        let mut nudges: u32 = 0;
        let rearm_budget = self.settings().get::<LanesSettings>().yield_nudge_rearms;
        let mut remaining_rearms = rearm_budget;
        let mut last_nudge_tools: Option<u64> = None;
        // The wait for children and jobs emits no event, so the lane counts as in flight until it ends.
        if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
            counts.in_flight += 1;
            counts.held = true;
        }
        // Goes round again only when the cheap model failed and the seat's own model took over, or to
        // repeat a send that failed without an outage wait.
        loop {
            // When this wait first saw an undelivered child result. Every send delivers them all.
            let mut result_waits_since: Option<Instant> = None;
            // What ran when the lane's row was last told what it is held for (`note_hold`).
            let mut held_for = None;
            loop {
                // An ended job whose output is still being read counts as running until it lands.
                if !yield_offered {
                    tokio::select! {
                        () = run_cancel.cancelled() => {}
                        () = chat.jobs().reads_landed() => {}
                    }
                }
                if !((yield_offered || !survivors.is_empty() || chat.jobs_plain_work().1 > 0)
                    && sent.is_ok()
                    && spent_cap.is_none()
                    && spend.spent().is_none()
                    && !cancel.is_cancelled()
                    && !run_cancel.is_cancelled()
                    && accum.stop_error.is_none())
                {
                    break;
                }
                // A submitted yield is never nudged again, even when later tool calls cleared its data.
                if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
                    counts.restore_submitted();
                }
                let counts = self.counts.borrow().get(lane).cloned();
                if counts
                    .as_ref()
                    .is_some_and(|counts| counts.yield_abort.is_some())
                {
                    break;
                }
                // The todo reminder accepts a hand-in unjudged while children or jobs run, so it is judged here,
                // once after each turn: the check may run git. A delivered one owes nothing more.
                let owes = match &counts {
                    Some(Counts { data: Some(report), settled_output: None, hand_in_owes, .. }) => {
                        match hand_in_owes {
                            Some(owes) => *owes,
                            None => {
                                let owes = !matches!(chat.owed_todos(report).await, Ok(None));
                                if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
                                    counts.hand_in_owes = Some(owes);
                                }
                                owes
                            }
                        }
                    }
                    _ => false,
                };
                let children_outstanding = chat.running_children() > 0 || chat.pending_completions() > 0;
                // An accepted yield that owes nothing ends the lane's children hold, but not its plain jobs: a job
                // the lane started keeps the lane open until it settles, bounded by `lanes.yieldJobWaitSecs`, or the
                // settle stops it with the lane. Before this, an accepted yield broke out at once.
                let yielded = counts.as_ref().is_some_and(|counts| counts.data.is_some())
                    && !(owes && children_outstanding);
                let (jobs_running, jobs_undelivered, oldest_job_secs) = chat.jobs_plain_work();
                if yielded && jobs_running == 0 && jobs_undelivered == 0 {
                    break;
                }
                // Running is read before undelivered, so a job settling between the two is still woken for.
                if !yield_offered && !survivors_running() && chat.jobs_plain_work().1 == 0 {
                    break;
                }
                if (yield_offered && !yielded && children_outstanding)
                    || jobs_running > 0
                    || jobs_undelivered > 0
                {
                    // Each plain job is bounded by its own age, so a job a wake turn starts is not cut short
                    // by the age of one that ended before it. A job past the bound is stopped; the wake turn
                    // below delivers its output to the lane, which carries on.
                    let limit = self.settings().get::<LanesSettings>().yield_job_wait_secs;
                    if limit > 0
                        && oldest_job_secs >= limit
                        && let Err(error) = chat.jobs().stop_older_than(limit).await
                    {
                        eprintln!(
                            "frank-daemon: lane {lane} jobs past lanes.yieldJobWaitSecs not stopped: {error:#}"
                        );
                    }
                    release();
                    self.note_hold(lane, &chat, yield_offered && !yielded && children_outstanding, &mut held_for);
                    tokio::select! {
                        () = tokio::time::sleep(child_reap_poll) => {},
                        _ = settled_watch.changed() => {},
                        () = run_cancel.cancelled() => break,
                    }
                    let (_, jobs_undelivered, _) = chat.jobs_plain_work();
                    // Running is read before pending, so the last child's settle between the two still wakes.
                    let children_running = chat.running_children() > 0;
                    let results_due = !yielded && chat.pending_completions() > 0 && {
                        let since = *result_waits_since.get_or_insert_with(Instant::now);
                        let wait = self.settings().get::<LanesSettings>().child_result_wait_secs;
                        !children_running || (wait > 0 && since.elapsed().as_secs() >= wait)
                    };
                    let other_wake = !chat.queued_texts().0.is_empty() || jobs_undelivered > 0;
                    if other_wake || results_due {
                        result_waits_since = None;
                        held_for = None;
                        self.set_hold(lane, None);
                        let wake = if children_running && !other_wake { RESULTS_WAKE } else { WAKE };
                        self.make_step(lane).await;
                        waitless = self.step_is(lane, Step::Down);
                        provider_slot::retake(provider_slot, &run_cancel).await;
                        sent = {
                            let _sending = Sending::begin(self, lane);
                            let mut sink = |event: AgentEvent| {
                                provider_slot.release_on_wait(&chat, &event);
                                self.on_lane_event(
                                    lane,
                                    &chat,
                                    accum,
                                    &mut spent_cap,
                                    &run_cancel,
                                    &event,
                                );
                            };
                            chat.send_from(PromptSource::Wake, wake, &run_cancel, &mut sink)
                                .await
                        };
                        after_turn(sent.is_ok() && accum.stop_error.is_none() && spent_cap.is_none());
                        self.orch
                            .borrow_mut()
                            .set_thinking(lane, effective_thinking(&chat));
                    }
                    continue;
                }
                held_for = None;
                self.set_hold(lane, None);
                // A seat whose last text is its verdict line has already given its verdict: no nudge. While its job
                // still owes its todo list, that text fails the lane, so its seat is nudged to hand in.
                let owes_todos = !matches!(
                    chat.owed_todos(&serde_json::Value::from(accum.last_text.as_str())).await,
                    Ok(None)
                );
                if !yield_offered
                    || (!owes_todos && frank_session::session::ends_with_verdict(&accum.last_text))
                {
                    break;
                }
                // A first stop whose text is already the report is taken as it, with no nudge. A stepped-down
                // lane's stop drives a step up, a delivered lane's new text would be dropped by the settle, and
                // a queued message reaches the lane only with a next turn, so none of those is taken here. Open
                // items take the nudge first when reminders are off (a `BLOCKED` text).
                if nudges == 0
                    && !self.step_is(lane, Step::Down)
                    && counts.as_ref().is_none_or(|counts| counts.settled_output.is_none())
                    && !owes_todos
                    && (chat.todo_reminders_on() || chat.open_todos().is_empty())
                    && chat.queued_texts().0.is_empty()
                    && !self.holding_children(lane, chat_slot)
                    && let Some(text) = self
                        .first_stop_report(
                            lane,
                            chat.session_file().as_deref(),
                            &accum.last_text,
                            cwd,
                            *profile,
                            *trust,
                            task,
                            chat.tool_names()
                                .iter()
                                .any(|name| name == frank_tools_lanes::tools::task::NAME.as_str()),
                        )
                        .await
                    // A steer sent while the text was checked needs the next turn too.
                    && chat.queued_texts().0.is_empty()
                {
                    **first_stop = Some(text);
                    break;
                }
                let tools_now = counts.as_ref().map_or(0, |c| c.tools);
                let is_renudge = nudges > 0;
                if nudges >= yield_nudges
                    || (is_renudge && tools_now <= last_nudge_tools.unwrap_or(0))
                    || (is_renudge && remaining_rearms == 0)
                {
                    break;
                }
                if is_renudge {
                    remaining_rearms -= 1;
                }
                nudges += 1;
                last_nudge_tools = Some(tools_now);
                let attempt = u64::from(rearm_budget - remaining_rearms) + 1;
                eprintln!("frank-daemon: lane {lane} yield-nudge attempt={attempt} tools={tools_now} remaining_rearms={remaining_rearms}");
                let mut nudge = yield_nudge_text(&accum.last_text);
                if let Ok(history) = chat.history_once() {
                    let turn_history = history
                        .iter()
                        .rposition(|message| matches!(message, Message::User(_)))
                        .map_or(history.as_slice(), |index| &history[index + 1..]);
                    let mut refusal = None;
                    for message in turn_history {
                        if let Message::ToolResult(result) = message {
                            if result.tool_name == "yield" {
                                refusal = if result.is_error
                                    && result
                                        .details
                                        .as_ref()
                                        .and_then(|details| details.pointer("/yield/status"))
                                        .and_then(serde_json::Value::as_str)
                                        == Some("retry")
                                {
                                    result.content.iter().find_map(|part| match part {
                                        frank_types::UserContent::Text(text) => Some(text.text.as_str()),
                                        frank_types::UserContent::Image(_) => None,
                                    })
                                } else {
                                    None
                                };
                            } else {
                                refusal = None;
                            }
                        }
                    }
                    if let Some(refusal) = refusal {
                        nudge.push_str("\n\nThe yield refusal was:\n\n");
                        nudge.push_str(refusal);
                    }
                }
                self.make_step(lane).await;
                waitless = self.step_is(lane, Step::Down);
                provider_slot::retake(provider_slot, &run_cancel).await;
                sent = {
                    let _sending = Sending::begin(self, lane);
                    let mut sink = |event: AgentEvent| {
                        provider_slot.release_on_wait(&chat, &event);
                        self.on_lane_event(lane, &chat, accum, &mut spent_cap, &run_cancel, &event);
                    };
                    chat.send_from(PromptSource::Nudge, &nudge, &run_cancel, &mut sink)
                        .await
                };
                after_turn(sent.is_ok() && accum.stop_error.is_none() && spent_cap.is_none());
                self.orch
                    .borrow_mut()
                    .set_thinking(lane, effective_thinking(&chat));
            }
            self.set_hold(lane, None);
            if cancel.is_cancelled()
                || run_cancel.is_cancelled()
                || spent_cap.is_some()
                || spend.spent().is_some()
            {
                break;
            }
            // A pick that ended stepping, or a step up, cannot give the send in flight a wait, so a
            // failed send is repeated once with it.
            let again = if waitless
                && !self.step_is(lane, Step::Down)
                && (sent.is_err() || accum.stop_error.is_some())
            {
                waitless = false;
                accum.stop_error = None;
                chat.set_outage_wait(self.step_outage_wait(lane));
                let finish = if yield_offered {
                    " Finish with a yield."
                } else {
                    ""
                };
                format!("The last request failed. Carry on from where it stopped.{finish}")
            } else {
                if !self.step_is(lane, Step::Down) {
                    break;
                }
                if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
                    counts.restore_submitted();
                }
                let (yield_abort, data) = self
                    .counts
                    .borrow()
                    .get(lane)
                    .map(|counts| (counts.yield_abort.clone(), counts.data.clone()))
                    .unwrap_or_default();
                let reason = if let Err(error) = &sent {
                    format!("failed turn: {error:#}")
                } else if let Some(error) = &accum.stop_error {
                    format!("provider error: {error}")
                } else if let Some(text) = yield_abort {
                    format!("yield refused: {text}")
                } else if yield_report(&data)
                    .is_some_and(|report| super::report::verdict_word(&report) == Some("BLOCKED"))
                {
                    "BLOCKED yield".to_owned()
                } else if yield_offered
                    && data.is_none()
                    && !frank_session::session::ends_with_verdict(&accum.last_text)
                {
                    "unfinished turn".to_owned()
                } else {
                    break;
                };
                self.want_step_up(lane, reason.clone());
                // Not `make_step`'s answer: a move an event already started also counts.
                self.make_step(lane).await;
                if !self.step_is(lane, Step::Up) {
                    break;
                }
                waitless = false;
                accum.stop_error = None;
                if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
                    counts.clear_yield();
                }
                nudges = 0;
                remaining_rearms = rearm_budget;
                last_nudge_tools = None;
                step_up_text(&reason, yield_offered)
            };
            provider_slot::retake(provider_slot, &run_cancel).await;
            sent = {
                let _sending = Sending::begin(self, lane);
                let mut sink = |event: AgentEvent| {
                    provider_slot.release_on_wait(&chat, &event);
                    self.on_lane_event(lane, &chat, accum, &mut spent_cap, &run_cancel, &event);
                };
                chat.send_from(PromptSource::Nudge, &again, &run_cancel, &mut sink)
                    .await
            };
            after_turn(sent.is_ok() && accum.stop_error.is_none() && spent_cap.is_none());
            self.orch
                .borrow_mut()
                .set_model(lane, format!("{}/{}", chat.provider(), chat.model_id()));
            self.orch
                .borrow_mut()
                .set_thinking(lane, effective_thinking(&chat));
        }
        // The wall watcher reads `running` and stops watching once it drops, so it stays armed
        // through the nudge turn and a mid-nudge expiry still settles as `Budget`.
        running.store(false, Ordering::SeqCst);
        chat.set_inflight(None);
        chat.set_outage_wait(None);
        chat.set_request_hold(None);
        // Read before the end wait, so recording its results cannot turn a failed end into a budget one.
        let spent = spend.spent();
        // A turn that ended in an error or a spent budget skipped the hold above. The surviving jobs
        // still finish before the run's end stops them. `cancel`, not `run_cancel`: a wall budget
        // cancels the latter.
        if !survivors.is_empty() {
            // A send during this wait would reach no model, so it is refused as for a lane whose turn
            // ended without a restart. `held` stays unset: nothing holds or wakes this chat.
            if !cancel.is_cancelled() && (survivors_running() || chat.jobs_plain_work().1 > 0) {
                // Hub mail stays in the inbox, so it stays open when a hold that wakes the lane follows.
                let wake_follows = sent.is_ok()
                    && accum.stop_error.is_none()
                    && self.counts.borrow().get(lane).is_none_or(|counts| counts.yield_abort.is_none())
                    && self.holding_children(lane, chat_slot);
                self.refuse_steers(lane, mount.as_ref().filter(|_| !wake_follows).map(|mount| (&*mount.hub, mount.agent.as_str())));
            }
            release();
            let mut jobs_settled = chat.jobs().settled_watch();
            let mut held_for = None;
            while !cancel.is_cancelled() && survivors_running() {
                self.note_hold(lane, &chat, false, &mut held_for);
                let (_, _, oldest_job_secs) = chat.jobs_plain_work();
                let limit = self.settings().get::<LanesSettings>().yield_job_wait_secs;
                if limit > 0
                    && oldest_job_secs >= limit
                    && let Err(error) = chat.jobs().stop_older_than(limit).await
                {
                    eprintln!(
                        "frank-daemon: lane {lane} jobs past lanes.yieldJobWaitSecs not stopped: {error:#}"
                    );
                }
                tokio::select! {
                    () = tokio::time::sleep(child_reap_poll) => {},
                    _ = jobs_settled.changed() => {},
                    () = cancel.cancelled() => {},
                }
            }
            // A cancelled token sends no request: the turn drains the settled job notices into the
            // transcript and ends with one aborted reply. A message still queued from the ended turn is
            // dropped first, so it is not written as handled when no model saw it.
            if !cancel.is_cancelled() && chat.jobs_plain_work().1 > 0 {
                chat.clear_queues();
                let unsent = CancellationToken::new();
                unsent.cancel();
                if let Err(error) = chat.send_messages(Vec::new(), &unsent, &mut |_| {}).await {
                    eprintln!("frank-daemon: lane {lane} job results not recorded: {error:#}");
                }
                crate::inbox::parent_turn_ended(lane, &chat, false);
            }
        }
        if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
            counts.in_flight -= 1;
            counts.held = false;
            counts.hold = None;
        }
        // A chat whose children still run or whose completions are undelivered is held with its
        // MCP and its registry attached; the hold or the run that closes it releases it.
        if chat.running_children() == 0 && chat.pending_completions() == 0 {
            if !self.holding_children(lane, chat_slot) {
                self.refuse_steers(lane, mount.as_ref().map(|mount| (&*mount.hub, mount.agent.as_str())));
            }
            chat.release().await;
        }
        if let Some(cap) = spent_cap {
            return Ok(Some(budget::message_for_cap(cap)));
        }
        let yield_refused = self
            .counts
            .borrow()
            .get(lane)
            .is_some_and(|counts| counts.yield_abort.is_some());
        // A yield refused for good ends the lane as failed, even when the wall cut landed in that turn.
        if wall.passed() && yield_refused {
            return Ok(None);
        }
        // A wall cut ends the run with the spend recorded, so it is `budget (grace used)` here; a turn
        // that errs or stops inside the grace window keeps its own failure below.
        if let Some(kind) = spent {
            return Ok(Some(if wall.passed() {
                budget::message_grace()
            } else {
                budget::message(kind, spend.tool_call_cap())
            }));
        }
        if wall.passed() && sent.is_ok() && accum.stop_error.is_none() && !yield_refused {
            return Ok(Some(budget::message_grace()));
        }
        sent?;
        Ok(None)
    }

    /// The text of a first stop that is the lane's report, so it needs no nudge: it opens with a status
    /// word, no earlier long reply of the run does (`earlier_report`), and it passes `stopped_text`.
    #[allow(clippy::too_many_arguments)]
    async fn first_stop_report(
        &self,
        lane: &str,
        session: Option<&Path>,
        text: &str,
        cwd: &Path,
        profile: Option<&str>,
        trust: Option<bool>,
        task: &str,
        offers_task: bool,
    ) -> Option<String> {
        let seat = self.orch.borrow().lane(lane).map(|row| row.seat.clone())?;
        let (_, shared) = self.host_shared_off_thread(cwd, profile, trust).await.ok()?;
        let mut openers = seat_openers(shared.generation().settings(), &seat);
        // A code lane's report may also open this way, whatever its openers are.
        openers.push("ALREADY-FIXED".to_owned());
        let opens = move |text: &str| {
            frank_tools_lanes::tools::yield_tool::opener_refusal(Some(text), &openers, true, false, true)
                .is_none()
        };
        // The cheap tests first: `stopped_text` may ask the report judge.
        if !opens(text) {
            return None;
        }
        // The read parses the whole transcript, so it runs off the daemon's loop, as the two in `stopped_text` do.
        let (path, last) = (session.map(Path::to_path_buf), text.to_owned());
        if tokio::task::spawn_blocking(move || earlier_report(path.as_deref(), &last, opens))
            .await
            .unwrap_or(true)
        {
            return None;
        }
        match self
            .stopped_text(lane, session, text, cwd, profile, trust, task, offers_task)
            .await
        {
            Ok(text) => Some(text),
            Err(reason) => {
                eprintln!("frank-daemon: lane {lane} first stop not taken as its result: {reason}");
                None
            }
        }
    }

    /// The text a lane that stopped without `yield` keeps as its result, or why one of the checks a
    /// `yield` would run refuses it. Every fact is the lane's own: its generation's seat settings and
    /// schema, its session's review record, its own tool-call counts.
    #[allow(clippy::too_many_arguments)]
    async fn stopped_text(
        &self,
        lane: &str,
        session: Option<&Path>,
        text: &str,
        cwd: &Path,
        profile: Option<&str>,
        trust: Option<bool>,
        task: &str,
        offers_task: bool,
    ) -> Result<String, String> {
        use frank_tools_lanes::tools::yield_tool::{
            BlockedGuard, LANE_TIP_REF, OutputSchema, StoppedText,
            stopped_text_refusal,
        };
        let (seat, can_write) = self
            .orch
            .borrow()
            .lane(lane)
            .map(|row| (row.seat.clone(), row.write))
            .ok_or_else(|| format!("lane {lane} has no row"))?;
        let (_, shared) = self
            .host_shared_off_thread(cwd, profile, trust)
            .await
            .map_err(|error| format!("the lane's settings did not load: {error:#}"))?;
        let generation = shared.generation();
        let settings = generation.settings();
        let openers = seat_openers(settings, &seat);
        let output = generation
            .seats
            .seats
            .iter()
            .find(|candidate| candidate.name == seat)
            .and_then(|candidate| candidate.output.as_ref())
            .map(OutputSchema::parse)
            .transpose()
            .map_err(|error| format!("seat {seat}'s output schema does not parse: {error}"))?;
        let session_file = session.ok_or_else(|| format!("lane {lane} has no session file"))?;
        let path = session_file.to_path_buf();
        let session_manager = tokio::task::spawn_blocking(move || SessionManager::open_read_only(&path))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|opened| opened)
            .map_err(|error| format!("the lane's session did not open: {error:#}"))?;
        // The lane's brief, not this run's task text: a resumed task carries no `playbook:` line, and
        // the yield tool judges against the brief, so both must read the same one.
        let (run_task, path) = (task.to_owned(), session_file.to_path_buf());
        let brief = tokio::task::spawn_blocking(move || {
            frank_tools_lanes::tools::task::land::brief_of(&run_task, Some(&path))
        })
        .await
        .unwrap_or_else(|_| task.to_owned());
        let trunk = frank_settings::land::trunk_ref(settings);
        let start_head = self.orch.borrow().lane(lane).and_then(|row| row.start_head.clone());
        let blocked = BlockedGuard::for_lane(
            Arc::new(frank_lanes::children::ChildRegistry::new()),
            Rc::new(RefCell::new(session_manager)),
            settings.clone(),
            settings.get::<LanesSettings>().review_seat.clone(),
            cwd.to_path_buf(),
            trunk.clone(),
            start_head.clone(),
            can_write,
            offers_task,
            self.generation().setup.app.text_table.tools.r#yield.clone(),
        );
        let (tools, written) = {
            let counts = self.counts.borrow();
            let own = counts.get(lane);
            (
                own.map_or(0, |counts| counts.tools),
                own.map(|counts| counts.written.paths()).unwrap_or_default(),
            )
        };
        let counts = frank_archive::claim_check::CallCounts {
            mutating: u32::try_from(tools).unwrap_or(u32::MAX),
            ..Default::default()
        };
        // The yield tool's own source for the run's start: the sidecar beside the session, else the land line now.
        let landed_base = {
            let (sidecar, cwd, trunk) = (session_file.to_path_buf(), cwd.to_path_buf(), trunk.clone());
            tokio::task::spawn_blocking(move || {
                match frank_session::session::store::read_landed_base(&sidecar) {
                    Some(base) => (!base.is_empty()).then_some(base),
                    None => frank_archive::claim_check::ProcessGitView::landed_base(&cwd, &trunk),
                }
            })
            .await
            .ok()
            .flatten()
        };
        // Settle checks only top-level lanes; nested lanes hand off to their parent.
        let gate_steps = Some(frank_archive::claim_check::GateLedger {
            steps: frank_settings::gate::steps_file(&self.agent_dir),
            lander: settings.get::<TaskSettings>().land_script.clone(),
            mode: frank_archive::gate_mode::GateMode::for_handoff(self.gate_handoff(lane)),
            car_gated: settings.get::<TaskSettings>().car_gated,
        });
        // The lane's own generation reads `task.claimRepos`, as its `yield` does; a path that cannot expand refuses.
        let claim_repos = settings
            .get::<TaskSettings>()
            .claim_repo_paths(self.agent_dir())
            .map_err(|error| format!("task.claimRepos did not resolve: {error:#}"))?;
        let git = frank_archive::claim_check::ProcessGitView::new(cwd.to_path_buf(), landed_base, trunk, claim_repos, gate_steps);
        // The lane host's own report check, opened the way `Setup` opens it; `None` is no check configured.
        let judge = settings.get::<frank_settings::judge::JudgeSettings>();
        let report_check = frank_runtime::judge::open_check(
            judge,
            Some(&generation.catalog),
            self.agent_dir(),
            generation.disabled_providers(),
            settings.get::<frank_settings::secrets::SecretsSettings>(),
            cwd,
        )
        .map_err(|error| format!("the report check did not open: {error:#}"))?
        .map(|check| frank_tools_lanes::tools::yield_tool::ReportCheck {
            judge: Arc::new(check),
            threshold: judge.threshold,
            excerpt_chars: judge.excerpt_chars,
            lexical_coverage: judge.lexical_coverage,
            max_state_chars: judge.max_state_chars,
        });
        let task_settings = settings.get::<TaskSettings>();
        let limits = frank_tools_lanes::tools::yield_tool::YieldLimits {
            schema_retries: task_settings.schema_retries,
            empty_result_retries: task_settings.empty_result_retries,
            claim_retries: task_settings.claim_retries,
            result_retries: task_settings.result_retries,
            check_retries: judge.check_retries,
        };
        match stopped_text_refusal(&StoppedText {
            text,
            openers: &openers,
            output: output.as_ref(),
            blocked: Some(&blocked),
            can_write,
            counts,
            git: &git,
            start_head: start_head.as_deref(),
            written: &written,
            named_ref: LANE_TIP_REF,
            brief: &brief,
            report_check: report_check.as_ref(),
            limits,
        })
        .await
        {
            None => Ok(text.to_owned()),
            Some(reason) => Err(reason),
        }
    }
}
