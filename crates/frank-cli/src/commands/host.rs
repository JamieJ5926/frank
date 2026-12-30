// Source: none (new code)

use std::process::ExitCode;

use frank_daemon_control::host;

use super::{exit_code, lane_guarded};
use crate::host_args::{HostArgs, HostCmd};

pub(crate) async fn run(args: &HostArgs, trust_override: Option<bool>) -> ExitCode {
    match &args.cmd {
        HostCmd::Status { json } => host::status(trust_override, *json).await,
        HostCmd::Token { rotate } => guarded(|| host::token(trust_override, *rotate)),
        HostCmd::Add {
            name,
            ssh,
            socket,
            slots,
        } => guarded(|| host::add(trust_override, name, ssh, socket, *slots)),
        HostCmd::Update {
            machine,
            dry_run,
            after_land,
        } => host::update(
            trust_override,
            machine.as_deref(),
            &frank_types::build_id(),
            *dry_run,
            *after_land,
        ),
        HostCmd::Rm { name } => guarded(|| host::rm(trust_override, name)),
        HostCmd::Receive {
            backup,
            repo_url,
            update_source,
            update_sha,
        } => guarded(|| {
            host::receive(
                trust_override,
                repo_url.as_deref(),
                backup,
                update_source.as_deref(),
                update_sha.as_deref(),
            )
        }),
        HostCmd::Backup => guarded(host::backup),
    }
}

/// Runs a write behind the lane guard, which reads the app document it refuses on.
fn guarded(write: impl FnOnce() -> ExitCode) -> ExitCode {
    match frank_config::app::load(frank_theme::chat_theme::reject_moved_keys) {
        Ok(app) => lane_guarded(&app, write),
        Err(error) => exit_code(Err::<(), _>(error)),
    }
}
