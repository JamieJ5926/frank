//! The job path every local command takes: a command started as a job, read while it runs, and the
//! reply a job settled inside `bash.asyncThresholdSecs` hands back.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use frank_tool_trait::types::{AgentToolResult, CallSignals, ToolUpdate};
use serde_json::json;
use tokio::time::{MissedTickBehavior, interval_at};
use tokio_util::sync::CancellationToken;

use super::invoke::ShellCall;
use super::live_tail::LiveTail;
use super::output::{Output, OutputBuffer};
use super::reply::{Stop, suppressed_output_line, wall_time_since};
use super::{BashTool, NAME};
use crate::jobs::{JobOutcome, JobRequest, Jobs, Settle, Waiter, capture_tail_of};
pub(super) use crate::jobs::{start_result, start_text};

impl BashTool {
    /// Starts the command as a background job and waits up to the threshold for it. A command
    /// that finishes in time reads as a foreground command does. One still running returns its
    /// job id and the output so far, and the job keeps running. A queued steering message ends the
    /// wait the same way before the threshold: the command keeps running as the job, and the
    /// message reaches the model now.
    pub(super) async fn run_within_threshold(
        &self,
        call: &ShellCall<'_>,
        started: Instant,
        signals: CallSignals<'_>,
        on_update: ToolUpdate<'_>,
    ) -> Result<AgentToolResult> {
        let cancel = signals.cancel;
        // A pty command's output holds the terminal's control codes, so its card shows no live tail.
        let mut live = LiveTail::new(&self.config).filter(|_| !call.suppress && !call.pty);
        // Held until the call returns. Dropping it leaves the job, so the job stops building a reply
        // no call will read, and removes the output it settled for one. Until the call returns the
        // job id to the model, the job has no other owner: a cancel (user abort or the loop's tool
        // deadline) kills it, and so does dropping a foreground wait, since the supervisor would
        // otherwise keep it running. A job already handed over (threshold passed, or steered)
        // keeps running.
        let waiter = Arc::new(Waiter::default());
        let id = self
            .start_job(call, Some(Arc::clone(&waiter)), cancel)
            .await?;
        // Under a pseudo-terminal, without a threshold, or without the jobs tool to read a job id by, the
        // call is foreground: it waits for the job however long it runs, and a steering message does not
        // background it. So is a call whose job started past `bash.maxJobs`: in the background it would
        // be one job more than the cap allows. A cancelled wait stops the job, and the reply below reads
        // it as an aborted command.
        let uncounted = self.jobs.is_uncounted(&id)?;
        let foreground = call.pty
            || !self.jobs_active
            || self.async_threshold_secs <= 0.0
            || uncounted;
        // A foreground call with a default timeout hands over at that deadline instead of being killed there.
        let handover_at_timeout = call.timeout_is_default
            && self.jobs_active
            && !call.pty
            && !uncounted
            && (foreground || call.timeout.is_some_and(|secs| secs < self.async_threshold_secs));
        let wait_secs = if handover_at_timeout {
            call.timeout.unwrap_or(self.async_threshold_secs)
        } else {
            self.async_threshold_secs
        };
        let mut waiting = Waiting {
            waiter,
            jobs: Arc::clone(&self.jobs),
            id: id.clone(),
            kill_on_drop: foreground,
            cancel: cancel.clone(),
            handed_over: false,
        };
        // Nothing marks the job reported before `take` removes it: a reported entry can be pruned
        // by a parallel start while its capture is still being read.
        let steered = tokio::select! {
            settled = self.jobs.settle_until(&id, cancel), if foreground && !handover_at_timeout => {
                if settled.is_err() {
                    // Not marked reported: `take` below removes a settled job, and `Waiting` claims
                    // one that is still running.
                    self.jobs.kill_and_settle(&id).await?;
                }
                false
            }
            settled = self.jobs.settle_within(&id, wait_secs, cancel), if !foreground || handover_at_timeout => {
                if settled.is_err() {
                    // As above: `take` below removes the settled job.
                    self.jobs.kill_and_settle(&id).await?;
                }
                false
            }
            () = signals.steer.cancelled(), if !foreground => true,
            Err(e) = self.follow(&id, &mut live, on_update) => return Err(e),
        };
        // The exec that cut this command follows at once and drops this call. The next image answers it
        // from the job's journal line; an answer here would reach the transcript first.
        if self.jobs.was_cut(&id)? {
            std::future::pending::<()>().await;
        }
        let Some(code) = self.jobs.settled_code(&id)? else {
            let output = self.job_output(&id).await?;
            let shown = if call.suppress {
                suppressed_output_line(NAME.as_str())
            } else {
                self.render(output, "")
            };
            let mut text = if steered {
                format!(
                    "Backgrounded early to handle an incoming message; the command keeps running.\n{}",
                    start_text(&id, call.command, self.lane_without_yield),
                )
            } else if handover_at_timeout {
                format!(
                    "The default timeout of {}s was reached; the command keeps running as a background job.\n{}",
                    wait_secs,
                    start_text(&id, call.command, self.lane_without_yield),
                )
            } else {
                format!(
                    "Still running after {}s; {}",
                    self.async_threshold_secs,
                    start_text(&id, call.command, self.lane_without_yield),
                )
            };
            if !shown.is_empty() {
                text.push_str("\n\n");
                text.push_str(&shown);
            }
            // A cancel that landed while the reply was built means no caller will read the id.
            if cancel.is_cancelled() {
                bail!("Command aborted");
            }
            waiting.handed_over = true;
            return Ok(start_result(text, &id));
        };
        // Removed only after its output is read, so the model sees it once, in this reply.
        let (mut reply, outcome) = self.take_settled(&id).await?;
        let output = reply
            .0
            .take()
            .context("the reply's output was already taken")?;
        let stop = if outcome.cancelled {
            Some(Stop::Aborted)
        } else if outcome.timed_out {
            Some(Stop::TimedOut)
        } else if outcome.signalled {
            Some(Stop::Signalled)
        } else {
            None
        };
        let mut result = self.settle(
            output,
            stop,
            call.command,
            call.timeout,
            code,
            wall_time_since(started),
            call.suppress,
            // `async` cannot be combined with `pty`, and a call past the job cap is refused, so neither is told to use it.
            self.jobs_active && !call.pty && !uncounted,
            call.sandbox.releases_call(),
        )?;
        if call.pty
            && let Some(details) = result.details.as_mut()
        {
            details["pty"] = json!(true);
        }
        Ok(result)
    }

