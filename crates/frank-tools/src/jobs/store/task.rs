//! The task kind of registry entry: work a tool runs in this process, which the
//! `bash.asyncThresholdSecs` hand-off can move off the agent's turn. A shell job's entry has a
//! process, an exit file and a journal line; a task has none of the three, because a reload cannot
//! adopt work that lived only in the process, so it dies with the process that started it.

use super::*;

use tokio::task::spawn_local;

/// The work one task job runs: a tool's search in this process, producing the result the call
/// would have replied with. It is polled on the runtime's local set, so a search that holds an
/// `Rc` judge needs no `Send`.
pub type TaskWork = BoxFuture<'static, Result<AgentToolResult>>;

impl Jobs {
    /// Records the end of a shell job. Called by its supervisor and by a re-adopted job's.
    pub(super) fn settle(
        &self,
        id: &str,
        end: End,
        output: Option<Result<Output, anyhow::Error>>,
        waiter: Option<&Waiter>,
        tail: Tail,
    ) {
        self.record_end(id, end, output, waiter, None, tail);
    }

    /// Records the end of a task, with the tool result its call was waiting for. That result is
    /// held for the call; the capture already holds the text a later `jobs` read and the completion
    /// message carry.
    fn settle_task(&self, id: &str, end: End, reply: Option<AgentToolResult>, tail: Tail) {
        self.record_end(id, end, None, None, reply, tail);
    }

    fn record_end(
        &self,
        id: &str,
        end: End,
        output: Option<Result<Output, anyhow::Error>>,
        waiter: Option<&Waiter>,
        task_reply: Option<AgentToolResult>,
        tail: Tail,
    ) {
        {
            let mut state = self.lock();
            // A cut command is answered by the next process, from its capture, so no reply here takes
            // the output.
            let cut = state.entries.get(id).is_some_and(|entry| entry.cut);
            let end = if cut { End::Cut(end.code()) } else { end };
            // Checked under the lock that `Waiting` takes after it leaves. An output stored before
            // that take is removed by it, and one built after the leave is removed here.
            let output = match output {
                Some(Ok(output)) if cut || waiter.is_some_and(Waiter::has_left) => {
                    output.remove_spill();
                    None
                }
                output => output,
            };
            if let Some(entry) = state.entries.get_mut(id) {
                let wall_secs = entry.started.elapsed().as_secs_f64();
                entry.phase = Phase::Settled(Settled {
                    end,
                    wall_secs,
                    reported: entry.unclaimed,
                    unsaved: false,
                    output,
                    task_reply,
                    tail: Some(tail),
                });
            }
            state.write_journal(&[]);
        }
        self.settles.send_modify(|generation| *generation += 1);
    }

    /// Starts `work` as a task job and returns its id. The entry has no process and no journal
    /// line: the work runs on this process's local set, so it dies with the process. `cancel` is
    /// the job's own token, so `jobs cancel`, a run end and a timeout stop it. Refuses, without
    /// writing a file, when `max_jobs` jobs are running.
    pub async fn start_task(
        &self,
        command: String,
        cancel: CancellationToken,
        work: TaskWork,
    ) -> Result<String> {
        let mut reservation = {
            let mut state = self.lock();
            let id = next_job_id(&mut state);
            self.reserve(&mut state, id, false)?
        };
        drop(reservation.create_file().await?);
        let id = reservation.id.clone();
        let output_path = reservation.output_path.clone();
        // The entry replaces the reservation under one hold of the lock.
        let mut state = self.lock();
        state.reserved.remove(&id);
        reservation.held = false;
        let session = state.session.clone();
        state.entries.insert(
            id.clone(),
            Entry {
                raw_command: command.clone(),
                command,
                output_path: output_path.clone(),
                task: true,
                pid: 0,
                leader_start: None,
                started_unix_ms: unix_ms_now(),
                timeout_ms: None,
                started: Instant::now(),
                cancel: cancel.clone(),
                phase: Phase::Running,
                unclaimed: false,
                service: None,
                exited: false,
                session,
                uncounted: false,
                pty: false,
                cut: false,
                suppress: false,
            },
        );
        let (max_lines, max_bytes) = (state.config.max_lines, state.config.output_max_bytes);
        let bound = state.config.wait_max_secs;
        drop(state);
        let jobs = self.this.clone();
        let settle_id = id.clone();
        spawn_local(async move {
            let settled = tokio::select! {
                settled = work => settled,
                () = cancel.cancelled() => {
                    if let Some(jobs) = jobs.upgrade() {
                        jobs.mark_exited(&settle_id);
                    }
                    let tail =
                        Tail::read_off_loop(move || File::open(output_path), max_lines, max_bytes, bound)
                            .await;
                    if let Some(jobs) = jobs.upgrade() {
                        // A call still waiting on the task reads the abort, as a foreground tool
                        // call cut by the same token does.
                        jobs.settle_task(
                            &settle_id,
                            End::Cancelled(1),
                            Some(AgentToolResult::error("Command aborted".to_owned())),
                            tail,
                        );
                    }
                    return;
                }
            };
            // The capture is the text a later `jobs` read and the completion message carry. A
            // failed task writes its error there, so the model reads what went wrong.
            let (end, reply, capture) = match settled {
                Ok(reply) => {
                    let text = task_text(&reply);
                    let code = if reply.is_error { 1 } else { 0 };
                    (End::Exited(code), Some(reply), text)
                }
                Err(error) => {
                    let text = format!("{error:#}");
                    // The call that waited still gets the tool's own failure, as a foreground call
                    // would: the capture is dropped with the entry when that call takes its reply.
                    let reply = AgentToolResult::error(text.clone());
                    (End::Exited(1), Some(reply), text)
                }
            };
            if let Some(jobs) = jobs.upgrade() {
                jobs.mark_exited(&settle_id);
            }
            // Off the daemon's one loop thread, and awaited so no settled job lacks its capture.
            let path = output_path.clone();
            let written = tokio::task::spawn_blocking(move || std::fs::write(&path, capture))
                .await
                .map_err(std::io::Error::other)
                .and_then(|written| written);
            if let Err(error) = written {
                eprintln!(
                    "frank: the capture of job {settle_id} cannot be written; `jobs` reads no output: {error}"
                );
            }
            let tail =
                Tail::read_off_loop(move || File::open(output_path), max_lines, max_bytes, bound)
                    .await;
            if let Some(jobs) = jobs.upgrade() {
                jobs.settle_task(&settle_id, end, reply, tail);
            }
        });
        Ok(id)
    }

