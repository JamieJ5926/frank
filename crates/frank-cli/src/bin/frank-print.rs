// Source: f57a416a3f5 crates/frank-cli/src/bin/frank-print.rs
//! `frank-print`: a slim probe of print mode for the RSS measurement. It runs the print and json
//! turns through the same library calls as `frank -p`. The argv is read by a hand parser (the
//! probe's form, extended with the `frank` print flags it lacked) that builds `RunOverrides` and
//! `SessionFlags` directly. The daemon seam is the probe's `SlimDaemon`, which resolves the
//! socket from the settings it needs. It starts a daemon by running the sibling `frank daemon ps`,
//! so the spawn code stays out of this binary. Parity for scripted `-p` json and text turns is
//! checked by the Frank unit.

#[path = "../../../frank-build-stamp/src/lib.rs"]
mod stamp;
#[path = "../print_options.rs"]
mod print_options;

use std::future::Future;
use std::io::Write;
use std::path::Path;
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use frank_headless::daemon_port::{DaemonLink, DaemonPort};
use frank_headless::signals::{Shutdown, Signals};
use frank_headless::{json, run};
use frank_rpc::daemon::{DaemonPaths, Limits};
use frank_runtime::overrides::RunOverrides;
use frank_runtime::runtime::SessionFlags;
use frank_runtime::runtime::setup::Setup;
use frank_settings::Settings;
use frank_settings::daemon::{DaemonSettings, PRINT_MALLOC_MARKER};
use tokio_util::sync::CancellationToken;

const USAGE: &str = "usage: frank [-p] [--mode json|text] [--model M] [--account A] [--approve|--no-approve] [--print-thoughts] [--no-session] [-c] [--session ID] [--list-models [PAT]] [--version] [--] MESSAGE...";

#[derive(Default)]
struct Cli {
    json: bool,
    model: Option<String>,
    account: Option<String>,
    provider: Option<String>,
    trust: Option<bool>,
    print_thoughts: bool,
    no_session: bool,
    continue_session: bool,
    session: Option<String>,
    print: Option<String>,
    list_models: Option<Option<String>>,
    version: bool,
    messages: Vec<String>,
}

fn parse(argv: &[String]) -> Result<Cli, String> {
    let mut cli = Cli::default();
    let mut rest = argv.iter();
    while let Some(word) = rest.next() {
        if word == "--" {
            cli.messages.extend(rest.by_ref().cloned());
            break;
        }
        if !word.starts_with('-') || word == "-" {
            cli.messages.push(word.clone());
            continue;
        }
        let (name, inline) = match word.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (word.as_str(), None),
        };
        if matches!(name, "-p" | "--print") {
            // Optional value, as clap's `num_args = 0..=1`: a dash token is the next flag, not the value.
            let value = match inline {
                Some(value) => value,
                None => rest.as_slice().first().filter(|next| !next.starts_with('-')).cloned().map(|next| { rest.next(); next }).unwrap_or_default(),
            };
            cli.print = Some(value);
        } else if matches!(name, "--mode" | "--model" | "--account" | "--session" | "--provider") {
            let value = inline
                .or_else(|| rest.next().cloned())
                .ok_or(format!("{name} needs a value"))?;
            match name {
                "--mode" => {
                    cli.json = match value.as_str() {
                        "json" => true,
                        "text" => false,
                        other => return Err(format!("--mode takes json or text, not `{other}`")),
                    }
                }
                "--model" => cli.model = Some(value),
                "--account" => cli.account = Some(value),
                "--provider" => cli.provider = Some(value),
                _ => cli.session = Some(value),
            }
        } else if name == "--list-models" {
            let next = rest.as_slice().first().filter(|next| !next.starts_with('-')).cloned();
            if next.is_some() {
                rest.next();
            }
            cli.list_models = Some(inline.or(next));
        } else if inline.is_some() {
            return Err(format!("{name} takes no value"));
        } else {
            match name {
                "--approve" => cli.trust = Some(true),
                "--no-approve" => cli.trust = Some(false),
                "--print-thoughts" => cli.print_thoughts = true,
                "--no-session" => cli.no_session = true,
                "-c" | "--continue" => cli.continue_session = true,
                "--version" | "-V" => cli.version = true,
                _ => return Err(format!("unknown flag `{name}`")),
            }
        }
    }
    Ok(cli)
}

