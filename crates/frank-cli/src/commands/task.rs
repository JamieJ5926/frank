// Source: cd5a1377ec8:crates/frank-cli/src/commands/task.rs
use std::process::ExitCode;

use crate::task_args::TaskArgs;

pub(crate) fn run(task: &TaskArgs, trust_override: Option<bool>) -> ExitCode {
    ExitCode::from(frank_diagnostics::isolation::run(
        &task.isolation,
        task.keep,
        task.bounded,
        task.command.clone(),
        task.messages.clone(),
        trust_override,
    ))
}
