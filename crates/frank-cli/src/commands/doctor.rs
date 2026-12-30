use std::process::ExitCode;

use super::exit_code;
use crate::diagnostics_seams::{CliReply, CliUpdate};

pub(crate) async fn run(json: bool, trust_override: Option<bool>) -> ExitCode {
    exit_code(frank_diagnostics::doctor::run::<CliUpdate, CliReply>(trust_override, json).await)
}
