use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::time::Duration;

use frank_headless::daemon_port::{DaemonLink, DaemonPort};
use frank_rpc::daemon::{DaemonPaths, Limits};
use frank_runtime::runtime::setup::Setup;
use frank_settings::Settings;
use frank_settings::daemon::DaemonSettings;

/// The daemon operator seam of this binary.
pub struct CliDaemon;

impl DaemonPort for CliDaemon {
    fn link<'a>(
        &'a self,
        trust_override: Option<bool>,
        start_when_due: bool,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<DaemonLink>> + 'a>> {
        Box::pin(async move {
            let setup = Setup::load(trust_override)?;
            let global = setup.global_only.settings.get::<DaemonSettings>();
            let paths = DaemonPaths::resolve(&global.dir, &setup.agent_dir)?;
            // An operator stop bars a new daemon, not a prompt, which then runs in process.
            if start_when_due && !frank_daemon_control::daemon_spawn::operator_stopped(&paths) {
                frank_daemon_control::session_ctl::daemon(trust_override)?
                    .start_when_due()
                    .await?;
            }
            let reattach_wait = global.reattach_wait();
            let subscriber_queue_depth = setup
                .loaded
                .settings
                .get::<DaemonSettings>()
                .subscriber_queue_depth;
            let attach_max_bytes = setup
                .loaded
                .settings
                .get::<frank_settings::rpc::RpcSettings>()
                .attach_max_bytes;
            Ok(DaemonLink {
                socket: paths.socket(),
                subscriber_queue_depth,
                attach_max_bytes,
                reattach_wait,
            })
        })
    }

    fn limits(&self, all: &Settings, agent_dir: &Path) -> Limits {
        frank_daemon_control::limits::limits(all, agent_dir)
    }

    fn start<'a>(
        &'a self,
        paths: &'a DaemonPaths,
        limits: &'a Limits,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + 'a>> {
        Box::pin(async move {
            frank_daemon_control::daemon_spawn::start_for_client(paths, limits, timeout)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
    }
}
