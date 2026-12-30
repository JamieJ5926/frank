// Source: cd5a1377ec8:crates/frank-cli/src/commands/plugin.rs

use std::process::ExitCode;

use super::{exit_code, lane_guarded};
use crate::plugin_args::PluginCmd;

pub(crate) fn run(cmd: &PluginCmd, trust_override: Option<bool>) -> ExitCode {
    match cmd {
        PluginCmd::Install { path } => guarded(|| {
            exit_code(frank_admin::plugin::run(
                trust_override,
                frank_admin::plugin::PluginCommand::Install(path.as_os_str()),
            ))
        }),
        PluginCmd::List => exit_code(frank_admin::plugin::run(
            trust_override,
            frank_admin::plugin::PluginCommand::List,
        )),
        PluginCmd::Remove { name } => guarded(|| {
            exit_code(frank_admin::plugin::run(
                trust_override,
                frank_admin::plugin::PluginCommand::Remove(name),
            ))
        }),
    }
}

/// Runs a write behind the lane guard, which reads the app document it refuses on.
fn guarded(write: impl FnOnce() -> ExitCode) -> ExitCode {
    match frank_config::app::load(|_| Ok(())) {
        Ok(app) => lane_guarded(&app, write),
        Err(error) => exit_code(Err::<(), _>(error)),
    }
}
