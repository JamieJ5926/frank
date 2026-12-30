use std::process::ExitCode;

use super::exit_code;

pub(crate) fn run(trust_override: Option<bool>) -> ExitCode {
    exit_code(frank_commands::seats::run(trust_override))
}
