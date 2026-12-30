//! `frank daemon pause` and `frank daemon resume`: the pause marker, the drain of the running
//! lanes, the `--cancel` form that cancels them one by one, and the count `status` prints. Also the
//! stop gate that `frank daemon stop` takes its action from, moved here from `daemon.rs`.
//!
//! Source: none (new code). The send budget and the reply lines are the ones `daemon.rs` had before.

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use frank_fs::durable_write::durable_write;
use frank_rpc::client::{ClientError, UnixClient};
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::lane_cancel::LaneCancel;
use frank_rpc::commands::lanes::Lanes;
use frank_rpc::daemon::{DaemonPaths, pause_marker};
use frank_rpc::protocol::{PAUSE, RowKind, ServerMsg};
use frank_types::LaneState;

use crate::daemon_out;

/// How long `pause` and `resume` wait for a daemon to answer before they report it silent.
const PAUSE_ANSWER_SECS: u64 = 2;

/// Sends `op` to the daemon on `socket` after a hello, within `PAUSE_ANSWER_SECS`. `None` when the
/// budget runs out. `Some(Ok(None))` when the daemon names no `pause` capability: it is older than
/// minor 15, so the op is not sent (docs/rpc.md: a client checks the capability before a new op).
async fn send_within_budget(
    socket: &Path,
    op: Op,
) -> Option<Result<Option<ServerMsg>, ClientError>> {
    let future = async {
        let mut client = UnixClient::connect(socket).await?;
        if !client.hello().await?.capabilities.has(PAUSE) {
            return Ok(None);
        }
        client.call(op).await.map(Some)
    };
    tokio::time::timeout(Duration::from_secs(PAUSE_ANSWER_SECS), future)
        .await
        .ok()
}

/// The ids of the lanes the daemon holds that are running.
async fn running_lanes(client: &mut UnixClient) -> Result<Vec<String>, ClientError> {
    match client.call(Op::Lanes(Lanes { lane: None, running_or_under: None })).await? {
        ServerMsg::Lanes { lanes, .. } => Ok(lanes
            .into_iter()
            .filter(|lane| lane.kind == RowKind::Lane && lane.state == LaneState::Running)
            .map(|lane| lane.lane)
            .collect()),
        other => Err(ClientError::Protocol(format!(
            "expected the lane list, got {other:?}"
        ))),
    }
}

/// Cancels every running lane on `socket`, one `lane cancel` each. Returns how many it cancelled and
/// each lane it could not cancel with its error: one refusal does not stop the rest.
async fn cancel_running(socket: &Path) -> Result<(usize, Vec<String>), ClientError> {
    let mut client = UnixClient::connect(socket).await?;
    client.hello().await?;
    let running = running_lanes(&mut client).await?;
    let mut cancelled = 0;
    let mut failed = Vec::new();
    for lane in &running {
        match client
            .call(Op::LaneCancel(LaneCancel {
                lane: lane.clone(),
                session: None,
            }))
            .await
        {
            Ok(_) => cancelled += 1,
            Err(error) => failed.push(format!("{lane}: {error}")),
        }
    }
    Ok((cancelled, failed))
}

/// The number of running lanes the paused daemon on `socket` is draining, or `None` when it does
/// not answer. `frank daemon status` and `frank status` print it only while the marker is written.
pub async fn draining_lanes(socket: &Path) -> Option<usize> {
    let mut client = UnixClient::connect(socket).await.ok()?;
    client.hello().await.ok()?;
    running_lanes(&mut client).await.ok().map(|lanes| lanes.len())
}

/// Writes the pause marker first, so a lane started after this line is refused even when no daemon
/// answers, then asks a running daemon to drain its lanes, or with `cancel` to cancel them.
pub async fn pause(paths: &DaemonPaths, cancel: bool) -> ExitCode {
    let marker = pause_marker(paths.dir());
    if let Err(error) = durable_write(&marker, b"paused\n") {
        eprintln!("frank: {error:#}");
        return ExitCode::FAILURE;
    }
    let line = match send_within_budget(&paths.socket(), Op::Pause).await {
        Some(Ok(Some(ServerMsg::Paused { held, .. }))) if !cancel => format!(
            "paused (draining {held} lanes): running lanes finish; new lanes refused until `frank daemon resume`"
        ),
        Some(Ok(Some(ServerMsg::Paused { .. }))) => match cancel_running(&paths.socket()).await {
            Ok((_, failed)) if !failed.is_empty() => {
                for line in &failed {
                    eprintln!("frank: could not cancel {line}");
                }
                return ExitCode::FAILURE;
            }
            Ok((cancelled, _)) => format!(
                "paused: {cancelled} running lane(s) cancelled; new lanes refused until `frank daemon resume`"
            ),
            Err(error) => {
                eprintln!("frank: cancel the running lanes: {error}");
                return ExitCode::FAILURE;
            }
        },
        Some(Ok(None)) => {
            eprintln!(
                "frank: the daemon on {} is an older build with no pause (protocol minor below 15): the marker is written but that daemon does not read it; run `frank daemon restart` to put this build's daemon in place",
                paths.socket().display()
            );
            return ExitCode::FAILURE;
        }
        Some(Err(ClientError::NotRunning)) => {
            "daemon not running: pause marker written; the next start comes up paused".to_owned()
        }
        _ => format!(
            "daemon did not answer within {PAUSE_ANSWER_SECS} s: pause marker written; it drains running lanes when it answers"
        ),
    };
    daemon_out::code(daemon_out::line(line), ExitCode::SUCCESS)
}

/// What action a stop should take based on the daemon state and user input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopGate {
    /// Do not send SIGTERM; wait for the daemon to finish draining and exit.
    Wait,
    /// Send SIGTERM and stop the daemon.
    Signal,
    /// Ask the user whether to stop the daemon.
    Ask,
    /// Refuse to stop.
    Refuse,
}

/// Decides what action a stop should take.
/// - If draining and not forced, wait for the daemon to finish.
/// - If no lanes run (an unknown count is not zero), or force (including a draining daemon),
///   signal the daemon.
/// - If stdin is a tty, ask the user.
/// - Otherwise refuse.
pub(crate) fn stop_gate(
    lanes_running: Option<usize>,
    draining: bool,
    force: bool,
    stdin_is_tty: bool,
) -> StopGate {
    if draining && !force {
        StopGate::Wait
    } else if lanes_running == Some(0) || force {
        StopGate::Signal
    } else if stdin_is_tty {
        StopGate::Ask
    } else {
        StopGate::Refuse
    }
}

/// Removes the pause marker, then tells a running daemon to resume. Starts nothing.
pub async fn resume(paths: &DaemonPaths) -> ExitCode {
    let marker = pause_marker(paths.dir());
    match std::fs::remove_file(&marker) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return daemon_out::code(daemon_out::line("not paused"), ExitCode::SUCCESS);
        }
        Err(error) => {
            eprintln!("frank: remove {}: {error}", marker.display());
            return ExitCode::FAILURE;
        }
    }
    let _ = send_within_budget(&paths.socket(), Op::Resume).await;
    daemon_out::code(
        daemon_out::line(format_args!(
            "resumed: {} removed; nothing was started",
            marker.display()
        )),
        ExitCode::SUCCESS,
    )
}
