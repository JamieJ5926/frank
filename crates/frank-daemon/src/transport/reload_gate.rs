//! The reload steps around the listening socket's handover that `self_reload` runs: the exec gate read
//! again after the exec notice, the scan of the target's handover markers, the socket name put back as
//! the new image starts, and the cancel when a stop began during the notice.

use std::os::unix::io::RawFd;
use std::path::Path;
use std::time::Duration;

use frank_update::update::InstallPolicy;

use crate::Daemon;
use crate::self_reload::{quiet_holds, watcher_may_exec};

/// [`watcher_may_exec`] read at this instant for the daemon's current state.
pub(crate) fn exec_gate_open(
    daemon: &Daemon,
    last_reload: tokio::time::Instant,
    min_interval: Duration,
    install: InstallPolicy,
) -> bool {
    watcher_may_exec(
        tokio::time::Instant::now(),
        last_reload,
        min_interval,
        daemon.reload_waiting.get(),
        daemon.is_draining(),
        quiet_holds(install, daemon.registry().in_flight()),
    )
}

/// [`crate::transport::target_carry`] off the runtime thread: a reload reads the target once for both
/// handover answers, and a target that carries none of the names is read whole. A failed read of the
/// target counts as an image that carries none.
pub(crate) async fn target_carry(exe: &Path) -> crate::transport::TargetCarry {
    let target = exe.to_path_buf();
    tokio::task::spawn_blocking(move || crate::transport::target_carry(&target))
        .await
        .unwrap_or_default()
}

/// Puts the socket the previous image passed as `fd` back at its name, for the daemon directory this
/// process's `--dir` names. It runs before any state loads, so a client that connects during startup
/// queues on the fd rather than finding no socket. `adopt` repeats the call and reports a failure, so
/// an error is not lost by ignoring it here.
pub(crate) fn restore_socket_name_from_args(fd: RawFd) {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(paths) = crate::log::daemon_paths_from_args(&args) {
        let _ = super::restore_socket_name(fd, &paths.socket());
    }
}

/// Ends an explicit reload that a stop overtook during its `during` wait: the stop owns the stop flags,
/// so no handover and no exec follow.
pub(crate) fn cancel_for_stop(
    daemon: &Daemon,
    decided: tokio::sync::oneshot::Sender<Result<(), String>>,
    during: &str,
) {
    let _ = crate::log::write_line(&format!(
        "frank-daemon: reload cancelled by a stop during its {during}"
    ));
    daemon.reload_waiting.set(false);
    let _ = decided.send(Err(format!(
        "reload cancelled: a stop began during its {during}"
    )));
}
