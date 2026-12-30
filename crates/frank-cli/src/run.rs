use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Result;
use clap::CommandFactory;
use clap::error::ErrorKind;
use frank_headless::daemon_port::DaemonPort;
use frank_headless::{json, run, signals};
use frank_runtime::overrides::{RunApiKey, RunOverrides};
use frank_runtime::runtime::SessionFlags;
use frank_runtime::runtime::setup::Setup;
use tokio_util::sync::CancellationToken;

use crate::args::{Args, Command, DecideCmd, Mode, TodosCmd};
use crate::commands;
use crate::daemon_port::CliDaemon;
use crate::exit::exit_code;
use crate::print_options::print_options;

/// The capabilities `--supports` reports, so a script can gate on one before it asks for the capability's feature.
pub(crate) const CAPABILITIES: [&str; 1] = ["binary-refresh"];
pub mod print_sibling;
/// The providers are installed first, since the check reads the catalog rows they add; a refused `config set` line goes on, to check what it would write.
/// Memoized preflight: `main` may run it before the early-flag shortcut and `run` again before `lane`; later calls are free.
static PREFLIGHT: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();

/// Refuse (naming the error) when the global settings file cannot validate: a removed key such as a non-default `gate.frankBin` must not exit 0 on paths that never load settings (`--supports`, `--export`, `lane`, and `--version` beside other words); a lone `--version` or `--help` never reaches here (`early::lone_info_flag`), except in an update's staged copy, which loads settings because `frank update` judges it by its `--version` exit status. `--safe` engages the floor before the validation, so a safe run reads no file and cannot be refused here. The project layer is never read: [`frank_settings::validate_global_only`] parses the global file and checks its layer without resolving or running any `!command`, so the real load that follows still executes each one exactly once.
pub fn settings_preflight() -> Result<(), ExitCode> {
    // Scan only leading flags, value-aware (`args.rs` top-level `Args`): `--safe`/`--last-good` parse only before a subcommand/positional. A valued flag's non-flag value token is skipped (`--profile foo --safe` still sees `--safe`); the scan stops at `--` or the first unconsumed bare token (`-- --safe`, `msg --safe`, `lane list --safe` never engage the floor). `--export` takes up to two values; `--print`/`--list-models` optional values skip like required ones; `--tools`/`--exclude-tools` allow hyphen values (skip even flag-like tokens); `--name=value` and booleans skip nothing; unknown longs assumed valued. Shorts: `-p`/`-n` valued, `-t` hyphen-valued, a valued short mid-cluster carries the rest of the token (`-phello`); `-xt` is hyphen-valued, the other `expand_short_aliases` aliases are booleans. A lone `-` is a value.
    const VALUED: &[&str] = &["mode", "model", "account", "thinking", "provider", "system-prompt", "append-system-prompt", "allow", "read-root", "approval-mode", "endpoint", "api-key", "tab", "session", "name", "title", "fork", "session-dir", "session-id", "supports", "max-time", "plan-yolo-into", "dial", "goal", "models", "tui-mode", "theme", "use-theme", "profile", "config", "alias", "print", "list-models"];
    const HYPHEN: &[&str] = &["tools", "exclude-tools"];
    const BOOLS: &[&str] = &["version", "print-thoughts", "approve", "no-approve", "verbose", "no-tools", "no-builtin-tools", "no-mcp", "no-context-files", "no-skills", "no-prompt-templates", "no-themes", "no-extensions", "read-only", "continue", "resume", "panel", "no-session", "advisor", "plan", "plan-yolo", "prewalk", "offline", "help"];
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    let take = |i: usize| argv.get(i).is_some_and(|w| w.to_str().map_or(true, |w| !w.starts_with('-') || w == "-")); let (mut safe, mut last_good, mut index, mut daemon_start, mut daemon_word) = (false, false, 0, false, false); // daemon_start: the scan has passed the `daemon start` verb pair; daemon_word: it has passed a bare `daemon` word awaiting `start`
    while index < argv.len() {
        let Some(word) = argv[index].to_str() else { break };
        if !daemon_start && !daemon_word && word == "daemon" { daemon_word = true; index += 1; continue } // `daemon` seen: global flags may sit between it and `start` (`daemon --no-approve start --safe`)
        if daemon_word && !daemon_start && word == "start" { daemon_start = true; daemon_word = false; index += 1; continue }
        if daemon_word && word.starts_with('-') && word != "-" && word != "--" { /* an inherited flag between the two verbs: fall through to the flag scan */ } else if word == "--" || !word.starts_with('-') || word == "-" { break }
        index += 1;
        if let Some(body) = word.strip_prefix("--") {
            let (name, inline) = match body.split_once('=') { Some((name, _)) => (name, true), None => (body, false) };
            if inline { continue }
            if name == "safe" { safe = true; continue }
            if name == "last-good" { last_good = true; continue }
            if HYPHEN.contains(&name) { if index < argv.len() { index += 1 } } else if name == "export" { for _ in 0..2 { if !take(index) { break } index += 1 } } else if BOOLS.contains(&name) || (daemon_start && name == "foreground") { continue } else if VALUED.contains(&name) || take(index) { if take(index) { index += 1 } }
            continue;
        }
        if word == "-xt" { if index < argv.len() { index += 1 } continue }
        if matches!(word, "-nt" | "-nbt" | "-na" | "-nc" | "-ns" | "-np" | "-ne") { continue }
        let mut pending: Option<bool> = None;
        let cluster: Vec<char> = word[1..].chars().collect(); for (pos, flag) in cluster.iter().enumerate() { let last = pos + 1 == cluster.len(); match flag { 't' if last => pending = Some(true), 'p' | 'n' if last => pending = Some(false), 'p' | 'n' | 't' => break, _ => {} } }
        match pending { Some(true) => { if index < argv.len() { index += 1 } } Some(false) if take(index) => index += 1, _ => {} }
    }
    if safe && !frank_settings::safe::active() { if let Err(error) = frank_settings::safe::Floor::start(last_good) { eprintln!("frank: {error:#}"); return Err(ExitCode::FAILURE) } }
    // `frank host backup` and `frank host receive` run on a peer after this build is installed and before its removed
    // keys are taken out: the backup keeps them, and the receive takes them out (see `receive`).
    let host_step = std::env::args_os().nth(1).is_some_and(|word| word == "host")
        && std::env::args_os().nth(2).is_some_and(|word| word == "receive" || word == "backup");
    let version_only = std::env::args_os().nth(1).is_some_and(|word| matches!(word.to_str(), Some("--version" | "-V" | "-v")));
    let checked = PREFLIGHT.get_or_init(|| frank_providers::install().and_then(|()| if host_step { Ok(()) } else if version_only { frank_settings::validate_version_fatal() } else { frank_settings::validate_global_only() }).map_err(|error| format!("{error:#}")));
    match checked { Ok(()) => Ok(()), Err(_) if matches!(<Args as clap::Parser>::try_parse_from(std::env::args_os()), Ok(Args { command: Some(Command::Config { cmd: crate::args::ConfigCmd::Set(_) }), .. })) => Ok(()), Err(error) => { eprintln!("frank: {error}"); Err(ExitCode::FAILURE) } }
}

