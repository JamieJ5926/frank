//! The `ps` reads `frank doctor` shares: the process table, the daemon pids of one agent directory,
//! and the peer tunnels whose parent is no live daemon.

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// One row of the process table: `pid`, `ppid`, elapsed time and the argument tokens.
struct Row<'a> {
    pid: u32,
    ppid: u32,
    etime: &'a str,
    args: Vec<&'a str>,
}

/// The shared `ps` read. `daemon_pids` and `tunnels_check` both parse this one table.
pub(crate) fn process_table(secs: u64) -> Option<String> {
    ps(&["-A", "-o", "pid=,ppid=,etime=,args="], secs)
}

fn rows(table: &str) -> Vec<Row<'_>> {
    table
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some(Row {
                pid: fields.next()?.parse().ok()?,
                ppid: fields.next()?.parse().ok()?,
                etime: fields.next()?,
                args: fields.collect(),
            })
        })
        .collect()
}

fn argv0<'a>(args: &[&'a str]) -> Option<&'a str> {
    args.first()?.rsplit('/').next()
}

/// Pids whose argv0 is `frank-daemon` and whose `--dir` is this daemon directory. Other
/// agent directories have their own daemons, so a machine-wide count is not a duplicate.
pub(crate) fn daemon_pids(dir: &Path, table: Option<&str>) -> Vec<u32> {
    let Some(table) = table else {
        return Vec::new();
    };
    let dir = dir.to_string_lossy();
    rows(table)
        .iter()
        .filter(|row| argv0(&row.args) == Some("frank-daemon") && serves_dir(&row.args, &dir))
        .map(|row| row.pid)
        .collect()
}

/// The `-L` socket of a peer tunnel `ssh` that `forward.rs` started, or `None` for any other row.
fn tunnel_local<'a>(args: &[&'a str]) -> Option<&'a str> {
    let tunnel = argv0(args) == Some("ssh")
        && args.contains(&"-N")
        && args.contains(&"StreamLocalBindUnlink=yes");
    if !tunnel {
        return None;
    }
    let index = args.iter().position(|arg| *arg == "-L")?;
    args.get(index + 1).copied()
}

pub struct Orphan {
    pub pid: u32,
    pub age: String,
    pub local: String,
}

/// A peer tunnel whose parent pid is not a live `frank-daemon`. The parent is checked, not ppid 1.
pub fn orphan_tunnels(table: &str) -> Vec<Orphan> {
    let rows = rows(table);
    let daemons: HashSet<u32> = rows
        .iter()
        .filter(|row| argv0(&row.args) == Some("frank-daemon"))
        .map(|row| row.pid)
        .collect();
    rows.iter()
        .filter_map(|row| {
            let local = tunnel_local(&row.args)?;
            (!daemons.contains(&row.ppid)).then(|| Orphan {
                pid: row.pid,
                age: row.etime.to_owned(),
                local: local.to_owned(),
            })
        })
        .collect()
}

pub(crate) fn serves_dir(args: &[&str], dir: &str) -> bool {
    let mut fields = args.iter().copied();
    while let Some(field) = fields.next() {
        if field == "--dir" {
            return fields.next() == Some(dir);
        }
        if let Some(value) = field.strip_prefix("--dir=") {
            return value == dir;
        }
    }
    false
}

/// Runs `command` and waits at most `secs` for it. On the deadline the child is SIGKILLed; the
/// waiter thread then reaps it, so no zombie remains. `None` when it did not run, timed out or
/// failed to wait.
pub(crate) fn bounded(command: &mut Command, secs: u64) -> Option<std::process::Output> {
    let child = command.spawn().ok()?;
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(output) => output.ok(),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // SAFETY: kill reads no memory; a stale pid only makes it return an error.
            let _ = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            None
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => None,
    }
}

/// `ps` with `args`, bounded to `secs`; `None` when it failed or timed out.
pub(crate) fn ps(args: &[&str], secs: u64) -> Option<String> {
    let output = bounded(
        Command::new("ps")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
        secs,
    )?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}
