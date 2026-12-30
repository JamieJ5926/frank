//! The one-line text `frank host status` and `frank daemon status` print for one peer daemon.

use super::PeerDaemon;

impl PeerDaemon {
    pub(super) fn text(&self) -> String {
        match self {
            Self::NotProbed => "daemon not probed: no forward up".to_owned(),
            Self::BuildOnly => "build-only: this machine runs no daemon".to_owned(),
            Self::Answering {
                build,
                missing_tools,
                ..
            } if missing_tools.is_empty() => format!("daemon answering (build {build})"),
            Self::Answering {
                build,
                missing_tools,
                ..
            } if frank_rpc::peer_tools::tools_unprobed(missing_tools) => format!(
                "daemon answering (build {build}); still checking its tools, try again in a moment"
            ),
            Self::Answering {
                build,
                missing_tools,
                ..
            } => format!(
                "daemon answering (build {build}); its own PATH lacks {}",
                missing_tools.join(", ")
            ),
            Self::NotAnswering { socket } => format!(
                "daemon not answering on {}: start it on the peer, or check the ssh connection",
                socket.display()
            ),
        }
    }
}
