//! Stopping a daemon: the signal helper and the wire stop ask used when a pid may not be signalled.

use std::path::Path;
use std::time::Duration;

use frank_rpc::client::UnixClient;
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::stop::Stop as StopOp;
use frank_rpc::protocol::ServerMsg;

use crate::daemon_spawn::PROBE_TIMEOUT;

/// How long a wire stop ask on a socket may take before it counts as no answer. Like the handover
/// ask it is two records on a local socket.
const STOP_ASK: Duration = Duration::from_secs(2);

/// Signal `pid` with `sig`. A pid that is already gone (`ESRCH`) is `Ok`: the caller wanted it
/// gone, and it is.
pub(crate) fn signal_pid(pid: u32, sig: i32) -> Result<(), String> {
    match kill_pid(pid, sig) {
        Signal::Sent => Ok(()),
        Signal::Denied(error) | Signal::Failed(error) => Err(error),
    }
}

/// What `kill(pid, sig)` left.
pub(crate) enum Signal {
    /// Delivered, or the pid is already gone (`ESRCH`): the caller wanted it gone, and it is.
    Sent,
    /// `EPERM`: the pid exists but this process may not signal it.
    Denied(String),
    /// The pid is out of range or `kill` failed with an error other than `ESRCH`.
    Failed(String),
}

pub(crate) fn kill_pid(pid: u32, sig: i32) -> Signal {
    let signed = match i32::try_from(pid) {
        Ok(signed) => signed,
        Err(_) => return Signal::Failed(format!("daemon pid {pid} is out of range")),
    };
    // SAFETY: kill takes two integers and reads no memory.
    if unsafe { libc::kill(signed, sig) } != 0 {
        let error = std::io::Error::last_os_error();
        let message = format!("signal daemon pid {pid}: {error}");
        return match error.raw_os_error() {
            Some(libc::ESRCH) => Signal::Sent,
            Some(libc::EPERM) => Signal::Denied(message),
            _ => Signal::Failed(message),
        };
    }
    Signal::Sent
}

/// Ask the daemon on `socket` to stop and drain, as a first SIGTERM does. The ask is bound to
/// `pid`: the connection reads the daemon's status first, and a daemon that answers under another
/// pid is never asked. The `Err` names what the socket did instead.
pub(crate) async fn ask_stop(socket: &Path, pid: u32) -> Result<(), String> {
    let mut client = UnixClient::connect(socket)
        .await
        .map_err(|error| format!("its socket did not answer: {error}"))?;
    let status = match tokio::time::timeout(PROBE_TIMEOUT, client.status()).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => return Err(format!("its socket refused the status: {error}")),
        Err(_) => return Err("its socket did not answer in time".to_owned()),
    };
    if status.pid != pid {
        return Err(format!("the socket serves pid {}", status.pid));
    }
    match tokio::time::timeout(STOP_ASK, client.call(Op::Stop(StopOp {}))).await {
        Ok(Ok(ServerMsg::Ok { .. })) => Ok(()),
        Ok(Ok(other)) => Err(format!("its socket answered the stop with {other:?}")),
        Ok(Err(error)) => Err(format!("its socket refused the stop: {error}")),
        Err(_) => Err("its stop ask did not answer in time".to_owned()),
    }
}
