use super::*;
use crate::bash::pty::{Drain, PtyChild, note_cut_short};
use frank_proc::process_groups::{process_exists, spawn_tracked, stopped_code};
use std::os::unix::process::ExitStatusExt;

/// A job's leader process, which is this process's child.
pub(super) enum Leader {
    /// A shell whose stdout and stderr are the capture file.
    Shell(Child),
    /// A shell under a pseudo-terminal, whose output a thread copies into the capture file.
    Pty(PtyChild),
}

impl Leader {
    pub(super) fn id(&self) -> Option<u32> {
        match self {
            Leader::Shell(child) => child.id(),
            Leader::Pty(child) => Some(child.id()),
        }
    }

    /// The piped stdin a service's owner writes to. A pty command has none.
    pub(super) fn take_stdin(&mut self) -> Option<ChildStdin> {
        match self {
            Leader::Shell(child) => child.stdin.take(),
            Leader::Pty(_) => None,
        }
    }

    /// Completes once the leader has ended, with its code, whether it exited by itself, and what
    /// became of the last output. A failed wait has no code to report; -1 marks the exit as
    /// unknown. A plain exit code is a normal end; a signalled one is not, and the two can share a
    /// reported code (128 + signal), so the distinction is kept beside the code. Cancel safe.
    async fn wait(&mut self) -> (i32, bool, Drain) {
        match self {
            Leader::Shell(child) => match child.wait().await {
                Ok(status) => (exit_code(status), status.code().is_some(), Drain::Whole),
                Err(_) => (-1, false, Drain::Whole),
            },
            Leader::Pty(child) => {
                let end = child.wait().await;
                (end.code, end.normal, end.drain)
            }
        }
    }
}

/// Spawns a job's shell. The shell's stdout and stderr are the capture file, so no pipe is held
/// that a reader could leave; a job's stdin is `/dev/null`, a service's is a pipe. The shell is the
/// group leader. Every job's command records its exit code in the exit file from its own shell
/// (see `exit_recording`). The supervisor, which is not in the group, also writes the exit file after
/// the shell ends, so a SIGTERM to the group still leaves a record. The fork runs on the blocking
/// pool, and the shell comes back with its group already tracked.
pub(super) async fn spawn_shell(
    request: &JobRequest,
    output: &Path,
    file: &File,
) -> Result<(Child, GroupGuard)> {
    let exit_file = exit_path(output);
    // The sandbox sets only the program and its arguments, which `into_std` keeps.
    let mut spec = request
        .sandbox
        .command_writing(&request.shell, &request.cwd, &exit_file)?
        .into_std();
    spec.arg(&request.shell_flag)
        .arg(exit_recording(&request.command, &exit_file));
    for name in &request.unset {
        spec.env_remove(name);
    }
    spec.current_dir(&request.cwd)
        .envs(request.env.iter().map(|(key, value)| (key, value)));
    let mut command = new_session(spec, request.proc_headroom, request.tool_nice)
        .context("starting the shell")?;
    command
        .stdin(if request.stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::from(
            file.try_clone().context("duplicating the capture file")?,
        ))
        .stderr(Stdio::from(
            file.try_clone().context("duplicating the capture file")?,
        ));
    spawn_tracked(command).await.context("starting the shell")
}

/// The job's command with its exit code recorded by the job's own shell when the shell ends. The
/// supervisor writes the same file while the daemon lives, but a handover ends the daemon and so the
/// supervisor; the job's shell is then reparented, no process can reap it, and the next daemon would
/// settle the job as unknown (an earlier issue). Traps are shell builtins, so the job stays one process.
///
/// The EXIT trap alone reads a signalled shell wrong: sh and bash run it with `$?` 0, and dash and
/// zsh do not run it. So each signal in `RECORDED_SIGNALS` has a trap that records 128 + its number
/// as a signalled end and then ends the shell by that signal. A command's own trap for a signal
/// replaces ours, so it keeps the status it exits with. A shell waiting on a foreground child runs
/// the trap after the child ends. The traps share the command's preamble line, so its line numbers
/// do not move.
fn exit_recording(command: &str, exit_file: &Path) -> String {
    let quoted = format!("'{}'", exit_file.to_string_lossy().replace('\'', r"'\''"));
    let traps = RECORDED_SIGNALS
        .map(|(name, number)| format!("trap '__frank_signal {name} {}' {name}; ", 128 + number))
        .concat();
    format!(
        "__frank_exit={quoted}; __frank_end=; \
         __frank_signal() {{ __frank_end=\"$2 s\"; printf '%s\\n' \"$__frank_end\" > \"$__frank_exit\"; trap - \"$1\"; kill -s \"$1\" $$; }}; \
         trap 'printf \"%s\\n\" \"${{__frank_end:-$?}}\" > \"$__frank_exit\"' EXIT; \
         {traps}\n{command}"
    )
}

