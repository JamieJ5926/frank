//! The machine-wide guard: one flock file that every daemon on the machine takes before it serves,
//! so a second daemon cannot run beside a live one. The holder writes its pid and agent directory
//! into the file after it locks. The kernel drops the lock when the holder dies, so a file left
//! behind by a dead daemon names a holder that no longer exists and the next take overwrites it.

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use frank_rpc::daemon::FileLock;

/// Held for the daemon's lifetime; the flock is released when it drops.
#[derive(Debug)]
pub struct MachineGuard {
    _lock: FileLock,
}

/// The daemon that holds the guard, as its file names it. Either part is `None` when the file is
/// empty or unparsable, for example a holder that has locked but not written yet.
#[derive(Debug, PartialEq, Eq)]
pub struct Holder {
    pid: Option<u32>,
    agent_dir: Option<String>,
}

impl Holder {
    fn parse(text: &str) -> Self {
        let mut lines = text.lines();
        let pid = lines.next().and_then(|line| line.trim().parse().ok());
        let agent_dir = lines
            .next()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
            .map(str::to_owned);
        Self { pid, agent_dir }
    }
}

impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.pid, &self.agent_dir) {
            (Some(pid), Some(dir)) => write!(f, "pid {pid}, agent directory {dir}"),
            (Some(pid), None) => write!(f, "pid {pid}, agent directory unknown"),
            (None, Some(dir)) => write!(f, "pid unknown, agent directory {dir}"),
            (None, None) => write!(f, "pid and agent directory unknown"),
        }
    }
}

/// The refusal line a daemon logs and prints when another daemon holds the guard.
pub fn refusal(file: &Path, holder: &Holder) -> String {
    format!(
        "another frank daemon holds the machine guard {} ({holder}); to run this one beside it, set daemon.machineGuard = false in this agent directory's settings.toml",
        file.display()
    )
}

/// Take the guard at `file` without waiting. On success the file names this process and its agent
/// directory; when another live daemon holds it, the file's text comes back as the [`Holder`].
pub fn take(file: &Path, agent_dir: &Path) -> io::Result<Result<MachineGuard, Holder>> {
    let lock = match FileLock::try_exclusive(file) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            let text = fs::read_to_string(file).unwrap_or_default();
            return Ok(Err(Holder::parse(&text)));
        }
        Err(error) => return Err(error),
    };
    // In place, not durable_write: a rename would swap the inode the flock is held on.
    fs::write(
        file,
        format!("{}\n{}\n", std::process::id(), agent_dir.display()),
    )?;
    Ok(Ok(MachineGuard { _lock: lock }))
}
