//! Source: earlier Frank cd5a1377ec8: crates/frank-cli/src/commands/awake.rs
use std::process::ExitCode;

use super::exit_code;
use crate::args::AwakeCmd;

pub(crate) async fn run(cmd: &AwakeCmd, trust_override: Option<bool>) -> ExitCode {
    exit_code(frank_daemon_control::awake::run(cmd.action(), trust_override).await)
}