/// The signals sent to end a process that a shell can trap. The crash signals (SEGV, ABRT and the
/// like) are left out, since a trap on a real fault returns into the fault.
const RECORDED_SIGNALS: [(&str, i32); 10] = [
    ("HUP", libc::SIGHUP),
    ("INT", libc::SIGINT),
    ("PIPE", libc::SIGPIPE),
    ("ALRM", libc::SIGALRM),
    ("TERM", libc::SIGTERM),
    ("USR1", libc::SIGUSR1),
    ("USR2", libc::SIGUSR2),
    ("XCPU", libc::SIGXCPU),
    ("XFSZ", libc::SIGXFSZ),
    ("VTALRM", libc::SIGVTALRM),
];

/// The file the supervisor writes a command's exit code to: the capture path with `.exit` appended.
pub(super) fn exit_path(output: &Path) -> PathBuf {
    let mut path = output.as_os_str().to_owned();
    path.push(".exit");
    PathBuf::from(path)
}

/// Atomically replaces the exit file on the calling thread. The record survives a daemon crash,
/// but power loss can leave it missing or empty. Adoption then falls back to the leader's end.
pub(super) fn record_exit(output: &Path, code: i32, normal: bool) {
    let flag = if normal { 'n' } else { 's' };
    let _ = frank_fs::durable_write::atomic_replace(
        &exit_path(output),
        format!("{code} {flag}\n").as_bytes(),
    );
}

/// Awaits the atomic replacement on the blocking pool before reporting the job ended, without
/// waiting for the file or directory to reach disk. The supervisor writes after the shell ends,
/// outside the process group that receives SIGTERM.
pub(super) async fn write_exit_record(output: PathBuf, code: i32, normal: bool) {
    let _ = tokio::task::spawn_blocking(move || record_exit(&output, code, normal)).await;
}

/// The exit code the supervisor recorded and when it wrote it, or `None` while the file is absent
/// or does not hold a code yet.
pub(super) fn read_exit(output: &Path) -> Option<(i32, bool, SystemTime)> {
    let path = exit_path(output);
    let text = std::fs::read_to_string(&path).ok()?;
    let mut tokens = text.split_whitespace();
    let code: i32 = tokens.next()?.parse().ok()?;
    // A bare code with no flag is a legacy file (written before the flag existed, chiefly by the
    // shell's EXIT trap on a normal exit), so it reads as a normal exit.
    let normal = match tokens.next() {
        None => true,
        Some("n") => true,
        Some("s") => false,
        Some(_) => return None,
    };
    let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
    Some((code, normal, modified))
}

/// A job's recorded end, as `read_exit` gives it, except that a job `frank daemon stop --force`
/// killed reads as killed whatever its shell wrote.
pub(super) fn job_exit(output: &Path, pid: u32, leader_start: Option<u64>) -> Option<(i32, bool, SystemTime)> {
    let (code, normal, at) = read_exit(output)?;
    Some(stopped_code(pid as i32, leader_start, Some(at)).map_or((code, normal, at), |killed| (killed, false, at)))
}

/// The end of a leader that is gone and left no exit file: killed when the forced stop ended it, else
/// what `leader_end` read.
pub(super) fn unrecorded_end(pid: u32, leader_start: Option<u64>, end: (i32, bool)) -> (i32, bool) {
    stopped_code(pid as i32, leader_start, None).map_or(end, |killed| (killed, false))
}

/// `None` while the leader still runs. `Some((code, normal))` when this process reaped it, where
/// `normal` says the leader ended by exiting rather than by a signal, or `Some((-1, false))`
/// when it is gone and was not our child, so the code cannot be read. An exec keeps the daemon's
/// pid, so a re-adopted leader is still our child and this returns its real code.
pub(super) fn leader_end(pid: u32, leader_start: Option<u64>) -> Option<(i32, bool)> {
    let pid = pid as i32;
    let mut status = 0;
    // SAFETY: waitpid writes only into `status`, which lives for the call.
    match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } {
        0 => None,
        // ECHILD: not our child. The same process is still running while its start time matches.
        -1 => (!leader_start.is_some_and(|start| start_time(pid) == Some(start)))
            .then_some((-1, false)),
        _ => {
            let status = std::process::ExitStatus::from_raw(status);
            let normal = status.code().is_some();
            Some((exit_code(status), normal))
        }
    }
}