    /// Streams the running job's live tail to `on_update`, one tick at a time, until the select in
    /// `run_within_threshold` drops it. With no live tail it never returns.
    async fn follow(
        &self,
        id: &str,
        live: &mut Option<LiveTail>,
        on_update: ToolUpdate<'_>,
    ) -> Result<()> {
        let Some(live) = live.as_mut() else {
            return std::future::pending().await;
        };
        let every = live.every();
        // The job's child writes the capture itself, so its size is polled, on the grid all calls share.
        let mut ticks = interval_at(live.next_due(), every);
        // A read slower than `every` skips to the next grid point; it is not followed by the missed ones.
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let (jobs, job) = (Arc::clone(&self.jobs), id.to_owned());
        let mut file = off_loop(move || jobs.open_capture(&job)).await?;
        loop {
            ticks.tick().await;
            // One read at a time, each on the blocking pool; the file goes with it and comes back.
            let total;
            (file, total) = off_loop(move || {
                let total = file.metadata().context("reading capture file")?.len();
                Ok((file, total))
            })
            .await?;
            if !live.moved(total) {
                continue;
            }
            let max_bytes = live.max_bytes();
            let (total, newest);
            (file, total, newest) = off_loop(move || {
                let (total, newest) = capture_tail_of(&mut file, max_bytes)?;
                Ok((file, total, newest))
            })
            .await?;
            if let Some(update) = live.next(total, &newest) {
                on_update(update);
            }
        }
    }

