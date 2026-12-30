use std::process::ExitCode;

use super::exit_code;
use crate::args::ApprovalsCmd;

pub(crate) fn run(cmd: &ApprovalsCmd, trust_override: Option<bool>) -> ExitCode {
    match cmd {
        ApprovalsCmd::List { json } => match frank_commands::approvals::list(trust_override, *json) {
            Ok(code) => code,
            Err(error) => exit_code(Err::<(), _>(error)),
        },
        ApprovalsCmd::Resolve { id, approve } => {
            match frank_commands::approvals::resolve(id, *approve, trust_override) {
                Ok(code) => code,
                Err(error) => exit_code(Err::<(), _>(error)),
            }
        }
    }
}
