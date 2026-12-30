//! The `peers` row's per-machine clause and fix. A peer daemon whose own PATH cannot resolve
//! `python3` (with tomllib), `gh` or `git` fails the row too, naming the machine and each
//! program; its fix is to reinstall that peer's service (`frank daemon install-service` on the
//! peer) or fix the service's PATH. A peer whose daemon has not finished its first tools probe
//! fails the row as well, and its fix is to try again.

use frank_daemon_control::host::PeerDaemon;
use frank_rpc::peer_tools::tools_unprobed;

/// One machine's `peers` clause, whether its build matches this one and its credential resolves,
/// and its missing-tools fix when its daemon cannot resolve a program in its own PATH.
pub(crate) struct PeerRow {
    pub(crate) clause: String,
    pub(crate) same: bool,
    pub(crate) cred_broken: bool,
    pub(crate) missing_fix: Option<String>,
}

pub(crate) fn peer_row(name: &str, peer: &PeerDaemon, build: &str) -> PeerRow {
    let (clause, same, cred_broken, missing) = match peer {
        PeerDaemon::Answering {
            build: theirs,
            credential,
            missing_tools,
            ..
        } => {
            let cred = credential.text();
            let broken = cred.starts_with("credentials BROKEN");
            let clause = if missing_tools.is_empty() {
                format!("{name} answering build {theirs}; {cred}")
            } else if tools_unprobed(missing_tools) {
                format!(
                    "{name} answering build {theirs} but its daemon is still checking its tools; {cred}"
                )
            } else {
                format!(
                    "{name} answering build {theirs} but its daemon cannot resolve {} in its own PATH; {cred}",
                    missing_tools.join(", ")
                )
            };
            (
                clause,
                frank_rpc::daemon::same_build(theirs, build) && !broken,
                broken,
                missing_tools.as_slice(),
            )
        }
        PeerDaemon::BuildOnly => (
            format!("{name} build-only, no daemon"),
            true,
            false,
            [].as_slice(),
        ),
        PeerDaemon::NotProbed | PeerDaemon::NotAnswering { .. } => {
            (format!("{name} not answering"), false, false, [].as_slice())
        }
    };
    let missing_fix = if missing.is_empty() {
        None
    } else if tools_unprobed(missing) {
        Some(format!(
            "{name}: its daemon is still checking its tools; try again in a moment"
        ))
    } else {
        Some(format!(
            "{name}: run `frank daemon install-service` on {name} (or fix the PATH its service starts with) so its daemon resolves {}",
            missing.join(", ")
        ))
    };
    PeerRow {
        clause,
        same,
        cred_broken,
        missing_fix,
    }
}