/// The re-adopted job's end when it has already happened: its exit file, or its leader gone.
/// The supervisor checks this before a deadline or cancel kills the group, so a job that ended first keeps its own end.
/// The check reads files and calls `waitpid`, so it runs on the blocking pool.
async fn adopted_end(output: PathBuf, pid: u32, leader_start: Option<u64>) -> Option<(i32, bool)> {
    // A check that panicked reads as not ended yet; the supervisor polls again.
    tokio::task::spawn_blocking(move || adopted_end_now(&output, pid, leader_start))
        .await
        .ok()
        .flatten()
}

fn adopted_end_now(output: &Path, pid: u32, leader_start: Option<u64>) -> Option<(i32, bool)> {
    if let Some((code, normal, _)) = job_exit(output, pid, leader_start) {
        return Some((code, normal));
    }
    // A reaped child has a real code. A leader that is not our child and has gone does not.
    let end = leader_end(pid, leader_start)?;
    // The shell writes its exit file before it ends, so a file written since the read above is the job's code.
    if let Some((recorded, recorded_normal, _)) = job_exit(output, pid, leader_start) {
        return Some((recorded, recorded_normal));
    }
    let (code, normal) = unrecorded_end(pid, leader_start, end);
    if code >= 0 {
        record_exit(output, code, normal);
    }
    Some((code, normal))
}

/// The reply a bash call that waits on this job is built from. The buffer is fed the capture's
/// bytes after the job ends, so it holds the whole run and not the capture's first bytes.
pub(super) struct Settling {
    waiter: Arc<Waiter>,
    buffer: Option<OutputBuffer>,
    /// `[bash] exitGraceMs`: how long the capture must be quiet after the shell exits.
    exit_grace: Duration,
    /// The error that stopped the buffer, which the bash call returns in place of its output.
    failure: Option<anyhow::Error>,
}

impl Settling {
    pub(super) fn new(settle: Settle) -> Self {
        Self {
            waiter: settle.waiter,
            exit_grace: Duration::from_millis(settle.config.exit_grace_ms),
            buffer: Some(OutputBuffer::new(
                settle.limits,
                settle.config,
                settle.scratch_dir,
            )),
            failure: None,
        }
    }

    /// Drops the buffer once the bash call that waits on the job has returned, so nothing spills
    /// for no reader.
    fn release(&mut self) {
        self.buffer = None;
    }

    fn buffered(&self) -> bool {
        self.buffer.is_some()
    }

    /// Completes once the shell's group is gone or the capture has not grown for `exit_grace`, so the
    /// reply holds what a background child writes just after the shell exits. Each write restarts the
    /// grace period.
    async fn drained(&self, path: &Path, pgid: Pgid) {
        let mut size = None;
        let mut grown = Instant::now();
        // A negative pid names the group. It is checked first, so a command with no child left waits
        // for nothing.
        while process_exists(-pgid.get()) {
            let now = tokio::fs::metadata(path).await.ok().map(|meta| meta.len());
            if now != size {
                size = now;
                grown = Instant::now();
            } else if grown.elapsed() >= self.exit_grace {
                return;
            }
            // A twentieth of the grace, the step `stop_stragglers` polls its own grace by.
            sleep(self.exit_grace / 20).await;
        }
    }

    /// Feeds the capture file to the buffer in chunks, until the file ends or the call has left.
    async fn feed_capture(&mut self, path: &Path, chunk_bytes: usize) -> Result<()> {
        let mut file = tokio::fs::File::open(path)
            .await
            .with_context(|| format!("reading capture file {}", capture_name(path)))?;
        let mut chunk = vec![0u8; chunk_bytes];
        while let Some(buffer) = self.buffer.as_mut() {
            let read = file
                .read(&mut chunk)
                .await
                .with_context(|| format!("reading capture file {}", capture_name(path)))?;
            if read == 0 {
                break;
            }
            buffer.append(&chunk[..read]).await?;
        }
        Ok(())
    }