pub async fn run(early: Option<frank_tui::terminal::EarlyRaw>) -> ExitCode {
    let mut early = early;
    install_sigpipe_hook();
    if let Err(code) = settings_preflight() { return code }
    frank_runtime::prompt::install_doc_source(frank_docs::paths(), frank_docs::page);
    // `frank lane` has its own parser: its verbs are not in the top-level `Args`.
    let argv: Vec<OsString> = std::env::args_os().collect();
    if argv.get(1).is_some_and(|word| word == "lane") {
        if let Err(code) = apply_global_overrides(None) {
            return code;
        }
        let exit = crate::commands::lane::run(&argv[2..]).await;
        frank_proc::process_groups::kill_all();
        return exit;
    }
    let args = match Args::parse_args() {
        Ok(args) => args,
        Err(reason) => {
            eprintln!("frank: {reason}");
            return ExitCode::from(2);
        }
    };
    if let Some(code) = crate::early::identity_flags(&args) {
        return code;
    }
    if let Err(code) = apply_global_overrides(Some(&args)) {
        return code;
    }
    // Every command that can start or act on a daemon goes through the installed-binary check, so this binary registers it once, before dispatch.
    frank_daemon_control::daemon_spawn::set_installed_check(frank_update::update::ensure_installed_binary);
    let trust_override = args.trust_override();
    if let Err(code) = start_safe_floor(&args, trust_override).await {
        return code;
    }
    let mut overrides = run_options(&args); let flags = session_flags(&args, &overrides);
    if args.list_models.is_some() {
        let pattern = args.list_models.as_deref().filter(|p| !p.is_empty());
        return exit_code(frank_commands::list_models::run(trust_override, pattern).await);
    }
    if let Some(command) = &args.command {
        return match command {
            Command::Sessions { cmd } => crate::commands::sessions::run(cmd, trust_override),
            Command::Usage(query) => {
                crate::commands::usage::run(query, flags.session_dir, trust_override).await
            }
            Command::Kb { cmd } => crate::commands::kb::run(cmd, trust_override),
            Command::Session { cmd } => match cmd {
                crate::session_args::SessionCmd::Cmd { id, line } => {
                    crate::commands::session::cmd(id, line, trust_override).await
                }
            },
            Command::Doctor { json } => crate::commands::doctor::run(*json, trust_override).await,
            Command::Panel => crate::commands::panel::run_panel(trust_override),
            Command::Status { json, all, pretty, asks } => {
                crate::commands::status::run(*json, *all, *pretty, *asks, trust_override).await
            }
            Command::Bench(bench) => crate::commands::bench::run(bench, trust_override),
            Command::Seats => crate::commands::seats::run(trust_override),
            Command::Uninstall { yes, purge } => uninstall(*yes, *purge, trust_override).await,
            Command::Build { .. } | Command::Factory { .. } | Command::Gate(_) | Command::Update(_) | Command::Land { .. } => run_command(command, trust_override),
            Command::Decide { cmd } => run_decide(cmd, trust_override).await,
            Command::Judge {
                brief,
                report,
                agreement,
                ledger,
                rescore,
                transcripts,
            } => {
                run_judge(
                    brief.as_deref(),
                    report.as_deref(),
                    *agreement,
                    ledger.clone(),
                    transcripts.clone(),
                    *rescore,
                    trust_override,
                )
                .await
            }
            Command::Init {
                seed_from,
                installed_seed,
                host,
                project,
                dry_run,
                volume,
            } => match (host, volume) {
                (Some(name), _) => crate::commands::init::host(name, *project, *dry_run),
                (None, Some(name)) => crate::commands::init::volume(name, trust_override),
                (None, None) => {
                    crate::commands::init::run(seed_from.as_deref(), *installed_seed, trust_override)
                        .await
                }
            },
            Command::Approvals { cmd } => crate::commands::approvals::run(cmd, trust_override),
            Command::Config { cmd } => commands::config::run(cmd, trust_override).await,
            Command::Roots { cmd } => commands::roots::run(cmd.as_ref(), trust_override),
            Command::Prompt {
                brief,
                goal,
                playbook,
                target,
                change,
                acceptance,
                delegable,
                agent,
                cmd,
            } => {
                let named = frank_commands::config_show::NamedBrief {
                    playbook: playbook.as_deref(),
                    target: target.as_deref(),
                    change: change.as_deref(),
                    acceptance: acceptance.as_deref(),
                };
                let request = commands::prompt::Request {
                    brief,
                    goal,
                    named: &named,
                    delegable,
                    agent,
                    cmd,
                };
                commands::prompt::run(request, trust_override, &overrides).await
            }
            Command::Role { cmd } => commands::role::run(cmd, trust_override),
            Command::Model { cmd } => commands::model::run(cmd, trust_override),
            Command::Schedule(args) => commands::schedule::run(args, trust_override).await,
            Command::Share(share) => crate::commands::share::run(share, trust_override).await,
            Command::Proxy(proxy) => crate::commands::proxy::run(proxy, trust_override).await,
            Command::Intake(intake) => crate::commands::intake::run(intake, trust_override).await,
            Command::Daemon(daemon) => crate::commands::daemon::run(daemon, args.endpoint.as_deref(), trust_override).await,
            Command::Inbox(inbox) => crate::commands::inbox::run(inbox, trust_override).await,
            Command::Host(host) => crate::commands::host::run(host, trust_override).await,
            Command::Chan(chan) => crate::commands::chan::run(chan, trust_override).await,
            Command::Awake { cmd } => crate::commands::awake::run(cmd, trust_override).await,
            Command::Balance { cmd } => crate::commands::balance::run(cmd, trust_override),
            Command::Vault { cmd } => crate::commands::vault::run(cmd, trust_override),
            Command::Provider { cmd } => crate::commands::provider::run(cmd),
            Command::Studio { theme, pick, colour, preset, part, r#loop } => crate::commands::studio::run(theme, pick, *colour, preset, part, *r#loop, trust_override),
            Command::Profile { cmd } => crate::commands::profile::run(cmd, trust_override),
            Command::Backup {
                to,
                dry_run,
                allow_same_device,
                cmd,
            } => crate::commands::backup::run(to, *dry_run, *allow_same_device, cmd).await,
            Command::Import(imp) => crate::commands::import::run(imp, trust_override),
            Command::Lane(lane) => crate::commands::lane::run_lane(lane, trust_override).await, Command::Board(board) => crate::commands::lane::run_board(board, trust_override).await,
            Command::Experiment { cmd } => crate::commands::lane::run_experiment(cmd, trust_override).await,
            Command::Agents { json } => crate::commands::agents::run(*json, trust_override).await,
            Command::Todos { json, cmd: None } => crate::commands::todos::run(*json, trust_override).await,
            Command::Todos { cmd: Some(TodosCmd::Clear { phase, older_than }), .. } => crate::commands::todos::clear(phase.as_deref(), *older_than),
            Command::Rules { json } => crate::commands::rules::run(*json, trust_override),
            Command::Msg {
                to,
                text,
                json,
                urgent,
            } => crate::commands::msg::run(to, text, *json, *urgent, trust_override).await,
            Command::Mail {
                session,
                peek,
                follow,
                interval,
                json,
            } => {
                crate::commands::msg::mail(session, *peek, *follow, *interval, *json, trust_override)
                    .await
            }
            Command::Ext { cmd } => crate::commands::ext::run(cmd, trust_override),
            Command::Plugin { cmd } => crate::commands::plugin::run(cmd, trust_override),
            Command::Acp => {
                crate::commands::acp::run(args.model.as_deref(), trust_override, &flags).await
            }
            Command::AcpClient {
                cwd,
                agent_command,
                prompt,
            } => crate::commands::acp_client::run(cwd.as_deref(), agent_command, prompt),
            Command::Mcp { cmd } => crate::commands::mcp::run(cmd, trust_override, &flags).await,
            Command::List { cmd } => crate::commands::list::run(cmd, trust_override),
            Command::Accounts(accounts) => {
                crate::commands::accounts::run(accounts, trust_override).await
            }
            Command::Login {
                provider,
                label,
                no_browser,
                base_url,
                key_from_stdin,
                key_env,
                no_models,
            } => {
                crate::commands::login::run(
                    provider.as_deref(),
                    label.as_deref(),
                    *no_browser,
                    base_url.as_deref(),
                    *key_from_stdin,
                    key_env.as_deref(),
                    *no_models,
                    trust_override,
                )
                .await
            }
            Command::Curation { cmd, path, system, role, subrole, shared } => crate::commands::curation::run(cmd, path, system, role, subrole, shared, trust_override),
            Command::Orch(orch) => crate::commands::orch::run(orch, trust_override).await,
            Command::Replay(rep) => crate::commands::replay::run(rep, trust_override).await,
            Command::Task(task) => crate::commands::task::run(task, trust_override),
            Command::Ttft(query) => {
                crate::commands::ttft::run(query, flags.session_dir, trust_override)
            }
        };
    }
    if let Some(name) = args.tab.as_deref() {
        return crate::commands::panel::run_tab(name, trust_override);
    }
    if let Some(export) = &args.export { return export_arm(export); }
    if let Some(name) = &args.name
        && let Err(reason) = frank_headless::run::check_session_name(name, trust_override)
    {
        eprintln!("frank: {reason}");
        return ExitCode::from(2);
    }
    // stderr only: stdout carries the rpc protocol. A line and no refusal, since clients may pass these today.
    if args.mode == Mode::Rpc {
        let ignored = args.rpc_ignored_flags();
        if !ignored.is_empty() {
            eprintln!("frank: `--mode rpc` ignores these flags: {}", ignored.join(", "));
        }
    }
    // The two stdio modes read their own records from stdin, so they start before stdin is read here.
    match args.mode { Mode::Rpc => return crate::commands::daemon::rpc_mode(trust_override, &flags).await, Mode::Acp => return crate::commands::acp::run(args.model.as_deref(), trust_override, &flags).await, Mode::Text | Mode::Json => {} }
    // A bare positional is the terminal's convenience: a script/lane mistyping a subcommand must not open a session (piped stdin or not), so a headless prompt takes -p (piped stdin alone is a prompt).
    if args.print.is_none() && !args.messages.is_empty() && !std::io::stdin().is_terminal() {
        eprintln!("frank: `{}` is not a command. Run `frank --help` for the list; a headless prompt takes -p.", args.messages[0]);
        return ExitCode::from(2);
    }
    // Read stdin only now: `daemon rpc` and `daemon attach` read their own JSONL from it, and an export never waits on an open stdin.
    let stdin = frank_headless::run::piped_stdin();
    if args.resume && stdin.is_some() {
        eprintln!("frank: `--resume` is for the chat screen and cannot be used with piped stdin");
        return ExitCode::from(2);
    }
    if args.panel && stdin.is_some() {
        eprintln!("frank: `--panel` is for the chat screen and cannot take a message from a piped stdin");
        return ExitCode::from(2);
    }
    // The early command arms kept the values `run_options` seeded, as they never open a session
    // through `run_local`.
    overrides = print_options(overrides, args.provider.clone(), has_message(&args), resumes(&args), stdin.is_some());
    let print_mode = overrides.print;
    // The first `flags` borrows `overrides`; every early arm that used it has returned by
    // here, so rebuild it over the corrected overrides for the run that follows.
    let flags = session_flags(&args, &overrides);
    // The chat re-execs before any settings load prints, so each warning prints once. Only a chat
    // (no message, no goal) reaches the chat screen.
    if args.mode == Mode::Text
        && !print_mode
        && args.goal.is_none()
        && let Err(error) = frank_chat_state::refresh::reexec_with_malloc_env_before(trust_override, || {
            // The exec replaces the process, so the tty goes back cooked first; the exec'd chat arms it again.
            if let Some(guard) = early.take() {
                guard.disarm();
            }
        })
    {
        eprintln!("frank: {error:#}");
        return ExitCode::FAILURE;
    }
    check_chat_tool_flags(&args, print_mode);
    crate::prewalk_args::check(&args, print_mode);
    check_goal_and_plan_yolo_flags(&args, print_mode, stdin.is_some());
    let (messages, images) = if args.goal.is_none() && (print_mode || args.mode == Mode::Json) {
        match assemble_print_messages(&args, stdin.as_deref()) {
            Ok(assembled) => assembled,
            Err(code) => return code,
        }
    } else {
        (Vec::new(), Vec::new())
    };
    let daemon: Arc<dyn DaemonPort> = Arc::new(CliDaemon);
    let exit = Box::pin(run_local(&args, &messages, images, trust_override, &flags, &daemon, early)).await;
    frank_proc::process_groups::kill_all();
    exit
}

/// Runs `frank decide` on a blocking thread (the backend blocks on HTTP); prints the label, exits 0, or 1 with `frank: <error>`.
async fn run_decide(cmd: &DecideCmd, trust_override: Option<bool>) -> ExitCode {
    let cmd = cmd.clone();
    let labelled = tokio::task::spawn_blocking(move || match cmd {
        DecideCmd::Classify { text } => frank_commands::decide::classify(trust_override, &text),
        DecideCmd::Rate { message, reply } => {
            frank_commands::decide::rate(trust_override, &message, &reply)
        }
        DecideCmd::ToolUse {
            keyword,
            table,
            text,
        } => {
            if table {
                frank_commands::decide::tool_use_table(trust_override)
                    .map(|lines| lines.join("\n"))
            } else {
                let Some(text) = text else {
                    anyhow::bail!("frank decide tool-use needs TEXT, or - to read stdin");
                };
                let text = if text == "-" {
                    let mut all = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut all)?;
                    all
                } else {
                    text
                };
                frank_commands::decide::tool_use(trust_override, &text, keyword).map(|answer| {
                    if let Some(error) = &answer.backend_error {
                        eprintln!(
                            "frank: the decision backend did not answer ({error}); the word list decided"
                        );
                    }
                    if answer.asks { "ask" } else { "none" }.to_owned()
                })
            }
        }
        DecideCmd::Principles { text, named, reads } => {
            frank_commands::decide::principles(
                trust_override,
                &text,
                named.as_deref(),
                reads.as_deref(),
            )
        }
        DecideCmd::List { last } => frank_commands::decide::list(trust_override, last),
    })
    .await;
    match labelled {
        Ok(Ok(label)) => {
            if !label.is_empty() {
                println!("{label}");
            }
            ExitCode::SUCCESS
        }
        Ok(Err(error)) => exit_code::<String>(Err(format!("{error:#}"))),
        Err(error) => exit_code::<String>(Err(error.to_string())),
    }
}

