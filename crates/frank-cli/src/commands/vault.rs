//! Source: earlier Frank cd5a1377ec8: crates/frank-cli/src/commands/vault.rs
//! `frank vault`: commits named paths of the vault repo, and opens the agent folder as an Obsidian
//! vault, both run over `frank_diagnostics::vault`.
use std::process::ExitCode;

use frank_diagnostics::vault::{commit, open};

use crate::args::VaultCmd;

pub(crate) fn run(cmd: &VaultCmd, trust_override: Option<bool>) -> ExitCode {
    let result = match cmd {
        VaultCmd::Commit { message, paths } => commit(message, paths, trust_override),
        VaultCmd::Open => open(trust_override),
    };
    match result {
        Ok(output) => {
            println!("{output}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("frank: {error:#}");
            ExitCode::FAILURE
        }
    }
}
