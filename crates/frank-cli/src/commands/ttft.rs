// Source: cd5a1377ec8:crates/frank-cli/src/commands/ttft.rs
use std::path::Path;
use std::process::ExitCode;

use crate::exit::exit_code;
use crate::ttft_args::TtftArgs;

pub(crate) fn run(
    query: &TtftArgs,
    session_dir: Option<&Path>,
    trust_override: Option<bool>,
) -> ExitCode {
    exit_code(frank_diagnostics::ttft::run(
        &query.request(),
        session_dir,
        trust_override,
    ))
}
