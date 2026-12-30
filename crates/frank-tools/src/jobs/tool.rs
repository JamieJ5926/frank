use super::*;
use std::rc::Rc;
use std::sync::OnceLock;

use crate::bash::reply::timeout_hint;
use crate::env::MailWatcher;
use frank_tool_api::lane_watcher::LaneWatcher;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    List,
    Status,
    Output,
    Wait,
    Cancel,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct JobsArgs {
    action: Action,
    job_id: Option<String>,
    max_wait_seconds: Option<f64>,
    max_bytes: Option<usize>,
}

pub struct JobsTool {
    definition: Tool,
    jobs: Arc<Jobs>,
    /// This agent's child lanes, whose settled results end a `wait` on a job.
    lanes: Option<Rc<dyn LaneWatcher>>,
    /// The mail a `wait` on a job ends for, as `WaitTool` takes it.
    mail: Option<Rc<dyn MailWatcher>>,
}

impl JobsTool {
    pub fn new(
        jobs: Arc<Jobs>,
        lanes: Option<Rc<dyn LaneWatcher>>,
        mail: Option<Rc<dyn MailWatcher>>,
    ) -> Self {
        Self {
            definition: definition(&jobs.config()),
            jobs,
            lanes,
            mail,
        }
    }

    async fn run(&self, args: &JsonObject, signals: CallSignals<'_>) -> Result<AgentToolResult> {
        let args: JobsArgs = serde_json::from_value(Value::Object(args.clone()))
            .context("invalid jobs arguments")?;
        match args.action {
            Action::List => Ok(self.list()),
            Action::Status => self.status(args.job_id).await,
            Action::Output => self.output(args.job_id, args.max_bytes).await,
            Action::Wait => {
                let mut wake = WaitWake::for_job(
                    self.jobs.clone(),
                    self.lanes.clone(),
                    self.mail.clone(),
                );
                wait_for_job(
                    &self.jobs,
                    args.job_id,
                    args.max_wait_seconds,
                    args.max_bytes,
                    signals,
                    &mut wake,
                )
                .await
            }
            Action::Cancel => self.cancel_job(args.job_id).await,
        }
    }

    fn list(&self) -> AgentToolResult {
        let summaries = self.jobs.summaries();
        let text = if summaries.is_empty() {
            "no background jobs".to_owned()
        } else {
            summaries
                .iter()
                .map(JobSummary::display_line)
                .collect::<Vec<_>>()
                .join("\n")
        };
        result(text, None, false)
    }

    async fn status(&self, job_id: Option<String>) -> Result<AgentToolResult> {
        let summary = lookup(&self.jobs, job_id)?;
        let outcome = self.jobs.outcome_marking_reported(&summary.id).await?;
        let text = format!(
            "{}\nCapture: {}",
            head(&summary, &outcome),
            capture_name(&summary.output_path)
        );
        Ok(result(
            text,
            Some(details(&summary, &outcome)),
            is_error(&outcome),
        ))
    }

    async fn output(
        &self,
        job_id: Option<String>,
        max_bytes: Option<usize>,
    ) -> Result<AgentToolResult> {
        let summary = lookup(&self.jobs, job_id)?;
        let outcome = self.jobs.outcome_marking_reported(&summary.id).await?;
        Ok(result(
            body(&outcome, &summary.output_path, max_bytes),
            Some(details(&summary, &outcome)),
            is_error(&outcome),
        ))
    }

    /// Kills the job, waits up to `cancel_settle_secs` for it to settle, and returns the outcome
    /// that is the reply.
    async fn cancel_job(&self, job_id: Option<String>) -> Result<AgentToolResult> {
        let summary = lookup(&self.jobs, job_id)?;
        let outcome = self.jobs.cancel_and_settle(&summary.id).await?;
        // The caller asked for the cancel; it did not fail. A job that failed or timed out still does.
        let mut reply = settled_result(&summary, &outcome, None, None);
        reply.is_error = is_error(&outcome) && !outcome.cancelled;
        Ok(reply)
    }
}

impl AgentTool for JobsTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    /// Only `wait` blocks: `list`, `status`, `output` and `cancel` answer at once, so a message
    /// queued mid-call has nothing to cut short.
    fn interruptible(&self, arguments: &JsonObject) -> bool {
        action(arguments) == Some(Action::Wait)
    }

    /// A caller with no steering channel, such as a hook, gets a signal that never fires.
    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            let never = CancellationToken::new();
            let no_note = OnceLock::new();
            let signals = CallSignals {
                cancel,
                steer: &never,
                steer_note: &no_note,
            };
            self.run(args, signals).await
        })
    }

    fn execute_with<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        signals: CallSignals<'a>,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(args, signals))
    }
}

