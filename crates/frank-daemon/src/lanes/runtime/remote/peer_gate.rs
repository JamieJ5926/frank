//! The peer-status refusals a placed spawn checks before its checkout, past the build check:
//! a writer lane stays off a peer whose daemon cannot resolve a program in its own PATH, a
//! spawn stays off a peer whose agent dir lacks its seat, and a spawn that names no model
//! cannot be checked for a credential. None is `refused`, so `Refusals::note` cools nothing.

use super::super::SpawnFailure;
use frank_rpc::peer_tools::tools_unprobed;
use frank_rpc::protocol::DaemonStatus;

pub(super) fn peer_status_refusal(
    name: &str,
    write: bool,
    seat: &str,
    models: &[String],
    status: &DaemonStatus,
) -> Option<SpawnFailure> {
    // Not `refused`: a peer's agent dir lacks this seat for this spawn only. A cooldown would
    // keep the peer out of the ranking for spawns of seats it has, so `Refusals::note` skips it.
    // A writer lane forks git, runs `gh` and reads TOML through `python3` on the peer, all
    // resolved in the peer daemon's own PATH. A peer whose daemon cannot resolve one is
    // skipped for this spawn. Not `refused`: the peer is healthy for a read-only lane, so
    // `Refusals::note` cools nothing (the seat check's shape).
    if write && !status.missing_tools.is_empty() {
        let message = if tools_unprobed(&status.missing_tools) {
            format!(
                "{name} is still checking which tools its daemon can run, so a writer lane stays off it for now; try again in a moment"
            )
        } else {
            format!(
                "{name} cannot resolve {} in its daemon's own PATH, so a writer lane stays off it; run `frank daemon install-service` on {name} or fix the PATH its service starts with",
                status.missing_tools.join(", ")
            )
        };
        return Some(SpawnFailure {
            code: None,
            message,
            refused: false,
        });
    }
    if !status.seats.iter().any(|known| known == seat) {
        return Some(SpawnFailure {
            code: None,
            message: format!(
                "{name} has no seat {seat}: its agent dir does not load it, so a lane on that seat stays off it"
            ),
            refused: false,
        });
    }
    if models.is_empty() {
        return Some(SpawnFailure {
            code: None,
            message: format!("{name} cannot be checked for a credential: the spawn names no model"),
            refused: false,
        });
    }
    None
}