/// Runs `frank judge` on a blocking thread (HTTP, and git for `--agreement`): exit 0 when every acceptance line passes, 1 when one fails; `--agreement` exits 0 once its table is printed.
async fn run_judge(
    brief: Option<&std::path::Path>,
    report: Option<&std::path::Path>,
    agreement: bool,
    ledger: Option<PathBuf>,
    transcripts: Option<PathBuf>,
    rescore: Option<usize>,
    trust_override: Option<bool>,
) -> ExitCode {
    if agreement {
        let printed = tokio::task::spawn_blocking(move || {
            frank_commands::judge::agreement_report(trust_override, ledger, transcripts, rescore)
        })
        .await;
        return match printed {
            Ok(Ok(text)) => {
                print!("{text}");
                exit_code::<String>(Ok(()))
            }
            Ok(Err(error)) => exit_code::<String>(Err(format!("{error:#}"))),
            Err(error) => exit_code::<String>(Err(error.to_string())),
        };
    }
    let (Some(brief), Some(report)) = (brief, report) else {
        return exit_code::<String>(Err(
            "`--brief` and `--report` are required unless `--agreement` is given".to_owned(),
        ));
    };
    let (brief, report) = (brief.to_owned(), report.to_owned());
    let scored = tokio::task::spawn_blocking(move || {
        frank_commands::judge::run(trust_override, &brief, &report)
    })
    .await;
    match scored {
        Ok(Ok(true)) => ExitCode::SUCCESS,
        Ok(Ok(false)) => ExitCode::FAILURE,
        Ok(Err(error)) => exit_code::<String>(Err(format!("{error:#}"))),
        Err(error) => exit_code::<String>(Err(error.to_string())),
    }
}