/// What a wait says when a steering message ended it. The first sentence is the reason, which
/// `steered_result` takes.
const STEERED_NOTICE: &str = "A message arrived, so the wait ended.";

/// What a wait says when a result arrived for this agent and ended it.
const RESULT_ARRIVED_NOTICE: &str = "A result arrived, so the wait ended.";

/// What a job wait says when a child of this agent settled and ended it.
const CHILD_RESULT_NOTICE: &str = "A result from one of this agent's child lanes arrived, so the wait ended.";

/// What a job wait says when the job is still running after the wait ended early. The wait ended
/// before the job did, so the next step is a wait again.
const JOB_KEEPS_RUNNING: &str = "The job is still running and has not finished. Wait for it again: it keeps running, and its result arrives as a message when it finishes.";

/// Why the steer signal ended a wait: the earlier call that did not run, or else a message.
fn steer_reason(signals: CallSignals<'_>) -> String {
    signals
        .unrun_notice()
        .unwrap_or_else(|| STEERED_NOTICE.to_owned())
}

/// The sentence a wait's answer carries beside its ordinary payload when an earlier call of the
/// reply did not run and so ended the wait. `None` when no call was refused.
fn unrun_sentence(signals: CallSignals<'_>) -> Option<String> {
    let note = signals.steer_note.get()?;
    Some(format!(
        "An earlier call of this reply did not run; the call's result is above. {note}"
    ))
}

/// What ends a wait early besides its job's end and its bound: mail addressed to this agent
/// (by its parent or by the root; for the root, any lane's addressed mail), a child result not yet
/// drained, and, for a duration wait only, a settled plain job no wait has handed over. A wait on
/// one job (`for_job`) ends for a child result and mail, not for another job's end, so a broadcast
/// or another job's result does not end it. Subscribed when the call starts.
pub struct WaitWake {
    jobs: Arc<Jobs>,
    jobs_settled: watch::Receiver<u64>,
    /// The lanes whose settled results this wait takes, with the channel it waits on.
    lanes: Option<(Rc<dyn LaneWatcher>, watch::Receiver<u64>)>,
    /// This agent's mail, with the channel of its arrivals.
    mail: Option<(Rc<dyn MailWatcher>, watch::Receiver<u64>)>,
    /// Set for a wait on one job: only addressed mail ends it early.
    job_only: bool,
}

impl WaitWake {
    /// Subscribes to every source a duration wait watches. `lanes` gives this agent's child lanes,
    /// whose settled results it drains; `mail` is this agent's mail.
    pub fn new(
        jobs: Arc<Jobs>,
        lanes: Option<Rc<dyn LaneWatcher>>,
        mail: Option<Rc<dyn MailWatcher>>,
    ) -> WaitWake {
        let jobs_settled = jobs.settled_watch();
        let lanes = lanes.map(|lanes| {
            let settled = lanes.settled_watch();
            (lanes, settled)
        });
        let mail = mail.map(|mail| {
            let arrivals = mail.arrivals();
            (mail, arrivals)
        });
        Self {
            jobs,
            jobs_settled,
            lanes,
            mail,
            job_only: false,
        }
    }

    /// Subscribes to what ends a wait on one job: its own end (the caller's `jobs.wait`), its bound,
    /// this agent's child results, and mail addressed to this agent.
    pub fn for_job(
        jobs: Arc<Jobs>,
        lanes: Option<Rc<dyn LaneWatcher>>,
        mail: Option<Rc<dyn MailWatcher>>,
    ) -> Self {
        Self {
            job_only: true,
            ..Self::new(jobs, lanes, mail)
        }
    }

    /// Whether a settled child result of this agent is waiting to be drained. A peek that marks nothing.
    fn child_result_ready(&self) -> bool {
        self.lanes
            .as_ref()
            .is_some_and(|(lanes, _)| lanes.pending_results() > 0)
    }

    /// Whether a result is ready for this agent. Each source is a peek that marks nothing.
    fn ready(&self) -> bool {
        (!self.job_only && self.jobs.plain_work().1 > 0)
            || self.child_result_ready()
            || self.mail.as_ref().is_some_and(|(mail, _)| mail.pending())
    }

