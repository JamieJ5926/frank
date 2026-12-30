//! PTY execution for a `bash` call with `pty: true`: the command runs under a pseudo-terminal, so
//! a program that insists on a tty (`tty`, an interactive prompt, a pager) behaves as it does in a
//! terminal. It is a background job whose call waits for it. Output is one merged stream, as a
//! terminal shows it, and a thread copies it into the job's capture file as it arrives, so what was
//! printed outlives the process that holds the terminal.
//!
//! Source: old Frank `crates/frank_natives/src/terminal.rs` (`pty_run`, `pty_spawn`,
//! `is_pty_eof`), earlier Frank b134a9536. Reshaped: the shell and command text replace a
//! program plus argument list, the size and grace are `PtyConfig` fields rather than constants,
//! the output goes to a file rather than memory, and errors are `anyhow`.

use std::fs::File;
use std::io::{Read, Write};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use frank_machine::host::bash_config::PtyConfig;
use frank_proc::process_groups::{
    GroupGuard, Pgid, in_lane, kill_group, lower_child_priority, spawn_blocking_owned,
    tool_nice_for,
};
use portable_pty::{Child, CommandBuilder, PtyPair, PtySize, native_pty_system};
use tokio::sync::oneshot;

use super::output::Output;
use crate::jobs::JobRequest;

/// A command running under a pseudo-terminal. Two threads own the terminal: one copies its output
/// into the capture file, the other waits for the child.
pub(crate) struct PtyChild {
    pid: u32,
    ended: oneshot::Receiver<PtyEnd>,
}

/// How a pty command ended.
pub(crate) struct PtyEnd {
    /// The child's exit code; -1 when it could not be waited for.
    pub(crate) code: i32,
    /// The child exited by itself, not by a signal.
    pub(crate) normal: bool,
    pub(crate) drain: Drain,
}

/// What became of the output the terminal still held when its command ended.
pub(crate) enum Drain {
    /// All of it is in the capture file.
    Whole,
    /// A process that left the group held the terminal open for these `bash.pty.reapGraceMs`
    /// milliseconds, so the capture may miss the end.
    CutShort(u64),
    /// The terminal could not be read, or the capture file could not be written.
    Failed(anyhow::Error),
}

impl PtyChild {
    /// The child's pid, which is also its group id: portable-pty starts it as a session leader.
    pub(crate) fn id(&self) -> u32 {
        self.pid
    }

    /// Completes once the child is reaped and its output is in the capture file. Cancel safe.
    pub(crate) async fn wait(&mut self) -> PtyEnd {
        (&mut self.ended).await.unwrap_or_else(|_| PtyEnd {
            code: -1,
            normal: false,
            drain: Drain::Failed(anyhow!("the pty task ended")),
        })
    }
}

/// Says in `output` that the drain ended at the grace, so the text and any spill file may miss the
/// end of the run.
pub(crate) fn note_cut_short(output: &mut Output, reap_grace_ms: u64) {
    output.partial = true;
    output.text.push_str(&format!(
        "\n\n[Output cut: bash.pty.reapGraceMs ({reap_grace_ms}) ended the capture early. Line counts and any saved file cover only what was kept.]"
    ));
}

/// Starts the request's command under a pseudo-terminal, with `capture` taking its output. The
/// group comes back tracked, under the calling lane. Dropping this future drops the guard with the
/// discarded result, which kills the group.
pub(crate) async fn spawn(
    request: &JobRequest,
    config: PtyConfig,
    capture: &File,
) -> Result<(PtyChild, GroupGuard)> {
    let command = builder(request)?;
    let capture = capture
        .try_clone()
        .context("duplicating the capture file")?;
    // Read here, on the calling task: the lane is a task-local.
    let nice = tool_nice_for(request.tool_nice, in_lane());
    spawn_blocking_owned(move || start(command, config, nice, capture))
        .await
        .context("the pty task ended")?
}