/// Runs a lifted subcommand. Each arm reads the settings it needs from one `Setup` load.
fn run_command(command: &Command, trust_override: Option<bool>) -> ExitCode {
    let setup = match Setup::load(trust_override) {
        Ok(setup) => setup,
        Err(error) => return exit_code(Err::<(), _>(error)),
    };
    let reload = || Setup::load(trust_override).map(|setup| setup.loaded);
    match command {
        Command::Build { cmd } => commands::build::run(
            cmd,
            &setup.app,
            &setup.global_only.settings,
            &setup.agent_dir,
            &setup.global_file,
            &reload,
        ),
        Command::Factory { cmd } => commands::factory::run(cmd, &setup, trust_override),
        Command::Gate(gate) => {
            commands::gate::run(gate, &setup.global_only.settings, &setup.agent_dir)
        }
        Command::Land { branch, trunk, remote, dry_run } => {
            crate::commands::land::run(branch, trunk.as_deref(), remote.as_deref(), *dry_run, &setup.global_only.settings, trust_override)
        }
        Command::Update(update) => {
            commands::update::run(update, &setup.global_only.settings, &setup.agent_dir)
        }
        _ => unreachable!("run_command is called for the lifted commands only"),
    }
}

/// `frank uninstall`. The daemon of this agent folder is stopped by the same `frank daemon stop` the
/// daemon verbs run, awaited inside the removal after its confirmation.
async fn uninstall(yes: bool, purge: bool, trust_override: Option<bool>) -> ExitCode {
    let setup = match Setup::load(trust_override) {
        Ok(setup) => setup,
        Err(error) => return exit_code(Err::<(), _>(error)),
    };
    let stop = async {
        commands::daemon::lifecycle(
            frank_daemon_control::daemon::DaemonCmd::Stop { force: false },
            trust_override,
        )
        .await
            == ExitCode::SUCCESS
    };
    ExitCode::from(
        frank_update::uninstall::run_cli(yes, purge, &setup.global_only.settings, &setup.agent_dir, stop).await,
    )
}

