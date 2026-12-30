//! Runs `daemon.notifyCommand` when work stops: an unclean previous exit, a daemon exit or exec-reload,
//! a provider declared down, spend at `lanes.dailyWarnPercent`, or disk under `gate.diskFloorGb` at
//! admission. The command runs under `sh -c`, with the event text on its stdin and in
//! `FRANK_NOTIFY_TEXT`. An empty command is off.
//!
//! The command is not kept in the daemon's process group, so the shutdown reaper does not kill it
//! before it has delivered the event. It is killed, with its group, after `daemon.notifyTimeoutSecs`.
//! `send` runs it on a thread and returns at once; `start` runs it on a blocking thread and returns
//! the handle, so a caller can release its locks before it awaits delivery; `send_and_wait` is
//! `start` followed by the await, for the events the process exits right after, without holding the
//! runtime thread. `send_blocking` runs it inline, for the one caller that cannot await.

use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use frank_settings::Settings;
use frank_settings::daemon::DaemonSettings;
use frank_proc::process_groups::{Pgid, kill_group};

pub struct Run {
    command: String,
    timeout: Duration,
    text: String,
}

pub fn plan(settings: &Settings, text: &str) -> Option<Run> {
    let daemon = settings.get::<DaemonSettings>();
    if daemon.notify_command.is_empty() {
        return None;
    }
    Some(Run {
        command: daemon.notify_command.clone(),
        timeout: Duration::from_secs(daemon.notify_timeout_secs),
        text: text.to_owned(),
    })
}

/// Runs the notify command for `text` on a thread and returns at once.
pub fn send(settings: &Settings, text: &str) {
    if let Some(run) = plan(settings, text) {
        std::thread::spawn(move || run_bounded(run));
    }
}

/// Starts the notify command for `text` on a blocking thread and returns its handle, or `None`
/// when no command is configured. The caller awaits the handle when it must wait for delivery.
pub fn start(settings: &Settings, text: &str) -> Option<tokio::task::JoinHandle<()>> {
    let run = plan(settings, text)?;
    Some(tokio::task::spawn_blocking(move || run_bounded(run)))
}

/// Starts `command` for `text` on a blocking thread and returns its handle, or `None` when the
/// command is empty. Unlike `start`, the command comes from the caller (`inbox.remindNotifyCommand`).
pub fn start_command(
    command: &str,
    timeout_secs: u64,
    text: &str,
) -> Option<tokio::task::JoinHandle<()>> {
    if command.is_empty() {
        return None;
    }
    let run = Run {
        command: command.to_owned(),
        timeout: Duration::from_secs(timeout_secs),
        text: text.to_owned(),
    };
    Some(tokio::task::spawn_blocking(move || run_bounded(run)))
}

/// Runs the notify command for `text` and returns when it has finished or been killed, without
/// blocking the runtime thread.
pub async fn send_and_wait(settings: &Settings, text: &str) {
    if let Some(handle) = start(settings, text) {
        let _ = handle.await;
    }
}

/// The exec-reload notice, sent once the handover has landed and just before the exec.
pub async fn send_exec_notice(daemon: &crate::Daemon, version_line: &str) {
    send_and_wait(
        daemon.lanes().settings(),
        &format!("frank-daemon: exec-reload: exec of build {version_line}"),
    )
    .await;
}

/// The notice a reload that was refused or cancelled sends in place of an exec, so the notify command
/// learns no exec followed. `why` is the reason the handover was refused or cancelled.
pub async fn send_cancel(daemon: &crate::Daemon, version_line: &str, why: &str) {
    send_and_wait(
        daemon.lanes().settings(),
        &format!(
            "frank-daemon: exec-reload cancelled: build {version_line} was not exec'd ({why})"
        ),
    )
    .await;
}

/// Runs the notify command for `text` inline and returns when it has finished or been killed.
/// Only `signal_drain::force_exit` uses this: it is a synchronous `-> !` exit that cannot await.
pub fn send_blocking(settings: &Settings, text: &str) {
    if let Some(run) = plan(settings, text) {
        run_bounded(run);
    }
}

pub fn run_bounded(run: Run) {
    let mut child = match Command::new("sh")
        .arg("-c")
        .arg(&run.command)
        .env("FRANK_NOTIFY_TEXT", &run.text)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("frank-daemon: notify command failed: {error}");
            return;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(format!("{}\n", run.text).as_bytes());
    }
    let deadline = Instant::now() + run.timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => break,
        }
    }
    if let Some(group) = Pgid::new(child.id()) {
        kill_group(group);
    }
    let _ = child.wait();
}

// Source: crates/frank-daemon/src/notify.rs at cd5a1377ec8
