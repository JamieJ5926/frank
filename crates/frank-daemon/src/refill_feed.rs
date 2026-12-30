//! The refill feed. `lanes.refillFeedCommand` runs every `lanes.refillFeedSecs` seconds from the
//! daemon's `--cwd`, on a thread of its own, so the event loop never waits on the GitHub read the
//! shipped `tools/refill-bridge.py` makes. The command fills the orch store the pool reads from
//! (`program.store`) with one unit per open issue that carries a label in `includeLabels`, no `excludeLabels` label and no `visualKeywords` title word, in `priorityLabels` order within one run where possible, so a pool whose store is empty has work when a
//! settle leaves room (an earlier issue). Both keys are off by default, and the feed never writes a store
//! the bridge refuses: `tools/refill-filters.json` stays the one owner of that list.
//!
//! `lanes.refillSource` names where the work comes from. Every run gets it as `FRANK_REFILL_SOURCE`,
//! comma-joined and empty when the list is empty; the command does the choosing.
//!
//! A run is bounded by `lanes.refillFeedTimeoutSecs`: its process group is killed at the deadline,
//! as `notify.rs` kills the notify command, so a stalled read ends one run and the next interval
//! starts another. The command's last line goes to `daemon.log` as `refill feed: ...`, or as
//! `refill feed failed` with its stderr's last line, so a run that stops leaves one line naming why.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use frank_proc::process_groups::{Pgid, kill_group};

/// The variable that carries `lanes.refillSource` to the feed command.
const REFILL_SOURCE_ENV: &str = "FRANK_REFILL_SOURCE";

/// Start the interval, or do nothing when `secs` is `0` or `command` is empty. The first run comes
/// one interval after the start, so the start's own top-up runs first. `timeout_secs` bounds each
/// run, and `0` counts as 1.
pub fn start(
    secs: u32,
    command: &str,
    sources: &str,
    timeout_secs: u32,
    cwd: &Path,
    agent_dir: &Path,
    agent_dir_env: &str,
) {
    if secs == 0 || command.trim().is_empty() {
        return;
    }
    let (command, sources, cwd, agent_dir, agent_dir_env) = (
        command.to_owned(),
        sources.to_owned(),
        cwd.to_path_buf(),
        agent_dir.to_path_buf(),
        agent_dir_env.to_owned(),
    );
    let timeout = Duration::from_secs(u64::from(timeout_secs.max(1)));
    let thread = std::thread::Builder::new()
        .name("frank-refill-feed".to_owned())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(u64::from(secs)));
                run(
                    &command,
                    &sources,
                    &cwd,
                    &agent_dir,
                    &agent_dir_env,
                    timeout,
                );
            }
        });
    if let Err(error) = thread {
        eprintln!("frank-daemon: no thread for the refill feed: {error}");
    }
}

fn run(
    command: &str,
    sources: &str,
    cwd: &Path,
    agent_dir: &Path,
    agent_dir_env: &str,
    timeout: Duration,
) {
    let mut child = match Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .env(agent_dir_env, agent_dir)
        .env(REFILL_SOURCE_ENV, sources)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("frank-daemon: refill feed: cannot run `{command}`: {error}");
            return;
        }
    };
    // The pipes are read on their own threads, so a command that writes a lot never blocks on a
    // full pipe while the deadline is watched.
    let stdout = read_pipe(child.stdout.take());
    let stderr = read_pipe(child.stderr.take());
    let status = wait_bounded(child, timeout);
    let Some(status) = status else {
        // A killed run's output is not read: a command that forked a child holding the pipes would
        // hold the read past the deadline.
        eprintln!(
            "frank-daemon: refill feed killed: no exit within lanes.refillFeedTimeoutSecs ({}s)",
            timeout.as_secs()
        );
        return;
    };
    // Once the child has exited, its output is taken for at most one more timeout, so a forked
    // child that kept a pipe open cannot hold the feed thread past that.
    let out = stdout.recv_timeout(timeout).unwrap_or_default();
    let err = stderr.recv_timeout(timeout).unwrap_or_default();
    if status.success() {
        eprintln!(
            "frank-daemon: refill feed: {}",
            last_line(&out, "printed nothing")
        );
    } else {
        eprintln!(
            "frank-daemon: refill feed failed ({status}): {}",
            last_line(&err, "printed nothing")
        );
    }
}

/// Wait for the child to exit, up to `timeout`. A thread of its own reaps it and sends its status,
/// so the wait is one channel receive with the deadline. At the deadline the process group is killed
/// and `None` is returned, so a command that forks cannot outlive the run; the reaping thread then
/// collects the child.
pub(crate) fn wait_bounded(mut child: Child, timeout: Duration) -> Option<ExitStatus> {
    let pgid = Pgid::new(child.id());
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(child.wait());
    });
    match receiver.recv_timeout(timeout) {
        Ok(Ok(status)) => Some(status),
        _ => {
            if let Some(group) = pgid {
                kill_group(group);
            }
            None
        }
    }
}

/// Read a pipe to its end on a thread of its own and send the text, lossily decoded so one byte
/// that is not UTF-8 does not drop the whole line. The thread ends when every writer of the pipe is gone.
pub(crate) fn read_pipe(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        let _ = sender.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    receiver
}

/// The last non-blank line of `text`, or `empty` when it has none. The last line is where a
/// script's failure reason ends up, after any traceback above it.
pub(crate) fn last_line<'a>(text: &'a str, empty: &'a str) -> &'a str {
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(empty)
}
