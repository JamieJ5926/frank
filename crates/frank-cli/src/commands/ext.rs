// Source: cd5a1377ec8:crates/frank-cli/src/commands/ext.rs

use std::process::ExitCode;

use super::{exit_code, lane_guarded};
use crate::ext_args::ExtCmd;

pub(crate) fn run(cmd: &ExtCmd, trust_override: Option<bool>) -> ExitCode {
    match cmd {
        ExtCmd::Add { source } => {
            guarded(|| exit_code(frank_admin::extensions::add(trust_override, source)))
        }
        ExtCmd::List => exit_code(frank_admin::extensions::list(trust_override)),
        ExtCmd::Remove { name } => {
            guarded(|| exit_code(frank_admin::extensions::remove(trust_override, name)))
        }
    }
}

/// Runs a write behind the lane guard, which reads the app document it refuses on.
fn guarded(write: impl FnOnce() -> ExitCode) -> ExitCode {
    match frank_config::app::load(|_| Ok(())) {
        Ok(app) => lane_guarded(&app, write),
        Err(error) => exit_code(Err::<(), _>(error)),
    }
}
