//! `frank awake on|off|status`: the daemon's keep-awake hold, asked over the daemon socket. The verb
//! starts no daemon, and `frank status` and `frank doctor` print the same line through `status_line`.

use std::future::Future;
use std::time::Duration;

use anyhow::{Result, bail};
use frank_runtime::runtime::setup::Setup;
use frank_settings::daemon::DaemonSettings;
use frank_rpc::client::UnixClient;
use frank_rpc::commands::awake::AwakeAction;
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::host::CALL_TIMED_OUT;
use frank_rpc::protocol::AwakeState;

use crate::daemon_spawn;

/// Runs `action` on the daemon and prints its state line. With no daemon, `status` prints
/// `awake: not held`, and `on` and `off` fail with `daemon not running`. A live daemon that does not
/// answer the probe is unknown, never `not held`: `status` prints `awake: unknown`, and `on` and `off`
/// fail with the same reason. A status error prints as `awake: unknown` too; `on` and `off` propagate it.
pub async fn run(action: AwakeAction, trust_override: Option<bool>) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let paths = DaemonPaths::resolve(
        &setup.global_only.settings.get::<DaemonSettings>().dir,
        &setup.agent_dir,
    )?;
    match ask(&paths, action).await {
        Ok(Reply::State(state)) => println!("{}", line(Some(&state))),
        Ok(Reply::Silent(pid)) if action == AwakeAction::Status => {
            println!("{}", unknown(&silent(pid)))
        }
        Ok(Reply::Silent(pid)) => bail!("{}", silent(pid)),
        Ok(Reply::Absent) if action == AwakeAction::Status => println!("{}", line(None)),
        Ok(Reply::Absent) => bail!("daemon not running"),
        Err(error) if action == AwakeAction::Status => {
            println!("{}", unknown(&format!("{error:#}")))
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

/// The awake line `status` and `doctor` print. A daemon that answers with an error prints the error,
/// so a broken daemon never reads as `not held`.
pub async fn status_line(paths: &DaemonPaths) -> String {
    match ask(paths, AwakeAction::Status).await {
        Ok(Reply::State(state)) => line(Some(&state)),
        Ok(Reply::Absent) => line(None),
        Ok(Reply::Silent(pid)) => unknown(&silent(pid)),
        Err(error) => unknown(&format!("{error:#}")),
    }
}

/// What `ask` learned: the daemon's state, a live holder that did not answer the probe, or no holder.
enum Reply {
    State(AwakeState),
    Silent(u32),
    Absent,
}

/// Asks the daemon for its keep-awake state after `action`. A probe that gets no answer is checked
/// against the lifetime lock: a live holder is `Silent`, not `Absent`.
async fn ask(paths: &DaemonPaths, action: AwakeAction) -> Result<Reply> {
    ask_bounded(paths, action, call_limit()).await
}

/// [`ask`] with an explicit bound, so a test can use a short deadline without publishing settings.
async fn ask_bounded(
    paths: &DaemonPaths,
    action: AwakeAction,
    limit: Option<Duration>,
) -> Result<Reply> {
    if daemon_spawn::probe(&paths.socket()).await.is_none() {
        return Ok(match daemon_spawn::holder(paths) {
            Some(holder) => Reply::Silent(holder.pid),
            None => Reply::Absent,
        });
    }
    let state = within_call(limit, async {
        let mut client = UnixClient::connect(&paths.socket()).await?;
        client.awake(action).await
    })
    .await?;
    Ok(Reply::State(state))
}

/// Runs `work` under `limit`. A stall comes back as `daemon call timed out`, the same words a chat
/// call uses, instead of waiting forever.
pub async fn within_call<T, E>(
    limit: Option<Duration>,
    work: impl Future<Output = Result<T, E>>,
) -> Result<T>
where
    E: std::fmt::Display,
{
    match limit {
        Some(limit) => match tokio::time::timeout(limit, work).await {
            Ok(result) => result.map_err(|error| anyhow::anyhow!("{error}")),
            Err(_elapsed) => Err(anyhow::anyhow!(CALL_TIMED_OUT)),
        },
        None => work.await.map_err(|error| anyhow::anyhow!("{error}")),
    }
}

/// The chat-call deadline (`rpc.callTimeoutSecs`). Zero, the row's "no deadline", stays unbounded.
pub fn call_limit() -> Option<Duration> {
    let limit = frank_runtime::rpc_port::call_deadline();
    (!limit.is_zero()).then_some(limit)
}

fn silent(pid: u32) -> String {
    format!("daemon pid {pid} did not answer the probe")
}

fn unknown(reason: &str) -> String {
    format!("awake: unknown ({reason})")
}

/// `awake: held by frank (N lanes)` while the daemon holds a sleep assertion, else `awake: not held`.
fn line(state: Option<&AwakeState>) -> String {
    match state {
        Some(state) if state.held => format!("awake: held by frank ({} lanes)", state.lanes),
        _ => "awake: not held".to_owned(),
    }
}