/// Rust ignores SIGPIPE, so `println!` panics on a closed pipe (an earlier issue): every printing subcommand shares this hook — a print dead on a broken stdout or stderr pipe (os error 32) exits 141 quietly. Paths handling closed pipes on purpose (frank-daemon-control::daemon_out, json and rpc modes, lane teardown) return the error instead; any other print failure keeps the panic.
pub(crate) fn install_sigpipe_hook() {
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

/// Sets the process-wide overrides that the settings and the run read.
fn apply_global_overrides(args: Option<&Args>) -> Result<(), ExitCode> {
    frank_runtime::profile_resume::set_binary(frank_types::build_id().sha);
    frank_settings::set_theme_override(args.and_then(|a| a.theme.clone()));
    frank_settings::set_tui_mode_override(args.and_then(|a| a.tui_mode));
    if let Err(error) =
        frank_settings::set_profile_override(args.and_then(|a| a.profile.clone()))
    {
        eprintln!("frank: {error:#}");
        return Err(ExitCode::FAILURE);
    }
    if let Err(error) = frank_settings::set_config_override(args.and_then(|a| a.config.as_deref()))
    {
        eprintln!("frank: {error:#}");
        return Err(ExitCode::FAILURE);
    }
    Ok(())
}

async fn start_safe_floor(args: &Args, trust_override: Option<bool>) -> Result<(), ExitCode> {
    if !args.safe {
        return Ok(());
    }
    let floor = match frank_settings::safe::Floor::start(args.last_good) {
        Ok(floor) => floor,
        Err(error) => {
            eprintln!("frank: {error:#}");
            return Err(ExitCode::FAILURE);
        }
    };
    // The floor is this process's. A running daemon keeps its own settings and profile for the
    // sessions it serves, so the line names it when one is up.
    match crate::role_args::replace_skips_probe_answering(args, trust_override).await {
        Ok(Some(pid)) => eprintln!(
            "frank: safe mode: this process runs on the built-in settings floor; the running daemon (pid {pid}) serves attached sessions on its own settings files and profile; a session the run opens takes the profile --profile names, when it names one."
        ),
        Ok(None) => eprintln!("frank: {}", floor.line()),
        Err(error) => {
            eprintln!("frank: {error}");
            return Err(ExitCode::FAILURE);
        }
    }
    Ok(())
}

/// `-p` or a bare message.
fn has_message(args: &Args) -> bool {
    args.print.is_some() || !args.messages.is_empty()
}

/// The run continues or names a session.
fn resumes(args: &Args) -> bool {
    args.continue_session || args.session.is_some() || args.fork.is_some() || args.session_id.is_some()
}

fn run_options(args: &Args) -> RunOverrides {
    let flags = RunOverrides {
        advisor: args.advisor,
        plan: args.plan,
        thinking: args.thinking,
        prewalk: args.prewalk.prewalk,
        tools: args.tool_selection(),
        exclude_tools: args.exclude_tools.clone(),
        allow: args.allow_policy(),
        approval_mode: args.approval_mode.as_deref().map(approval_mode_of),
        read_roots: args.read_roots.clone(),
        system_prompt: args.system_prompt.clone(),
        append_system_prompt: args.append_system_prompt.clone(),
        no_mcp: args.no_mcp,
        no_context_files: args.no_context_files,
        no_skills: args.no_skills,
        no_prompt_templates: args.no_prompt_templates,
        no_themes: args.no_themes,
        no_extensions: args.no_extensions,
        api_key: args.api_key.as_deref().map(RunApiKey::new),
        offline: args.offline,
        enabled_models: args.enabled_models(),
        ..RunOverrides::default()
    };
    // Before stdin is read, both print flags keep the narrower seed, a message opening a new
    // session; `run` sets them again from the full signal.
    print_options(flags, args.provider.clone(), has_message(args) && !resumes(args), false, false)
}

pub(crate) fn approval_mode_of(mode: &str) -> frank_types::ApprovalMode {
    match mode {
        "always-ask" => frank_types::ApprovalMode::AlwaysAsk,
        "write" => frank_types::ApprovalMode::Write,
        "project" => frank_types::ApprovalMode::Project,
        _ => frank_types::ApprovalMode::Yolo,
    }
}

/// `--allow`, `--read-only` and `--read-root` are for print mode: the chat screen takes its gate from settings.
fn check_chat_tool_flags(args: &Args, print_mode: bool) {
    if args.mode == Mode::Text
        && !print_mode
        && (args.allow.is_some() || args.read_only || !args.read_roots.is_empty())
    {
        Args::command().error(ErrorKind::ArgumentConflict, "`--allow`, `--read-only` and `--read-root` need a message or piped input: the chat screen runs on the daemon, which builds its gate from settings").exit();
    }
}

fn check_goal_and_plan_yolo_flags(args: &Args, print_mode: bool, stdin_present: bool) {
    if args.goal.is_some() {
        if !print_mode || args.mode != Mode::Text {
            Args::command().error(ErrorKind::ArgumentConflict, "`--goal` requires text print mode: frank -p --goal <objective>").exit();
        }
        if args.goal.as_deref().is_some_and(|goal| goal.trim().is_empty()) {
            Args::command().error(ErrorKind::ValueValidation, "`--goal` needs an objective").exit();
        }
        let carries_text = args.print.as_deref().is_some_and(|text| !text.trim().is_empty()) || !args.messages.is_empty() || stdin_present;
        if carries_text {
            Args::command().error(ErrorKind::ArgumentConflict, "`--goal` carries its own objective: pass no message, @file argument or stdin with it").exit();
        }
    }
    if args.plan_yolo && (!print_mode || args.mode != Mode::Text) {
        Args::command().error(ErrorKind::ArgumentConflict, "`--plan-yolo` requires text print mode with a message").exit();
    }
}

fn session_flags<'a>(args: &'a Args, overrides: &'a RunOverrides) -> SessionFlags<'a> {
    SessionFlags {
        no_session: args.no_session,
        continue_session: args.continue_session,
        session: args.session.as_deref(),
        fork: args.fork.as_deref(),
        claimed: None, name: args.name.as_deref(), session_dir: args.session_dir.as_deref(), overrides, session_id: args.session_id.as_deref(), lease_session: false,
    }
}

/// `--export PATH [OUT]`: writes the session file as a standalone HTML viewer. No agent starts.
fn export_arm(export: &[PathBuf]) -> ExitCode {
    let output = export.get(1).map(PathBuf::as_path);
    let code = frank_admin::export::run(&export[0], output);
    ExitCode::from(u8::try_from(code).expect("an export exit code fits in u8"))
}

/// Assembles print turns: element 0 is the first message with `@file` args and piped stdin; each further positional is its own turn; blank turns are dropped. The images of the `@file` args ride with the first turn.
fn assemble_print_messages(
    args: &Args,
    stdin: Option<&str>,
) -> Result<(Vec<String>, Vec<frank_types::ImageContent>), ExitCode> {
    let mut candidates: Vec<String> = args.print.iter().filter(|print| !print.is_empty()).cloned().collect();
    candidates.extend(args.messages.iter().cloned());
    let (file_args, messages) = split_messages(&candidates);
    let setup = match frank_runtime::runtime::setup::Setup::load(args.trust_override()) {
        Ok(setup) => setup,
        Err(error) => {
            eprintln!("frank: {error:#}");
            return Err(ExitCode::FAILURE);
        }
    };
    let read = setup.loaded.settings.get::<frank_settings::tool_tuning::ReadToolSettings>();
    let assembled = match frank_headless::run::assemble_message(
        messages.first().copied(),
        &file_args,
        stdin,
        read,
        setup.app.tools,
    ) {
        Ok(assembled) => assembled,
        Err(error) => return Err(exit_code(Err::<(), _>(error))),
    };
    let turns: Vec<String> = std::iter::once(assembled.text).chain(messages.iter().skip(1).map(|message| (*message).to_owned())).filter(|turn| !turn.trim().is_empty()).collect();
    if turns.is_empty() {
        eprintln!("frank: no message: pass one as an argument, after -p, or on stdin");
        return Err(ExitCode::FAILURE);
    }
    Ok((turns, assembled.images))
}

// The print and json runs run the chat here, inside a LocalSet.
async fn run_local(
    args: &Args,
    messages: &[String],
    images: Vec<frank_types::ImageContent>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    daemon: &Arc<dyn DaemonPort>,
    early: Option<frank_tui::terminal::EarlyRaw>,
) -> ExitCode {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(run_session(
            args,
            messages,
            images,
            trust_override,
            flags,
            daemon,
            early,
        )))
        .await
}

