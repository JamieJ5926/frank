use std::path::Path;
use std::process::ExitCode;

use frank_daemon_control::daemon_spawn;
use frank_rpc::protocol::DaemonStatus;
use frank_settings::Settings;

use crate::update_args::UpdateArgs;

/// The daemon probe `update_cmd` runs on its own thread. `daemon_spawn::probe` is async, so this
/// caller builds the runtime it blocks on. A runtime that does not start counts as no answer.
fn probe(socket: &Path) -> Option<DaemonStatus> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?
        .block_on(daemon_spawn::probe(socket))
}

pub(crate) fn run(update: &UpdateArgs, settings: &Settings, agent_dir: &Path) -> ExitCode {
    let result = if let Some(pair) = &update.covers {
        frank_update::update_cmd::covers(&pair[0], &pair[1], settings, agent_dir)
    } else if update.list {
        frank_update::update_cmd::list(settings, agent_dir)
    } else if let Some(sha) = &update.rollback {
        frank_update::update_cmd::rollback(sha.as_deref(), settings, agent_dir, probe)
    } else {
        frank_update::update_cmd::run(update.check, update.sha.as_deref(), settings, agent_dir, probe)
    };
    ExitCode::from(match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("frank: {error:#}");
            1
        }
    })
}
