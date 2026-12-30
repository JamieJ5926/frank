//! The one scratch sweep a daemon runs after it starts. `lanes.scratchSweep` names the command and
//! is empty by default, so by default no sweep runs. A configured command deletes landed scratch
//! units and stops the scratch daemons pinning them; with `--discard` also unlanded scratch no
//! running lane uses. When set, it runs once, on a thread of its own, so the event loop never
//! waits on the minutes a walk of the scratch root takes, and it is the only caller: no timer, no
//! second daemon. `tools/scratch.sh` stays the one owner of what is deleted and why.
//!
//! The command's last line goes to `daemon.log`, so one start leaves one `scratch sweep:` line with
//! the byte count the script freed. A clean whose roster is unreadable deletes nothing and
//! exits 75, so the daemon logs `scratch sweep failed (exit status: 75)` instead.
//!
//! A sweep is bounded by its timeout, as a refill feed run is: its process group is killed at the
//! deadline, so a stalled sweep cannot leave its children running.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::refill_feed::{last_line, read_pipe, wait_bounded};

/// Run `command` from `cwd` on its own thread. The program is the first word. A relative one with a
/// `/` in it resolves against `cwd`, and one that is not there is a project with nothing to sweep,
/// so it is skipped without a line. `agent_dir_env` is the variable that names the agent directory,
/// so a `frank lane list` inside the command asks this daemon and not the default one. `timeout`
/// bounds the run; the caller names it.
pub fn start(command: &str, cwd: &Path, agent_dir: &Path, agent_dir_env: &str, timeout: Duration) {
    let mut words = command.split_whitespace();
    let Some(program) = words.next() else {
        return;
    };
    let program = if program.contains('/') && Path::new(program).is_relative() {
        cwd.join(program)
    } else {
        PathBuf::from(program)
    };
    if program.is_absolute() && !program.exists() {
        return;
    }
    let args: Vec<String> = words.map(str::to_owned).collect();
    let (cwd, agent_dir, agent_dir_env) = (
        cwd.to_path_buf(),
        agent_dir.to_path_buf(),
        agent_dir_env.to_owned(),
    );
    let thread = std::thread::Builder::new()
        .name("frank-scratch-sweep".to_owned())
        .spawn(move || {
            let mut child = match Command::new(&program)
                .args(&args)
                .current_dir(&cwd)
                .env(&agent_dir_env, &agent_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn()
            {
                Ok(child) => child,
                Err(error) => {
                    eprintln!(
                        "frank-daemon: scratch sweep: cannot run {}: {error}",
                        program.display()
                    );
                    return;
                }
            };
            // The pipes are read on their own threads, so a sweep that writes a lot never blocks on
            // a full pipe while the deadline is watched.
            let stdout = read_pipe(child.stdout.take());
            let stderr = read_pipe(child.stderr.take());
            let Some(status) = wait_bounded(child, timeout) else {
                eprintln!(
                    "frank-daemon: scratch sweep killed: no exit within {}s",
                    timeout.as_secs()
                );
                return;
            };
            let out = stdout.recv_timeout(timeout).unwrap_or_default();
            let err = stderr.recv_timeout(timeout).unwrap_or_default();
            if status.success() {
                eprintln!(
                    "frank-daemon: scratch sweep: {}",
                    last_line(&out, "printed nothing")
                );
            } else {
                eprintln!(
                    "frank-daemon: scratch sweep failed ({status}): {}",
                    last_line(&err, "printed nothing")
                );
            }
        });
    if let Err(error) = thread {
        eprintln!("frank-daemon: no thread to run the scratch sweep: {error}");
    }
}
