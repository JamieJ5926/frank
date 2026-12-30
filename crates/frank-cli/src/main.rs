//! The `frank` binary: calls the library's `run`, which parses the arguments and dispatches.

use std::process::ExitCode;

use anyhow as _;
use clap as _;
use frank_ai as _;
use frank_admin as _;
use frank_archive as _;
use frank_chan_store as _;
use frank_chan_types as _;
use frank_config as _;
use frank_model_proxy as _;
use frank_daemon_control as _;
use frank_diagnostics as _;
use frank_memory as _;
use frank_update as _;
use frank_lane_commands as _;
use frank_lanes as _;
use frank_loadbalance as _;
use frank_session as _;
use frank_theme as _;
use frank_tool_api as _;
use frank_tui_chat as _;
use serde as _;
use toml as _;
use frank_providers as _;
use frank_commands as _;
use frank_docs as _;
use frank_headless as _;
use frank_machine as _;
use frank_mcp_commands as _;
use frank_orch as _;
use frank_proc as _;
use frank_rpc as _;
use frank_runtime as _;
use frank_sessions as _;
use frank_settings as _;
use frank_stdio as _;
use frank_types as _;
use tokio_util as _;
use frank_chat as _;
use chrono as _;
use frank_build as _;
use frank_chat_state as _;
use frank_fs as _;
use frank_acp_client as _;
use frank_lsp as _;
use frank_sidebar as _;
use frank_tools as _;
use frank_tools_lanes as _;
use frank_tools_web as _;
use frank_tui as _;
use libc as _;
use ratatui as _;
use serde_json as _;
use tempfile as _;

#[path = "../../frank-build-stamp/src/lib.rs"]
mod stamp;

#[cfg(feature = "alloc-count")]
mod alloc_count;
#[cfg(feature = "alloc-sample")]
mod alloc_sample;

#[cfg(feature = "alloc-count")]
#[global_allocator]
static ALLOCATOR: alloc_count::Counter = alloc_count::Counter;

/// `frank <name> ...` where an extension row claims `<name>` through its `frank.cli`. Checked before
/// clap reads the line, since clap takes an unknown first word for a prompt. A word a built-in
/// subcommand answers to is never an extension's, so a built-in keeps its name.
async fn extension_subcommand() -> Option<ExitCode> {
    use clap::CommandFactory;
    let mut argv = std::env::args_os().skip(1);
    let name = argv.next()?;
    let name = name.to_str()?;
    // A flag never names an extension: `--version` returns before the clap tree is built.
    if name.starts_with('-') {
        return None;
    }
    // `help` is clap's own subcommand, which only a built tree holds, so it is named here and the
    // tree is left for the parse to build.
    if name == "help" || frank_cli::args::Args::command().find_subcommand(name).is_some() {
        return None;
    }
    let rest: Vec<std::ffi::OsString> = argv.collect();
    match frank_admin::extensions::run_cli(None, name, &rest).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("frank: {error:#}");
            Some(ExitCode::FAILURE)
        }
    }
}

/// Execs the `frank-print` sibling for a print turn whose argv it implements, with the same argv. `exec` returns only on
/// error, and every refusal returns, so the in-process print path still runs for them.
fn exec_print_sibling() {
    use std::os::unix::process::CommandExt;
    use clap::Parser;
    if !frank_cli::run::print_sibling::argv_may_select_print() {
        return;
    }
    let Ok(args) = frank_cli::args::Args::try_parse_from(std::env::args_os()) else { return };
    let is_print = args.command.is_none()
        && (args.print.is_some() || (args.mode == frank_cli::args::Mode::Json && !args.messages.is_empty()));
    if !is_print {
        return;
    }
    let argv: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    // Every dash token must be a sibling flag: a flag the sibling does not implement (`--goal`, `--max-time`) keeps the in-process path. A token without a dash is a message word or a flag value.
    for token in &argv {
        let Some(text) = token.to_str() else { return };
        if text.starts_with('-') && !frank_cli::run::print_sibling::PRINT_SIBLING_FLAGS.contains(&text) {
            return;
        }
    }
    let Some(sibling) = frank_cli::run::print_sibling::print_sibling_path() else { return };
    let mut command = std::process::Command::new(sibling);
    command.args(&argv);
    add_print_malloc_env(&mut command);
    let _ = command.exec();
}

/// Sets the `daemon.printMallocEnv` entries this environment lacks on the sibling, which libmalloc
/// reads only at process start, and names them so the sibling removes them before it starts anything.
/// Settings that cannot be read add nothing: the sibling reports them.
fn add_print_malloc_env(command: &mut std::process::Command) {
    let Ok(entries) = frank_settings::daemon::global_print_malloc_env() else { return };
    let entries = match frank_settings::daemon::parse_malloc_env(&entries) {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!("frank: {error}");
            return;
        }
    };
    let mut added = Vec::new();
    for (name, value) in entries {
        if std::env::var_os(&name).is_none() {
            command.env(&name, value);
            added.push(name);
        }
    }
    if !added.is_empty() {
        command.env(frank_settings::daemon::PRINT_MALLOC_MARKER, added.join(","));
    }
}

fn main() -> ExitCode {
    // First: a hidden Landlock-wrapper argv runs here and never returns.
    frank_runtime::init_landlock_exec();
    // The chat's no-echo guard is armed before any other work, so keys typed during the launch are not
    // echoed. It is armed only for a plain interactive chat; every other invocation leaves the tty alone.
    let early = frank_cli::early::main_early_raw();
    frank_proc::exec_helper::init();
    frank_rpc::daemon::install_build_id(stamp::BUILD_ID);
    exec_print_sibling();
    // Scripts and people read the build from a lone `--version`, so it and `--help` read no settings,
    // except in an update's staged copy, whose `--version` exit status `frank update` judges.
    if let Some(code) = frank_cli::early::lone_info_flag() {
        return code;
    }
    // A fatal settings file refuses every other entrypoint, including the flag-first shortcuts
    // (`--supports`) that otherwise return before any settings load.
    if let Err(code) = frank_cli::run::settings_preflight() {
        return code;
    }
    let flag_first = std::env::args_os()
        .nth(1)
        .is_some_and(|word| word.to_str().is_some_and(|w| w.starts_with('-')));
    if flag_first && let Some(code) = frank_cli::early::early_flag() {
        return code;
    }
    let code = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime.block_on(real_main(early)),
        Err(err) => {
            eprintln!("frank: cannot start the async runtime: {err}");
            ExitCode::FAILURE
        }
    };
    // The runtime is gone, so every registry it held has queued its files.
    frank_tools::jobs::flush_journals();
    code
}

async fn real_main(early: Option<frank_tui::terminal::EarlyRaw>) -> ExitCode {
    if let Some(code) = extension_subcommand().await {
        return code;
    }
    #[cfg(feature = "alloc-count")]
    {
        let code = frank_cli::run::run(early).await;
        alloc_count::report();
        code
    }
    #[cfg(not(feature = "alloc-count"))]
    frank_cli::run::run(early).await
}

