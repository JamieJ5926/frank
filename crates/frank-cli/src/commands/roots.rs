use std::process::ExitCode;

use super::{exit_code, guarded_write};
use crate::args::RootsCmd;

pub(crate) fn run(cmd: Option<&RootsCmd>, trust_override: Option<bool>) -> ExitCode {
    let command = match cmd {
        None | Some(RootsCmd::List) => frank_commands::config_show::RootsCommand::List,
        Some(RootsCmd::Add {
            label,
            cwd,
            profile,
            session_id,
        }) => frank_commands::config_show::RootsCommand::Add {
            label: label.clone(),
            cwd: cwd.clone(),
            profile: profile.clone(),
            session_id: session_id.clone(),
        },
        Some(RootsCmd::Remove { label }) => frank_commands::config_show::RootsCommand::Remove {
            label: label.clone(),
        },
    };
    let run = || {
        exit_code(frank_commands::config_show::roots_command(
            trust_override,
            &command,
        ))
    };
    match cmd {
        None | Some(RootsCmd::List) => run(),
        Some(RootsCmd::Add { .. } | RootsCmd::Remove { .. }) => guarded_write(run),
    }
}