    /// Returns once a result is ready. Otherwise it awaits one change of any source and checks again,
    /// so a change that is not a result (mail for another agent, a settled job already handed over)
    /// keeps the wait going.
    pub(crate) async fn until_ready(&mut self) {
        while !self.ready() {
            let Self {
                jobs_settled,
                lanes,
                mail,
                ..
            } = self;
            tokio::select! {
                () = next_change(jobs_settled) => {}
                () = next_change_or_pending(lanes.as_mut().map(|(_, settled)| settled)) => {}
                () = next_change_or_pending(mail.as_mut().map(|(_, arrivals)| arrivals)) => {}
            }
        }
    }
}

/// The next change of `rx`. A receiver whose sender is gone never changes again, so it waits
/// forever rather than ending the wait.
async fn next_change(rx: &mut watch::Receiver<u64>) {
    if rx.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn next_change_or_pending(rx: Option<&mut watch::Receiver<u64>>) {
    match rx {
        Some(rx) => next_change(rx).await,
        None => std::future::pending::<()>().await,
    }
}

/// Waits for the job a call names, up to its budget, and returns the job as it stands. A steering
/// message, mail addressed to this agent or an earlier call of the reply that did not run ends the
/// wait early with the job as it stands. Nothing else does: the job's end and the budget are the only
/// other ends.
pub async fn wait_for_job(
    jobs: &Jobs,
    job_id: Option<String>,
    max_wait_seconds: Option<f64>,
    max_bytes: Option<usize>,
    signals: CallSignals<'_>,
    wake: &mut WaitWake,
) -> Result<AgentToolResult> {
    let summary = match lookup(jobs, job_id) {
        Ok(summary) => summary,
        Err(error) => {
            return Err(match unrun_sentence(signals) {
                Some(sentence) => anyhow!("{error:#} {sentence}"),
                None => error,
            });
        }
    };
    let config = jobs.config();
    let requested = max_wait_seconds.unwrap_or(config.wait_default_secs);
    let budget = requested.min(config.wait_max_secs);
    let began = Instant::now();
    let outcome = tokio::select! {
        outcome = jobs.wait(&summary.id, budget, signals.cancel) => outcome?,
        () = signals.steer.cancelled() => {
            let ended = ended_notice(&steer_reason(signals), began);
            return Ok(steered_result(jobs, &summary, max_bytes, &ended).await)
        }
        () = wake.until_ready() => {
            return Ok(match jobs.outcome_marking_reported(&summary.id).await {
                Ok(outcome) if !outcome.running() => {
                    let notice = unrun_sentence(signals);
                    settled_result(&summary, &outcome, max_bytes, notice.as_deref())
                }
                _ if wake.child_result_ready() => {
                    let mut ended = ended_notice(CHILD_RESULT_NOTICE, began);
                    if let Some(sentence) = unrun_sentence(signals) {
                        ended.push(' ');
                        ended.push_str(&sentence);
                    }
                    steered_result(jobs, &summary, max_bytes, &ended).await
                }
                _ => {
                    let mut ended = ended_notice(STEERED_NOTICE, began);
                    if let Some(sentence) = unrun_sentence(signals) {
                        ended.push(' ');
                        ended.push_str(&sentence);
                    }
                    steered_result(jobs, &summary, max_bytes, &ended).await
                }
            })
        }
    };
    let capped = (outcome.running() && requested > config.wait_max_secs)
        .then(|| format!("{} The job keeps running.", capped_notice(&config)));
    let notice = match (capped, unrun_sentence(signals)) {
        (Some(capped), Some(sentence)) => Some(format!("{capped}\n\n{sentence}")),
        (capped, sentence) => capped.or(sentence),
    };
    Ok(settled_result(
        &summary,
        &outcome,
        max_bytes,
        notice.as_deref(),
    ))
}

/// Blocks for `seconds`, capped at `wait_max_secs`, with no job to watch. A steering message, a result
/// arriving for this agent, or an earlier call of the reply that did not run ends the wait early.
pub async fn pause_for(
    jobs: &Jobs,
    seconds: f64,
    signals: CallSignals<'_>,
    wake: &mut WaitWake,
) -> Result<AgentToolResult> {
    let config = jobs.config();
    let budget = seconds.min(config.wait_max_secs);
    let began = Instant::now();
    tokio::select! {
        waited = jobs.pause(budget, signals.cancel) => waited?,
        () = signals.steer.cancelled() => {
            let text = ended_notice(&steer_reason(signals), began);
            return Ok(result(text, None, false));
        }
        () = wake.until_ready() => {
            let waited = began.elapsed().as_secs_f64();
            let mut text = format!("{RESULT_ARRIVED_NOTICE} Waited {waited:.1}s.");
            if let Some(sentence) = unrun_sentence(signals) {
                text.push(' ');
                text.push_str(&sentence);
            }
            return Ok(result(text, None, false));
        }
    }
    let capped = (seconds > config.wait_max_secs).then(|| capped_notice(&config));
    let mut text = format!("Waited {budget:.1}s.");
    if let Some(notice) = capped {
        text.push_str("\n\n");
        text.push_str(&notice);
    }
    if let Some(sentence) = unrun_sentence(signals) {
        text.push_str("\n\n");
        text.push_str(&sentence);
    }
    Ok(result(text, None, false))
}

/// The notice that a wait's budget was clamped to `bash.jobWaitMaxSecs`. A job wait adds that the
/// job keeps running; a duration wait has no job to keep.
fn capped_notice(config: &JobsConfig) -> String {
    format!(
        "Wait capped at bash.jobWaitMaxSecs ({} s).",
        config.wait_max_secs
    )
}

/// The sentence a wait ends with when `reason` ended it early: the reason and how long the wait ran.
fn ended_notice(reason: &str, began: Instant) -> String {
    format!("{reason} Waited {:.1}s.", began.elapsed().as_secs_f64())
}

/// The result a wait hands back when `ended` says why it ended early: the job as it stands, and a
/// notice that the wait ended. A job still running is said to be running, and to need another wait.
async fn steered_result(
    jobs: &Jobs,
    summary: &JobSummary,
    max_bytes: Option<usize>,
    ended: &str,
) -> AgentToolResult {
    let outcome = match jobs.outcome_marking_reported(&summary.id).await {
        Ok(outcome) => outcome,
        Err(error) => return AgentToolResult::error(format!("{error:#}")),
    };
    let after = if outcome.running() {
        format!(" {JOB_KEEPS_RUNNING}")
    } else {
        String::new()
    };
    let text = format!(
        "{}\n\n{}\n\n{ended}{after}",
        head(summary, &outcome),
        body(&outcome, &summary.output_path, max_bytes)
    );
    result(text, Some(details(summary, &outcome)), is_error(&outcome))
}

/// The job a call names, or the newest job when it names none.
fn lookup(jobs: &Jobs, job_id: Option<String>) -> Result<JobSummary> {
    let summaries = jobs.summaries();
    match job_id {
        Some(id) => summaries
            .iter()
            .find(|summary| summary.id == id)
            .cloned()
            .ok_or_else(|| {
                let known: Vec<&str> = summaries.iter().map(|s| s.id.as_str()).collect();
                unknown_job(&id, &known)
            }),
        None => summaries
            .last()
            .cloned()
            .ok_or_else(|| anyhow!("no background jobs")),
    }
}

/// The action a call names, when its arguments parse.
fn action(arguments: &JsonObject) -> Option<Action> {
    serde_json::from_value::<JobsArgs>(Value::Object(arguments.clone()))
        .ok()
        .map(|args| args.action)
}

/// The tool definition. The `maxWaitSeconds` default is read from the same config the wait uses,
/// so the schema cannot drift from the behavior.
fn definition(config: &JobsConfig) -> Tool {
    Tool {
        name: NAME.as_str().to_owned(),
        description: DESCRIPTION.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "status", "output", "wait", "cancel"],
                },
                "jobId": {
                    "type": "string",
                    "description": "Such as job-1 (default the newest)",
                },
                "maxWaitSeconds": {
                    "type": "number",
                    "description": format!(
                        "Seconds before `wait` returns a running job (default {}, cap bash.jobWaitMaxSecs, {})",
                        config.wait_default_secs, config.wait_max_secs
                    ),
                },
                "maxBytes": {
                    "type": "integer",
                    "description": "Output byte cap, keeping the end",
                },
            },
            "required": ["action"],
            "additionalProperties": false,
        }),
    }
}