/// Runs the chosen mode: the first SIGHUP/SIGINT/SIGTERM/SIGALRM cancels and waits for wind-down, a later one kills process groups at once; exit code is 128 plus the signal number.
async fn run_session(
    args: &Args,
    messages: &[String],
    images: Vec<frank_types::ImageContent>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    daemon: &Arc<dyn DaemonPort>,
    early: Option<frank_tui::terminal::EarlyRaw>,
) -> ExitCode {
    // Handlers go in before the settings load, so a stop during it is caught and exits with its line; the exit-line cap is read from that load.
    let mut signals = match signals::Signals::new(frank_chat::hangup::arm_for_signal) {
        Ok(signals) => signals,
        Err(error) => {
            eprintln!("frank: installing signal handlers: {error}");
            return ExitCode::FAILURE;
        }
    };
    let (argv_max_chars, plan_dial, plan_cost_model) = match Setup::load(trust_override) {
        Ok(setup) => {
            if args.verbose {
                let daemon = setup.global_only.settings.get::<frank_settings::daemon::DaemonSettings>();
                let paths = match frank_rpc::daemon::DaemonPaths::resolve(&daemon.dir, &setup.agent_dir) {
                    Ok(paths) => paths,
                    Err(error) => {
                        eprintln!("frank: {error}");
                        return ExitCode::FAILURE;
                    }
                };
                let path = paths.log();
                if let Err(error) = frank_machine::process_log::open(&path, daemon.log_max_bytes) {
                    eprintln!("frank: opening debug log {}: {error}", path.display());
                    return ExitCode::FAILURE;
                }
                eprintln!("verbose: debug log at {}", path.display());
                let _ = frank_machine::process_log::write_line(&format!(
                    "frank: verbose: build {} agent {}",
                    frank_types::build_id().sha,
                    setup.agent_dir.display()
                ));
            }
            let plan = setup.loaded.settings.get::<frank_settings::plan::PlanSettings>();
            (
                setup
                    .loaded
                    .settings
                    .get::<frank_settings::chat::ChatSettings>()
                    .exit_sender_argv_max_chars,
                plan.dial.clone(),
                plan.cost_model.clone(),
            )
        }
        Err(error) => {
            eprintln!("frank: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let dial = args.dial.as_deref().unwrap_or(&plan_dial);
    let execution_model = match args.plan_yolo_into.as_deref() {
        Some(model) => Some(model.to_owned()),
        None if dial == "cost" => Some(plan_cost_model),
        None => None,
    };
    let cancel = CancellationToken::new();
    // A chat keeps its turn in the daemon: the signal that ends this process detaches it, and its
    // turn loop stops on `leaving` before the turn can be told to cancel.
    let leaving = CancellationToken::new();
    // A print or json run runs its tools here, so it records the process groups before the first
    // one starts.
    signals::record_groups(trust_override);
    let model = args.model.as_deref();
    let account = args.account.as_deref();
    let mut run = std::pin::pin!(async {
        match (args.mode, messages) {
            (Mode::Text, _) if args.goal.is_some() => {
                run::run_goal(
                    args.goal.as_deref().expect("a goal objective"),
                    model,
                    account,
                    trust_override,
                    flags,
                    &cancel,
                    daemon,
                )
                .await
            }
            (Mode::Text, [_, _, ..]) if args.plan_yolo => Err(anyhow::anyhow!(
                "`--plan-yolo` takes one message: pass one message after -p or as an argument"
            )),
            (Mode::Text, [message, ..]) if args.plan_yolo => {
                run::run_plan_yolo(
                    message,
                    model,
                    account,
                    trust_override,
                    flags,
                    dial,
                    execution_model.as_deref(),
                    &cancel,
                    daemon,
                )
                .await
            }
            (Mode::Text, [_, ..]) => {
                run::run_print(
                    messages,
                    images,
                    model,
                    account,
                    trust_override,
                    flags,
                    &cancel,
                    args.print_thoughts,
                    daemon,
                )
                .await
            }
            (Mode::Text, []) => {
                tokio::task::LocalSet::new().run_until(Box::pin(frank_chat::run_chat(
                        model,
                        account,
                        trust_override,
                        flags,
                        args.panel,
                        args.resume,
                        &frank_types::build_id(),
                        &cancel,
                        &leaving,
                        Arc::new(crate::commands::chat::CliChat),
                        early,
                    )))
                    .await
            }
            (Mode::Rpc | Mode::Acp, _) => unreachable!("the stdio modes return before stdin is read"),
            (Mode::Json, _) => {
                json::run_json_mode(
                    messages,
                    images,
                    model,
                    account,
                    trust_override,
                    flags,
                    &cancel,
                    daemon,
                )
                .await
            }
        }
    });
    let mut shutdown = None;
    // A run with no chat or a named goal is a print turn.
    let print_turn = args.goal.is_some() || !messages.is_empty() || !matches!(args.mode, Mode::Text);
    let max_time = args.max_time;
    let mut timed_out = false;
    let deadline = async {
        match max_time {
            Some(duration) => tokio::time::sleep(duration).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(deadline);
    let mut deadline_notice = None;
    let result = loop {
        tokio::select! {
            result = &mut run => break result,
            _ = &mut deadline, if !timed_out => {
                timed_out = true;
                leaving.cancel();
                cancel.cancel();
                deadline_notice = Some(tokio::task::spawn_blocking(|| frank_tui::sink::write_exit_line("frank: session exceeded --max-time".to_owned())));
            }
            signal = signals.recv(argv_max_chars) => {
                if shutdown.is_some() {
                    // A second signal means the run will not wind down: stop waiting for it.
                    frank_proc::process_groups::kill_all();
                    return stopped_by(&signal, print_turn);
                }
                shutdown = Some(signal);
                leaving.cancel();
                cancel.cancel();
            }
        }
    };
    if let Some(notice) = deadline_notice {
        // The process must not exit before the line has drained.
        let _ = notice.await;
    }
    match shutdown {
        Some(shutdown) => stopped_by(&shutdown, print_turn),
        None if timed_out => {
            frank_machine::process_log::note_exit("frank", "error: session exceeded --max-time");
            ExitCode::FAILURE
        }
        None => {
            // Entries reach the sessions writer from the transcript writer, so that one drains
            // first.
            if print_turn {
                frank_session::session::store::flush_transcript_writer();
                // A signal still ends the run while the archive is slow to take the entries.
                tokio::select! {
                    () = frank_archive::index::flush_sessions_writers() => {}
                    signal = signals.recv(argv_max_chars) => {
                        note_stopped(&signal);
                        frank_proc::process_groups::kill_all();
                        // Exit, not return: `main` dropping the runtime would join an archive write still waiting on the lock.
                        // The run had finished, so it keeps its own code.
                        std::process::exit(i32::from(result.is_err()));
                    }
                }
            }
            exit_code(result)
        }
    }
}

/// Notes the exit of a run that a signal stopped and names the signal.
fn note_stopped(shutdown: &signals::Shutdown) {
    frank_machine::process_log::note_exit("frank", &shutdown.reason);
    // Not `eprintln!`: it panics on a hung-up tty and blocks for ever on a stalled one.
    frank_tui::sink::write_exit_line(shutdown.notice().to_string());
}

/// Ends a run that a signal stopped: notes it and gives the signal's exit code, which is
/// non-zero for a print turn and zero for a chat stopped by SIGTERM.
fn stopped_by(shutdown: &signals::Shutdown, print_turn: bool) -> ExitCode {
    note_stopped(shutdown);
    let code = if print_turn { shutdown.interrupted_exit_code() } else { shutdown.exit_code };
    ExitCode::from(u8::try_from(code).expect("a signal exit code fits in u8"))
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