    /// The output for the bash call, or `None` when no call waited on the job or the call has left.
    /// A left call's buffer is dropped with the `Settling` value.
    async fn finish(mut self) -> Option<Result<Output, anyhow::Error>> {
        if self.waiter.has_left() {
            return None;
        }
        if let Some(error) = self.failure.take() {
            return Some(Err(error));
        }
        let buffer = self.buffer.take()?;
        Some(buffer.finish().await)
    }
}

/// Completes when the bash call that waits on the job returns. Without a settle buffer there is
/// nothing to release, so it never completes.
async fn released(settling: Option<&Settling>) {
    match settling {
        Some(settling) => settling.waiter.wait_left().await,
        None => std::future::pending().await,
    }
}

/// Owns one job's shell, its group and its capture until the shell has exited and its group has
/// been ended, or until a timeout or a cancel has killed the group.
pub(super) struct Run {
    pub(super) leader: Leader,
    pub(super) pgid: Pgid,
    pub(super) group: GroupGuard,
    /// The tree's `lanes.maxToolTrees` slot. After `group`, so a dropped `Run` frees it last.
    pub(super) permit: Option<tokio::sync::OwnedSemaphorePermit>,
    /// The capture file the shell writes to; a settle reads it once the job has ended.
    pub(super) output: PathBuf,
    pub(super) cancel: CancellationToken,
    pub(super) timeout: Option<Duration>,
    /// The window a default-limit job gets after its first deadline, as a background job; `None` kills there.
    pub(super) handover_deadline: Option<Duration>,
    pub(super) kill_grace: Duration,
    pub(super) read_chunk_bytes: usize,
    pub(super) settling: Option<Settling>,
}

impl Run {
    pub(super) async fn supervise(self) -> (End, Option<Result<Output, anyhow::Error>>) {
        let Run {
            // Bound first, so a dropped future releases it after the group is killed.
            permit,
            mut leader,
            pgid,
            mut group,
            output,
            cancel,
            timeout,
            mut handover_deadline,
            kill_grace,
            read_chunk_bytes,
            mut settling,
        } = self;
        let mut deadline = timeout.map(|limit| Box::pin(sleep(limit)));
        let mut stop: Option<fn(i32) -> End> = None;
        let mut cancel_claimed = false;
        let (code, normal_exit, drain) = loop {
            tokio::select! {
                ended = leader.wait() => break ended,
                () = cancel.cancelled(), if stop.is_none() => {
                    kill_group(pgid);
                    stop = Some(End::Cancelled);
                    cancel_claimed = true;
                }
                () = until(&mut deadline), if stop.is_none() => {
                    if !cancel.is_cancelled()
                        && let Some(extension) = handover_deadline.take()
                    {
                        // The default deadline hands the job over: one more window as a background job.
                        deadline = Some(Box::pin(sleep(extension)));
                    } else {
                        kill_group(pgid);
                        stop = Some(End::TimedOut);
                    }
                }
                () = released(settling.as_ref()), if settling.as_ref().is_some_and(Settling::buffered) => {
                    if let Some(settling) = settling.as_mut() {
                        settling.release();
                    }
                }
            }
        };
        // The cancel branch may win the select and then the wait returns the leader's own plain
        // exit (it ended before the signal landed); that exit keeps its Exited end, as below.
        if normal_exit && cancel_claimed { stop = None; }
        // Jobs::kill kills the group directly, so the child may exit before the cancel branch runs;
        // a token observed cancelled here still means Cancelled for a signalled end, unless a timeout
        // already claimed it. A plain exit always keeps its Exited end: it ended on its own terms even
        // when no EXIT trap file was left (exec replaced the shell) and a cancel landed after it. For a
        // signalled end the exit file written by the job's own trap proves it was not the kill, and the
        // kill races it, so take the file's word.
        if stop.is_none() && !normal_exit && cancel.is_cancelled() && read_exit(&output).is_none() { stop = Some(End::Cancelled); }
        write_exit_record(output.clone(), code, normal_exit).await;
        // A bash call still waits on the job, so its reply takes what a background child writes until
        // the capture falls idle. The call leaving, a cancel or the deadline ends that wait, and the
        // shell's own exit stands. `Jobs::kill` signals no group whose leader is gone, so a cancel kills
        // it here. Biased, so a group already gone is never signalled.
        if stop.is_none()
            && let Some(waited) = settling.as_mut().filter(|waited| waited.buffered())
        {
            tokio::select! {
                biased;
                () = waited.drained(&output, pgid) => {}
                () = cancel.cancelled() => kill_group(pgid),
                () = until(&mut deadline) => {
                    if !cancel.is_cancelled()
                        && let Some(extension) = handover_deadline.take()
                    {
                        deadline = Some(Box::pin(sleep(extension)));
                    } else {
                        kill_group(pgid);
                    }
                }
                () = waited.waiter.wait_left() => waited.release(),
            }
        }
        // A child that outlived the shell can hold the group id, so the group is ended here on
        // every exit path, not only when a kill ran.
        group.stop_stragglers(kill_grace).await;
        drop(permit);
        let reply = match settling {
            Some(mut settling) => {
                let mut cut_short = None;
                settling.failure = match drain {
                    Drain::Failed(error) => Some(error),
                    Drain::CutShort(reap_grace_ms) => {
                        cut_short = Some(reap_grace_ms);
                        settling.feed_capture(&output, read_chunk_bytes).await.err()
                    }
                    Drain::Whole => settling.feed_capture(&output, read_chunk_bytes).await.err(),
                };
                let mut reply = settling.finish().await;
                if let (Some(Ok(output)), Some(reap_grace_ms)) = (&mut reply, cut_short) {
                    note_cut_short(output, reap_grace_ms);
                }
                reply
            }
            None => None,
        };
        (stop.map_or_else(|| End::of_shell(code, normal_exit), |end| end(code)), reply)
    }
}