fn result(text: String, details: Option<Value>, is_error: bool) -> AgentToolResult {
    AgentToolResult {
        content: vec![UserContent::Text(TextContent { text })],
        details,
        is_error,
        terminate: false,
    }
}

fn settled_result(
    summary: &JobSummary,
    outcome: &JobOutcome,
    max_bytes: Option<usize>,
    notice: Option<&str>,
) -> AgentToolResult {
    let mut text = format!(
        "{}\n\n{}",
        head(summary, outcome),
        body(outcome, &summary.output_path, max_bytes)
    );
    if let Some(notice) = notice {
        text.push_str("\n\n");
        text.push_str(notice);
    }
    result(text, Some(details(summary, outcome)), is_error(outcome))
}

fn is_error(outcome: &JobOutcome) -> bool {
    outcome.timed_out || outcome.cancelled || (!outcome.running() && outcome.exit_code != Some(0))
}

fn head(summary: &JobSummary, outcome: &JobOutcome) -> String {
    format!(
        "{}{} {} {:.1}s {}",
        summary.id,
        kind_marker(summary),
        outcome_state(outcome),
        outcome.wall_secs,
        command_excerpt(&summary.command)
    )
}

fn outcome_state(outcome: &JobOutcome) -> String {
    state_word(outcome.timed_out, outcome.cancelled, outcome.signalled, outcome.exit_code)
}

