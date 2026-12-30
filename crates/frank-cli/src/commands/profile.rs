//! Source: earlier Frank cd5a1377ec8: crates/frank-cli/src/commands/profile.rs
use std::process::ExitCode;

use super::{exit_code, refuse_lane_write};
use crate::args::ProfileCmd;

/// Runs a profile write only when the process may write: a refusal from `refuse_lane_write` is
/// printed and nothing is written.
fn guarded(write: impl FnOnce() -> ExitCode) -> ExitCode {
    match refuse_lane_write() {
        Ok(()) => write(),
        Err(error) => exit_code(Err(error)),
    }
}

pub(crate) fn run(cmd: &ProfileCmd, trust_override: Option<bool>) -> ExitCode {
    match cmd {
        ProfileCmd::List => exit_code(frank_commands::profile_cmd::list(trust_override)),
        ProfileCmd::Show { name } => exit_code(frank_commands::profile_cmd::show(
            name.as_deref(),
            trust_override,
        )),
        ProfileCmd::New { name, from } => guarded(|| {
            exit_code(frank_commands::profile_cmd::new(
                name,
                from.as_deref(),
                trust_override,
            ))
        }),
        ProfileCmd::Set { name, key, value } => guarded(|| {
            exit_code(frank_commands::profile_cmd::set(
                name,
                key,
                value,
                trust_override,
            ))
        }),
        ProfileCmd::Unset { name, key } => {
            guarded(|| exit_code(frank_commands::profile_cmd::unset(name, key, trust_override)))
        }
    }
}
