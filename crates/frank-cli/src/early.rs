use std::process::ExitCode;

use clap::Parser;

use crate::args::{Args, Mode};
use crate::run::{CAPABILITIES, install_sigpipe_hook};

/// A lone version or help flag. `main` calls this ahead of the settings preflight, so a settings file
/// that refuses every command cannot hide the build that refuses it. An update's staged copy answers
/// `None` and so loads settings: `frank update` judges the candidate by its `--version` exit status.
pub fn lone_info_flag() -> Option<ExitCode> {
    let mut words = std::env::args_os().skip(1);
    let (Some(word), None) = (words.next(), words.next()) else {
        return None;
    };
    match word.to_str()? {
        "--version" | "-V" | "-v" | "--help" | "-h"
            if std::env::current_exe().is_ok_and(|exe| frank_update::is_staged_copy(&exe)) =>
        {
            None
        }
        // The version answers before the clap tree and the alias table are built.
        "--version" | "-V" | "-v" => {
            install_sigpipe_hook();
            print_version();
            Some(ExitCode::SUCCESS)
        }
        // Clap reports help as a parse error, and `exit` prints it and ends the process.
        "--help" | "-h" => {
            install_sigpipe_hook();
            Args::try_parse().err()?.exit()
        }
        _ => None,
    }
}

/// The first statement of `main`: arms the chat's no-echo guard, so keys typed right after the launch are
/// not echoed. The arguments are classified first, and the guard is armed only for a plain interactive chat:
/// any other invocation never changes the tty's modes (a background job that does would be stopped by SIGTTOU).
pub fn main_early_raw() -> Option<frank_tui::terminal::EarlyRaw> {
    let args = Args::try_parse_from(std::env::args_os()).ok()?;
    if !is_plain_interactive_chat(&args) {
        return None;
    }
    frank_tui::terminal::early_raw().ok()
}

fn is_plain_interactive_chat(args: &Args) -> bool {
    args.command.is_none()
        && args.list_models.is_none()
        && args.export.is_none()
        && args.tab.is_none()
        && args.supports.is_none()
        && !args.version
        && args.mode == Mode::Text
        && args.print.is_none()
        && args.messages.is_empty()
        && args.goal.is_none()
        && args.alias.is_empty()
}

/// `--version` and `--supports`, answered before the runtime, the providers and the docs are set up.
/// `main` calls `early_flag` ahead of the runtime, so these flags never pay for tokio.
pub fn early_flag() -> Option<ExitCode> {
    install_sigpipe_hook();
    // A parse failure is left to `run`, which reparses and prints it with exit 2.
    let args = Args::parse_args().ok()?;
    identity_flags(&args)
}

fn print_version() {
    let id = frank_types::build_id();
    println!("frank {} ({})", id.version, id.sha);
}

pub fn identity_flags(args: &Args) -> Option<ExitCode> {
    if args.version {
        print_version();
        return Some(ExitCode::SUCCESS);
    }
    if let Some(capability) = &args.supports {
        if CAPABILITIES.contains(&capability.as_str()) {
            println!("{capability}");
            return Some(ExitCode::SUCCESS);
        }
        eprintln!("frank: unsupported capability '{capability}'");
        return Some(ExitCode::FAILURE);
    }
    None
}