/// The message a settled entry delivers to the agent: its id, how it ended, and its output. The
/// jobs tool by id shows the same capture.
pub fn completion_text(summary: &JobSummary, outcome: &JobOutcome) -> String {
    let id = &summary.id;
    let text = if outcome.output.is_empty() {
        "(no output)"
    } else {
        outcome.output.as_str()
    };
    let mut notices = Vec::new();
    if outcome.truncated {
        notices.push(format!(
            "[Output truncated: earlier output was cut to the tail. The jobs tool with jobId {id} shows the capture.]"
        ));
    }
    if outcome.timed_out {
        // No `async` here: a job re-adopted after a restart can settle in a run that has no jobs tool.
        notices.push(timeout_hint(false, &summary.command));
    }
    let kind = match summary.kind {
        Kind::Job => "Background job",
        Kind::Service => "Service",
    };
    let mut message = format!("{kind} {id} {}.\n\n{text}", outcome_state(outcome));
    for notice in notices {
        message.push_str("\n\n");
        message.push_str(&notice);
    }
    message
}

/// The structured details of a settled batch, one entry per job: the fields the chat draws the job's
/// card from. The capture path is left out, so the details read the same on another machine.
pub fn notice_details(batch: &[(JobSummary, JobOutcome)]) -> Value {
    let jobs: Vec<Value> = batch
        .iter()
        .map(|(summary, outcome)| {
            json!({
                "id": summary.id,
                "command": command_excerpt(&summary.command),
                "exitCode": outcome.exit_code,
                "timedOut": outcome.timed_out,
                "cancelled": outcome.cancelled,
                "wallSecs": outcome.wall_secs,
                "truncated": outcome.truncated,
                "output": outcome.output,
            })
        })
        .collect();
    json!({ "jobs": jobs })
}

/// The output text, cut to `max_bytes` when the call sets it, with a notice when a read cut the
/// tail.
pub(super) fn body(outcome: &JobOutcome, capture: &Path, max_bytes: Option<usize>) -> String {
    let kept = truncate_tail_to(&outcome.output, usize::MAX, max_bytes.unwrap_or(usize::MAX));
    let text = if kept.content.is_empty() {
        "(no output)".to_owned()
    } else {
        kept.content.clone()
    };
    let mut notices = Vec::new();
    if kept.truncated {
        // A truncated outcome holds only the tail, so the job's size is the capture's.
        let total = if outcome.truncated {
            std::fs::metadata(capture).map_or_else(
                |_| format!("at least {}", kept.total_bytes),
                |capture| capture.len().to_string(),
            )
        } else {
            kept.total_bytes.to_string()
        };
        notices.push(format!(
            "[Output truncated: kept the last {} of {total} bytes. Capture file: {}]",
            kept.output_bytes,
            capture_name(capture)
        ));
    } else if outcome.truncated {
        notices.push(format!(
            "[Output truncated: earlier output was cut to the tail. Capture file: {}]",
            capture_name(capture)
        ));
    }
    if notices.is_empty() {
        text
    } else {
        format!("{text}\n\n{}", notices.join("\n"))
    }
}

fn details(summary: &JobSummary, outcome: &JobOutcome) -> Value {
    json!({
        "jobId": summary.id,
        "command": summary.command,
        "running": outcome.running(),
        "exitCode": outcome.exit_code,
        "outputHandle": capture_name(&summary.output_path),
    })
}

/// The capture file's name only, never its absolute path.
pub(super) fn capture_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}
