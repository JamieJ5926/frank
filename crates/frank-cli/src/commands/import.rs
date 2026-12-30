// Source: cd5a1377ec8:crates/frank-cli/src/commands/import.rs
use std::process::ExitCode;

use frank_headless::replay::ImportSource;

use crate::exit::exit_code;
use crate::replay_args::ImportArgs;

pub(crate) fn run(imp: &ImportArgs, trust_override: Option<bool>) -> ExitCode {
    let source = if imp.from_claude {
        ImportSource::Claude
    } else if imp.from_codex {
        ImportSource::Codex
    } else {
        ImportSource::Omp
    };
    exit_code(frank_headless::replay::import(
        &imp.file,
        source,
        trust_override,
    ))
}