fn main() -> ExitCode {
    // First: a hidden Landlock-wrapper argv runs here and never returns.
    frank_runtime::init_landlock_exec();
    frank_proc::exec_helper::init();
    remove_print_malloc_env();
    install_sigpipe_hook();
    let argv: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let cli = match parse(&argv) {
        Ok(cli) => cli,
        Err(reason) => {
            eprintln!("frank: {reason}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if cli.version {
        println!("frank {} ({})", stamp::BUILD_ID.version, stamp::BUILD_ID.sha);
        return ExitCode::SUCCESS;
    }
    if let Err(error) = install_runtime() {
        eprintln!("frank: {error:#}");
        return ExitCode::FAILURE;
    }
    if let Some(pattern) = &cli.list_models {
        return list_models(cli.trust, pattern.as_deref());
    }
    let stdin = run::piped_stdin();
    let mut candidates: Vec<String> = cli.print.iter().filter(|print| !print.is_empty()).cloned().collect();
    candidates.extend(cli.messages.iter().cloned());
    let (file_args, rest) = split_messages(&candidates);
    let setup = match frank_runtime::runtime::setup::Setup::load(cli.trust) {
        Ok(setup) => setup,
        Err(error) => {
            eprintln!("frank: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let read = setup.loaded.settings.get::<frank_settings::tool_tuning::ReadToolSettings>();
    let assembled = match run::assemble_message(rest.first().copied(), &file_args, stdin.as_deref(), read, setup.app.tools) {
        Ok(assembled) => assembled,
        Err(error) => {
            eprintln!("frank: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let images = assembled.images;
    let turns: Vec<String> = std::iter::once(assembled.text)
        .chain(rest.iter().skip(1).map(|message| (*message).to_owned()))
        .filter(|turn| !turn.trim().is_empty())
        .collect();
    if turns.is_empty() {
        eprintln!("frank: no message: pass one as an argument, after -p, or on stdin\n{USAGE}");
        return ExitCode::from(2);
    }
    let overrides = print_options::print_options(
        RunOverrides::default(),
        cli.provider.clone(),
        cli.print.is_some() || !cli.messages.is_empty(),
        cli.continue_session || cli.session.is_some(),
        stdin.is_some(),
    );
    let flags = SessionFlags {
        no_session: cli.no_session,
        continue_session: cli.continue_session,
        session: cli.session.as_deref(),
        fork: None,
        session_id: None,
        claimed: None,
        lease_session: false,
        name: None,
        session_dir: None,
        overrides: &overrides,
    };
    let daemon: Arc<dyn DaemonPort> = Arc::new(SlimDaemon);
    let cancel = CancellationToken::new();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("frank: starting the runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let local = tokio::task::LocalSet::new();
    let shutdown = Arc::new(OnceLock::new());
    let result = runtime.block_on(local.run_until(print_turn(&cli, &turns, images, &flags, &cancel, &shutdown, &daemon)));
    // Read before the archive wait: a signal that arrives during it did not cut the turn short.
    let interrupted = shutdown.get().is_some();
    // A turn stopped by a signal exits at once and leaves the rest to the archive pass.
    let mut stopped_waiting = false;
    if !cancel.is_cancelled() {
        // Entries reach the sessions writer from the transcript writer, so that one drains first.
        frank_session::session::store::flush_transcript_writer();
        // `run_until` drives the signal task `print_turn` spawned, so a signal still ends the wait.
        stopped_waiting = runtime.block_on(local.run_until(async {
            tokio::select! {
                () = cancel.cancelled() => true,
                () = frank_archive::index::flush_sessions_writers() => false,
            }
        }));
    }
    drop(local);
    if stopped_waiting {
        // Dropping the runtime would join the blocking pool, where an archive write may still wait on the lock.
        runtime.shutdown_background();
    } else {
        drop(runtime);
    }
    if let Err(error) = &result {
        eprintln!("frank: {error:#}");
    }
    // The local set and the runtime are gone, so every registry they held has queued its files.
    frank_tools::jobs::flush_journals();
    if let Some(shutdown) = shutdown.get() {
        // Written to the stream, not `eprintln!`, which panics when a hung-up tty refuses it.
        let _ = writeln!(std::io::stderr(), "{}", shutdown.notice());
        if interrupted {
            let code = shutdown.interrupted_exit_code();
            return match u8::try_from(code) {
                Ok(code) => ExitCode::from(code),
                Err(error) => {
                    let _ = writeln!(std::io::stderr(), "frank: invalid signal exit status {code}: {error}");
                    ExitCode::FAILURE
                }
            };
        }
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

/// Removes what `frank` added from `daemon.printMallocEnv`, and the marker naming it: libmalloc has
/// read them by now, and tool subprocesses must not inherit them.
fn remove_print_malloc_env() {
    let Some(names) = std::env::var_os(PRINT_MALLOC_MARKER) else { return };
    for name in names.to_string_lossy().split(',').filter(|name| !name.is_empty()) {
        // SAFETY: called first in `main`, while the process is single-threaded.
        unsafe { std::env::remove_var(name) };
    }
    // SAFETY: as above.
    unsafe { std::env::remove_var(PRINT_MALLOC_MARKER) };
}

fn install_runtime() -> anyhow::Result<()> {
    // `FRANK_PROFILE`, as `apply_global_overrides` in `run.rs`; frank-print has no `--profile`.
    frank_settings::set_profile_override(None)?;
    frank_providers::install()?;
    frank_rpc::daemon::install_build_id(stamp::BUILD_ID);
    frank_runtime::prompt::install_doc_source(frank_docs::paths(), frank_docs::page);
    Ok(())
}

fn list_models(trust: Option<bool>, pattern: Option<&str>) -> ExitCode {
    let setup = match Setup::load(trust) {
        Ok(setup) => setup,
        Err(error) => {
            eprintln!("frank: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    match frank_ai::catalog::load_lenient(&setup.agent_dir) {
        Ok(loaded) => {
            loaded.warn();
            for row in loaded.rows {
                let key = format!("{}/{}", row.model.provider, row.model.id);
                if pattern.map_or(true, |pattern| key.contains(pattern)) {
                    println!("{key}");
                }
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("frank: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// One print or json turn. The first SIGHUP/SIGINT/SIGTERM/SIGALRM is kept in `shutdown` and
/// cancels it; a second one kills process groups and exits at once. The signal wait needs the
/// runtime's reactor, so it starts here, inside the runtime.
async fn print_turn(
    cli: &Cli,
    messages: &[String],
    images: Vec<frank_types::ImageContent>,
    flags: &SessionFlags<'_>,
    cancel: &CancellationToken,
    shutdown: &Arc<OnceLock<Shutdown>>,
    daemon: &Arc<dyn DaemonPort>,
) -> anyhow::Result<()> {
    let mut signals = Signals::new(|_| {})?;
    let stop = cancel.clone();
    let seen = Arc::clone(shutdown);
    tokio::task::spawn_local(async move {
        // Set before the cancel, so whoever sees the cancel also sees the signal. This is the
        // only writer, so `set` cannot fail.
        let _ = seen.set(signals.recv(0).await);
        stop.cancel();
        let again = signals.recv(0).await;
        frank_proc::process_groups::kill_all();
        let _ = writeln!(std::io::stderr(), "{}", again.notice());
        std::process::exit(again.interrupted_exit_code());
    });
    let model = cli.model.as_deref();
    let account = cli.account.as_deref();
    if cli.json {
        json::run_json_mode(messages, images, model, account, cli.trust, flags, cancel, daemon).await
    } else {
        run::run_print(
            messages,
            images,
            model,
            account,
            cli.trust,
            flags,
            cancel,
            cli.print_thoughts,
            daemon,
        )
        .await
    }
}

/// Rust ignores SIGPIPE, so `println!` panics on a closed pipe (an earlier issue). A print dead on a
/// broken stdout or stderr pipe (os error 32) exits 141 quietly; any other print failure keeps the
/// panic.
fn install_sigpipe_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let text = info.to_string();
        if (text.contains("failed printing to stdout")
            || text.contains("failed printing to stderr"))
            && text.contains("(os error 32)")
        {
            std::process::exit(141);
        }
        default_hook(info);
    }));
}

/// Splits `@file` messages, with the `@` stripped, from the rest, keeping their order.
fn split_messages(messages: &[String]) -> (Vec<String>, Vec<&str>) {
    let mut files = Vec::new();
    let mut rest = Vec::new();
    for message in messages {
        match message.strip_prefix('@') {
            Some(path) if !path.is_empty() => files.push(path.to_owned()),
            _ => rest.push(message.as_str()),
        }
    }
    (files, rest)
}

/// The daemon seam of the slim bin. `link` resolves the socket the way `frank` does and starts
/// nothing, because every turn here is a print turn. `start` runs the sibling `frank daemon ps`,
/// which auto-starts the daemon when one is due and honours `autoStart` and an operator stop.
struct SlimDaemon;

impl DaemonPort for SlimDaemon {
    fn link<'a>(
        &'a self,
        trust_override: Option<bool>,
        _: bool,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<DaemonLink>> + 'a>> {
        Box::pin(async move {
            let setup = Setup::load(trust_override)?;
            let global = setup.global_only.settings.get::<DaemonSettings>();
            let paths = DaemonPaths::resolve(&global.dir, &setup.agent_dir)?;
            let reattach_wait = global.reattach_wait();
            let subscriber_queue_depth = setup
                .loaded
                .settings
                .get::<DaemonSettings>()
                .subscriber_queue_depth;
            let attach_max_bytes = setup
                .loaded
                .settings
                .get::<frank_settings::rpc::RpcSettings>()
                .attach_max_bytes;
            Ok(DaemonLink {
                socket: paths.socket(),
                subscriber_queue_depth,
                attach_max_bytes,
                reattach_wait,
            })
        })
    }

    fn limits(&self, all: &Settings, agent_dir: &Path) -> Limits {
        // The probe never serves a daemon, so the device rows stay at their defaults.
        let settings = all.get::<DaemonSettings>();
        Limits {
            drain_secs: settings.drain_secs,
            idle_exit_secs: frank_daemon_control::limits::idle_exit_secs(settings, agent_dir),
            max_running_turns: settings.max_running_turns,
            max_queued_turns: settings.max_queued_turns,
            session_idle_evict_secs: settings.session_idle_evict_secs,
            session_retention_days: settings.session_retention_days,
            log_max_bytes: settings.log_max_bytes,
            ..Limits::default()
        }
    }

    fn start<'a>(
        &'a self,
        _paths: &'a DaemonPaths,
        _limits: &'a Limits,
        _timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + 'a>> {
        Box::pin(async {
            let frank = std::env::current_exe()
                .map_err(|error| error.to_string())?
                .with_file_name("frank");
            let output = std::process::Command::new(&frank)
                .args(["daemon", "ps"])
                .output()
                .map_err(|error| format!("running {}: {error}", frank.display()))?;
            if output.status.success() {
                Ok(())
            } else {
                Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
            }
        })
    }
}
