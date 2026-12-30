//! `frank panel` and `frank --tab NAME`: the side panel in this terminal, with no chat, drawn by frank_chat::tab_mode.
//!
//! Source: cd5a1377ec8: crates/frank-cli/src/main.rs (tab_arm) and crates/frank-cli/src/entries.rs (Command::Panel), reduced to the paths this branch has.

use std::process::ExitCode;

use super::exit_code;

/// Runs the whole side panel full-screen in this terminal, fed by the daemon, until q.
pub(crate) fn run_panel(trust_override: Option<bool>) -> ExitCode {
    if let Err(code) = apply_malloc_env(trust_override) {
        return code;
    }
    exit_code(frank_chat::tab_mode::run_panel(trust_override))
}

/// Runs one sidebar tab full-screen in this terminal, fed by the daemon, until q.
pub(crate) fn run_tab(name: &str, trust_override: Option<bool>) -> ExitCode {
    if let Err(code) = apply_malloc_env(trust_override) {
        return code;
    }
    exit_code(frank_chat::tab_mode::run(name, trust_override))
}

/// Re-execs with the `daemon.mallocEnv` entries the environment lacks, as the chat does.
fn apply_malloc_env(trust_override: Option<bool>) -> Result<(), ExitCode> {
    frank_chat_state::refresh::reexec_with_malloc_env(trust_override).map_err(|error| {
        eprintln!("frank: {error:#}");
        ExitCode::FAILURE
    })
}