/// Owns a re-adopted job's group: a job an earlier process started and this one found still
/// running. Its shell is not this process's child, so its end is read from the exit file, or from
/// the leader's disappearance when no exit file was written.
pub(super) struct Adopted {
    pub(super) pid: u32,
    pub(super) pgid: Pgid,
    pub(super) leader_start: Option<u64>,
    pub(super) output: PathBuf,
    pub(super) cancel: CancellationToken,
    pub(super) deadline: Option<Pin<Box<Sleep>>>,
    pub(super) kill_grace: Duration,
    /// How often the supervisor checks for the exit file or the leader.
    pub(super) poll: Duration,
    /// How long the reaped leader gets before the reap moves on.
    pub(super) reap_grace: Duration,
    pub(super) group: GroupGuard,
}

impl Adopted {
    pub(super) async fn supervise(self) -> End {
        let Adopted {
            pid,
            pgid,
            leader_start,
            output,
            cancel,
            mut deadline,
            kill_grace,
            poll,
            reap_grace,
            mut group,
        } = self;
        let mut stop: Option<fn(i32) -> End> = None;
        let (code, normal_exit) = loop {
            if let Some(end) = adopted_end(output.clone(), pid, leader_start).await {
                break end;
            }
            tokio::select! {
                () = sleep(poll) => {}
                () = cancel.cancelled(), if stop.is_none() => {
                    if let Some(end) = adopted_end(output.clone(), pid, leader_start).await {
                        break end;
                    }
                    kill_group(pgid);
                    stop = Some(End::Cancelled);
                }
                () = until(&mut deadline), if stop.is_none() => {
                    // A job that ended inside the last poll window ended before its deadline: keep its code.
                    if let Some(end) = adopted_end(output.clone(), pid, leader_start).await {
                        break end;
                    }
                    kill_group(pgid);
                    stop = Some(End::TimedOut);
                }
            }
        };
        // A normal end keeps its Exited end even when Jobs::kill's token was set after it ended.
        // A signalled or gone leader (-1) has no end of its own to keep, so the token is the word:
        // Jobs::kill cancels it before SIGKILLing the group, and the leader may already read as
        // gone here. A timeout that claimed the stop keeps its precedence either way.
        if stop.is_none() && !normal_exit && cancel.is_cancelled() { stop = Some(End::Cancelled); }
        group.stop_stragglers(kill_grace).await;
        // The adopted leader may be this process's child after an exec, which keeps the pid
        // without reparenting. Nothing waits on it here, so the reap is the one way it leaves;
        // one still running past its grace registers pending for the daemon's next reap pass.
        if reap_leader(pgid, reap_grace)
            == frank_proc::process_groups::LeaderReap::StillRunning
        {
            frank_proc::process_groups::register_pending_leader(pgid);
        }
        stop.map_or_else(|| End::of_shell(code, normal_exit), |end| end(code))
    }
}
