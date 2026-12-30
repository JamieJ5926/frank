//! The status probe and the connection-cut test it shares with the lane verbs: a connection the
//! daemon closed or never answered, as opposed to a refusal it sent.

use std::time::{Duration, Instant};

use frank_rpc::client::{ClientError, UnixClient};
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::protocol::DaemonStatus;

use crate::daemon_spawn;

/// True for a connection the daemon closed or never answered, not for a refusal it sent.
pub fn connection_cut(error: &ClientError) -> bool {
    match error {
        ClientError::NotRunning | ClientError::Closed => true,
        ClientError::Io(error) => !frank_rpc::is_bad_record(error),
        _ => false,
    }
}

/// True while a reload is in flight, or a daemon that is not draining holds the lifetime lock.
/// A reload is tested first: reading the holder briefly takes the lock the new image wants.
fn reloading(paths: &DaemonPaths) -> bool {
    daemon_spawn::reload_in_flight(paths)
        || daemon_spawn::holder(paths).is_some_and(|holder| !holder.draining)
}

/// The daemon's status, or `None` when nothing answers on `paths.socket()` within `wait`. A
/// refused or missing socket, an error reply, or a protocol mismatch is `None` at once; a late
/// reply is asked again on a new connection until `wait` expires, so a lagging loop still answers.
/// A connection cut is also retried after `daemon_spawn::POLL` while a reload is in flight or a
/// non-draining holder is alive, so a status probe rides out an in-place reload's exec; a draining
/// or absent daemon still answers `None` at once.
pub async fn probe_within(paths: &DaemonPaths, wait: Duration) -> Option<DaemonStatus> {
    let socket = paths.socket();
    let deadline = Instant::now() + wait;
    loop {
        let window = deadline
            .saturating_duration_since(Instant::now())
            .min(daemon_spawn::PROBE_TIMEOUT);
        let attempt = async {
            let mut client = UnixClient::connect(&socket).await?;
            client.status().await
        };
        match tokio::time::timeout(window, attempt).await {
            Err(_) if Instant::now() < deadline => {}
            Ok(Err(error))
                if Instant::now() < deadline && connection_cut(&error) && reloading(paths) =>
            {
                let remaining = deadline.saturating_duration_since(Instant::now());
                tokio::time::sleep(daemon_spawn::POLL.min(remaining)).await;
            }
            answer => return answer.ok()?.ok(),
        }
    }
}