    /// Runs `work` as a task job and waits up to `threshold_secs` for it, the hand-off a `bash`
    /// command gets. Work that finishes in time answers with the result the call would have
    /// replied with, and its entry is removed. Work still running at the threshold answers with its
    /// job id and keeps running: `jobs` reads it, and its result arrives as a message when it
    /// settles. A call cancelled at the threshold leaves the job running.
    pub async fn run_task_within(
        &self,
        command: String,
        threshold_secs: f64,
        lane_without_yield: bool,
        cancel: &CancellationToken,
        work: impl FnOnce(CancellationToken) -> TaskWork,
    ) -> Result<AgentToolResult> {
        let token = CancellationToken::new();
        let id = self
            .start_task(command.clone(), token.clone(), work(token.clone()))
            .await?;
        if let Err(error) = self.settle_within(&id, threshold_secs, cancel).await {
            // The call was cancelled before the window closed. It owned the work it started, so the
            // work stops with it, as a foreground call's search does: the job is cancelled, not left
            // to run into a result nothing asked for.
            self.kill(&id)?;
            return Err(error);
        }
        if self.settled_code(&id)?.is_some() {
            return self.take_task(&id);
        }
        let text = format!(
            "Still running after {threshold_secs}s; {}",
            task_start_text(&id, &command, lane_without_yield)
        );
        Ok(start_result(text, &id))
    }

    /// Removes a settled task job and hands back the tool result its call was waiting for. A
    /// running job stays, which is a refusal.
    fn take_task(&self, id: &str) -> Result<AgentToolResult> {
        let mut state = self.lock();
        if state.entry(id)?.settled().is_none() {
            bail!("background job {id} is still running");
        }
        let reply = match state.entries.get_mut(id).map(|entry| &mut entry.phase) {
            Some(Phase::Settled(settled)) => settled.task_reply.take(),
            _ => None,
        };
        if let Some(entry) = state.entries.get(id) {
            remove_run_files(entry);
            discard_untaken(entry);
        }
        state.write_journal(&[id.to_owned()]);
        state.entries.remove(id);
        reply.ok_or_else(|| anyhow!("background job {id} has no result for its reply"))
    }
}

/// The capture text of a task's reply: its text blocks, in order. A background job carries text,
/// so an image block is named rather than dropped in silence.
fn task_text(reply: &AgentToolResult) -> String {
    let mut text = String::new();
    let mut images = 0;
    for block in &reply.content {
        match block {
            UserContent::Text(block) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&block.text);
            }
            UserContent::Image(_) => images += 1,
        }
    }
    if images > 0 {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!(
            "[{images} image block(s) from this read are not carried through a background job; a job carries text]"
        ));
    }
    text
}

/// The start notice for a task job. A task's capture holds nothing until it ends, so the notice
/// promises no progress through `jobs output`: the whole result arrives when it settles.
fn task_start_text(id: &str, command: &str, lane_without_yield: bool) -> String {
    let notice = if lane_without_yield {
        "This run's jobs stop when its run ends; use jobs action \"wait\" to wait for it, and end your turn only after it has finished."
    } else {
        "Its result arrives as a message when it finishes, so carry on with other work or end your turn; do not wait or poll for it. jobs action \"output\" shows the result once it has finished. A daemon reload loses this job, so run the call again after one."
    };
    format!(
        "Started background job {id}: {}\n{notice}",
        command_excerpt(command)
    )
}

/// The start notice for a background job: its id, the command, and how to read it. A lane without
/// a `yield` tool loses its jobs when its run ends, and a print run loses them with its process, so
/// their notice says to wait for them instead.
pub(crate) fn start_text(id: &str, command: &str, lane_without_yield: bool) -> String {
    let notice = if lane_without_yield {
        "This run's jobs stop when its run ends; use jobs action \"wait\" to wait for it, and end your turn only after it has finished. jobs action \"output\" reads what it has printed so far."
    } else {
        "Its result arrives as a message when it finishes, so carry on with other work or end your turn; do not wait or poll for it. jobs action \"output\" reads what it has printed so far; use action \"wait\" only when nothing else can proceed without it."
    };
    format!(
        "Started background job {id}: {}\n{notice}",
        command_excerpt(command)
    )
}

/// The reply a call gets when its work moves to a background job.
pub(crate) fn start_result(text: String, id: &str) -> AgentToolResult {
    AgentToolResult {
        content: vec![UserContent::Text(TextContent { text })],
        details: Some(json!({ "jobId": id, "running": true })),
        is_error: false,
        terminate: false,
    }
}
