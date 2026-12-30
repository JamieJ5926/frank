//! The `task` spawner that reaches a lane daemon over its socket. A headless run and a daemon-hosted
//! chat both build it here, so the lanes a chat spawns land on the daemon `daemon.lanesDir` names.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use frank_lanes::children::{
    LaneProgress, LaneReport, LaneSpawn, LaneSpawnError, LaneSpawner, RunningLane, SpawnedLane,
};
use frank_rpc::board::WireBoard;
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::lane_client::LaneClient;
use frank_settings::Settings;
use frank_settings::daemon::DaemonSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::rpc::RpcSettings;

/// The spawner of one lane daemon. Each call goes to the daemon's socket; building it starts no daemon.
pub struct SocketLanes {
    client: LaneClient,
    paths: DaemonPaths,
    call_timeout: Duration,
    reply_max_bytes: usize,
}

impl SocketLanes {
    /// The spawner for the lane daemon the global settings name: `daemon.lanesDir`, else `daemon.dir`.
    /// The call timeout and the follow poll come from `lanes`, the reply cap from `rpc`.
    pub fn from_settings(global: &Settings, agent_dir: &Path) -> Result<Self, String> {
        let settings = global.get::<DaemonSettings>();
        let paths = DaemonPaths::resolve(settings.lane_daemon_dir(), agent_dir)
            .map_err(|error| format!("daemon.dir: {error}"))?;
        let lanes = global.get::<LanesSettings>();
        let call_timeout = Duration::from_secs(lanes.call_timeout_secs);
        let reply_max_bytes = global.get::<RpcSettings>().reply_max_bytes;
        let follow_poll = Duration::from_millis(lanes.follow_poll_ms.max(1));
        Ok(Self {
            client: LaneClient::new(
                &paths,
                call_timeout,
                reply_max_bytes,
                follow_poll,
                settings.reattach_wait(),
            ),
            paths,
            call_timeout,
            reply_max_bytes,
        })
    }

    /// The lane daemon's directory paths.
    pub fn paths(&self) -> &DaemonPaths {
        &self.paths
    }

    /// The socket the lane calls reach.
    pub fn socket(&self) -> PathBuf {
        self.client.socket()
    }
}

impl LaneSpawner for SocketLanes {
    fn board(&self) -> Option<Rc<dyn frank_lanes::board::BoardLink>> {
        Some(Rc::new(WireBoard::new(
            self.paths.clone(),
            self.call_timeout,
            self.reply_max_bytes,
        )))
    }

    fn spawn(&self, request: LaneSpawn) -> Result<SpawnedLane, LaneSpawnError> {
        self.client.spawn(request)
    }

    fn follow<'a>(
        &'a self,
        lane: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<LaneReport, String>> + 'a>> {
        self.client.follow(lane)
    }

    fn progress(&self, lane: &str) -> Option<LaneProgress> {
        self.client.progress(lane)
    }

    fn running_lanes(&self) -> Vec<RunningLane> {
        self.client.running_lanes()
    }

    fn running_lane_labels(&self) -> Vec<(String, String)> {
        self.client.running_lane_labels()
    }

    fn cancel(&self, lane: &str, session: Option<&str>) -> Result<(), String> {
        self.client.cancel(lane, session)
    }

    fn send(&self, lane: &str, text: &str) -> Result<(), String> {
        self.client.send(lane, text)
    }

    fn amend(&self, lane: &str, heading: &str, text: &str) -> Result<String, String> {
        self.client.amend(lane, heading, text)
    }
}