    /// Starts the command as a background job. A `waiter` makes the job build the output of
    /// its run for a reply, so a threshold call gets what a foreground command would get.
    pub(super) async fn start_job(
        &self,
        call: &ShellCall<'_>,
        waiter: Option<Arc<Waiter>>,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let handover_on_timeout =
            call.timeout_is_default && self.jobs_active && !call.pty && waiter.is_some();
        let request = JobRequest {
            command: call.command.to_owned(),
            raw_command: call.raw_command.to_owned(),
            shell: call.shell.to_path_buf(),
            shell_flag: self.config.shell_flag.clone(),
            cwd: call.cwd.to_path_buf(),
            env: call.env.to_vec(),
            unset: call.unset.to_vec(),
            timeout: call.timeout.map(Duration::from_secs_f64),
            handover_on_timeout,
            stdin: false,
            proc_headroom: self.jobs.config().proc_headroom,
            tool_nice: self.jobs.config().tool_nice,
            read_chunk_bytes: self.config.read_chunk_bytes,
            sandbox: call.sandbox.clone(),
            settle: waiter.map(|waiter| Settle {
                limits: self.limits,
                config: self.config.clone(),
                scratch_dir: self.scratch_dir.clone(),
                waiter,
            }),
            uncounted: call.pty,
            pty: call.pty.then_some(self.config.pty),
            suppress: call.suppress,
        };
        self.jobs.start_cancellable(request, cancel).await
    }

    /// The capture of a running job as it stands, read as a foreground command's output is: the
    /// tail the model sees, spilled when the capture passes the tool limits.
    pub(super) async fn job_output(&self, id: &str) -> Result<Output> {
        let (jobs, job) = (Arc::clone(&self.jobs), id.to_owned());
        let capture = off_loop(move || jobs.capture(&job)).await?;
        let mut buffer =
            OutputBuffer::new(self.limits, self.config.clone(), self.scratch_dir.clone());
        buffer.append(capture.as_bytes()).await?;
        buffer.finish().await
    }

    /// The output a bash call was replied with for a job that settled inside the threshold, built
    /// from the whole run, and how the job ended. The job is removed either way, so a failed build
    /// is not left behind. Removing it reads the capture, so this runs on the blocking pool.
    async fn take_settled(&self, id: &str) -> Result<(Unreplied, JobOutcome)> {
        let (jobs, id) = (Arc::clone(&self.jobs), id.to_owned());
        off_loop(move || {
            let built = jobs.take_settled_output(&id);
            let outcome = match jobs.take(&id) {
                Ok(outcome) => outcome,
                Err(error) => {
                    if let Ok(Some(Ok(output))) = &built {
                        output.remove_spill();
                    }
                    return Err(error);
                }
            };
            match (built?, outcome) {
                (Some(built), Some(outcome)) => Ok((Unreplied(Some(built?)), outcome)),
                _ => bail!("background job {id} has no output for its reply"),
            }
        })
        .await
    }
}

/// Runs `read`, which reads a capture file, on the blocking pool: a slow disk then holds a pool
/// thread and not the loop. A dropped caller leaves the one read to end by itself.
async fn off_loop<T: Send + 'static>(
    read: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(read)
        .await
        .context("reading capture file")?
}

/// A settled output no reply has taken yet. A call dropped while the pool built it never takes it,
/// so dropping it removes the spill file.
struct Unreplied(Option<Output>);

impl Drop for Unreplied {
    fn drop(&mut self) {
        if let Some(output) = self.0.take() {
            output.remove_spill();
        }
    }
}

/// A bash call's claim on the background job it started. Dropping it, on any return, leaves the
/// job and then removes the output the job settled for a reply that no call will read. The drop
/// also kills the job when the wait is a foreground one or the call's cancel token is cancelled
/// (user abort or the loop's tool deadline): a call that has not returned its job id to the model
/// has no other owner, so nothing else would stop it. A job already handed over (threshold passed,
/// or steered) keeps running: the guard spares it, and is gone with the call, so a later cancel
/// cannot reach it.
struct Waiting {
    waiter: Arc<Waiter>,
    jobs: Arc<Jobs>,
    id: String,
    kill_on_drop: bool,
    cancel: CancellationToken,
    /// Set as the reply that carries the job id is returned.
    handed_over: bool,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.waiter.leave();
        if let Ok(Some(Ok(output))) = self.jobs.take_settled_output(&self.id) {
            output.remove_spill();
        }
        if !self.handed_over && (self.kill_on_drop || self.cancel.is_cancelled()) {
            // A job settled within the call was already removed, so its entry is gone and this is
            // a no-op; a still-running one has its token cancelled for the supervisor to kill.
            let _ = self.jobs.kill_unclaimed(&self.id);
        }
    }
}