/// The shell invocation, under the call's sandbox, so a pty call is confined like a piped one.
fn builder(request: &JobRequest) -> Result<CommandBuilder> {
    if request.shell.as_os_str().is_empty() {
        bail!("pty run needs a shell");
    }
    let wrapped = request.sandbox.command(&request.shell, &request.cwd)?;
    let wrapped = wrapped.as_std();
    let mut builder = CommandBuilder::new(wrapped.get_program());
    builder.args(wrapped.get_args());
    builder.arg(&request.shell_flag);
    builder.arg(&request.command);
    builder.cwd(&request.cwd);
    for name in &request.unset {
        builder.env_remove(name);
    }
    for (key, value) in &request.env {
        builder.env(key, value);
    }
    Ok(builder)
}

/// Opens the terminal and starts the child and the two threads. Blocking.
fn start(
    command: CommandBuilder,
    config: PtyConfig,
    nice: u8,
    mut capture: File,
) -> Result<(PtyChild, GroupGuard)> {
    let terminal = native_pty_system()
        .openpty(PtySize {
            rows: config.rows.clamp(5, 200),
            cols: config.cols.clamp(20, 400),
            pixel_width: 0,
            pixel_height: 0,
        })
        .context("opening a pty")?;
    // The reader is parked before the child exists, and the parent's slave handle stays open until
    // the child is reaped: a pty throws away master input once its last slave handle closes, so a
    // reader that has not reached read(2) yet would lose everything a short-lived child wrote.
    let mut reader = terminal
        .master
        .try_clone_reader()
        .context("opening the pty reader")?;
    let (failed, drained) = mpsc::channel::<anyhow::Error>();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        let mut failure = None;
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    // After a failed write the reads go on, or the command would block on a full
                    // terminal and never end.
                    if failure.is_none()
                        && let Err(error) = capture.write_all(&chunk[..n])
                    {
                        failure = Some(anyhow!("writing the pty output: {error}"));
                    }
                }
                Err(error) if is_pty_eof(&error) => break,
                Err(error) => {
                    failure.get_or_insert(anyhow!("reading the pty output: {error}"));
                    break;
                }
            }
        }
        if let Some(failure) = failure {
            let _ = failed.send(failure);
        }
    });

    let child = terminal
        .slave
        .spawn_command(command)
        .map_err(|error| anyhow!("starting the pty command: {error}"))?;
    let pid = child
        .process_id()
        .context("the pty command has no process id")?;
    let pgid = Pgid::new(pid).context("the pty command has no process id")?;
    lower_child_priority(pid, nice);
    let group = GroupGuard::track(pgid);
    let (done, ended) = oneshot::channel();
    std::thread::spawn(move || {
        let _ = done.send(finish(child, pgid, terminal, &drained, config.reap_grace_ms));
    });
    Ok((PtyChild { pid, ended }, group))
}

/// Waits for the child, ends what is left of its group, closes the terminal and waits for the
/// reader to copy what it still held. Blocking.
fn finish(
    mut child: Box<dyn Child + Send + Sync>,
    pgid: Pgid,
    terminal: PtyPair,
    drained: &mpsc::Receiver<anyhow::Error>,
    reap_grace_ms: u64,
) -> PtyEnd {
    let (code, normal) = match child.wait() {
        Ok(status) => (status.exit_code() as i32, status.signal().is_none()),
        Err(_) => (-1, false),
    };
    // A descendant that outlived the shell dies with its group, so it cannot hold the slave open.
    kill_group(pgid);
    drop(terminal);
    let drain = match drained.recv_timeout(Duration::from_millis(reap_grace_ms)) {
        Ok(error) => Drain::Failed(error),
        Err(mpsc::RecvTimeoutError::Timeout) => Drain::CutShort(reap_grace_ms),
        Err(mpsc::RecvTimeoutError::Disconnected) => Drain::Whole,
    };
    PtyEnd {
        code,
        normal,
        drain,
    }
}

/// The pty master reports EIO once the slave side has closed instead of a zero-byte read. That one
/// error is EOF; every other read error is real.
fn is_pty_eof(error: &std::io::Error) -> bool {
    cfg!(unix) && error.raw_os_error() == Some(5)
}
