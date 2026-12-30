//! `frank list themes`: every theme the chat can draw with, each loaded strictly through
//! `chat_theme::resolve_chat`. The names are the built-ins and the user files, and a user file that
//! `theme_names` leaves out for failing to load is still checked, so it is reported and not hidden.
//! A good theme prints `<name> ok`; a bad one prints its error to stderr, the list goes on, and the
//! exit code is 1. It makes no model, network or MCP call.

use std::path::Path;
use std::process::ExitCode;

use anyhow::Result;
use frank_runtime::runtime::setup::Setup;
use frank_theme::chat_theme::{self, AUTO_THEME};

pub fn run(trust_override: Option<bool>) -> Result<ExitCode> {
    let setup = Setup::load(trust_override)?;
    let mut failed = 0usize;
    for name in theme_names(&setup.agent_dir) {
        match chat_theme::resolve_chat(&name, &setup.agent_dir) {
            Ok(_) => println!("{name} ok"),
            Err(error) => {
                failed += 1;
                eprintln!("frank: theme {name}: {error:#}");
            }
        }
    }
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// `theme_names` without `auto`, plus every `*.toml` stem in the themes directory it dropped.
fn theme_names(agent_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = chat_theme::theme_names(agent_dir)
        .into_iter()
        .filter(|name| name != AUTO_THEME)
        .collect();
    let files = std::fs::read_dir(chat_theme::theme_dir(agent_dir))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
        .filter_map(|path| path.file_stem()?.to_str().map(str::to_owned))
        .filter(|stem| stem != AUTO_THEME);
    for stem in files {
        if !names.contains(&stem) {
            names.push(stem);
        }
    }
    names
}
