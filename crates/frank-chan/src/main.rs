//! The `frank-chan` binary: runs one channel account's program against the daemon. Its build
//! identity is stamped by this crate's `build.rs` (the old `frank-cli` stamp) and installed in `main`,
//! so `--version` and the daemon handshake read the same value.
//!
//! Shape copied from `frank-panel`: a manual argument parser, the build identity, and a thin call
//! into the library. The account row comes from `chan.accounts`, the store from `chan.dir`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use frank_chan_discord::{DiscordAdapter, DiscordConfig};
use frank_chan_obsidian::{ObsidianAdapter, ObsidianConfig};
use frank_chan_router::RpcDaemon;
use frank_chan_slack::{SlackAdapter, SlackConfig, pick};
use frank_chan_stdio::StdioAdapter;
use frank_chan_store::Store;
use frank_chan_telegram::{TelegramAdapter, TelegramConfig};
use frank_chan_types::{Account, ChannelAdapter};
use frank_chan_webhook::{WebhookAdapter, WebhookConfig};
use frank_rpc::daemon::{DaemonPaths, build_id, install_build_id};
use frank_settings::chan::ChanSettings;
use frank_settings::daemon::DaemonSettings;
use frank_types::BuildId;
use serde::Deserialize;

const USAGE: &str = "usage: frank-chan [--stdio] --account <id> [--dir <daemon dir>] | --version";

/// Builds one account's adapter. The second argument is the account's adapter config file. The
/// third is `chan.telegramHttpTimeoutSecs`, which only Telegram reads.
type MakeAdapter = fn(&Account, &std::path::Path, u64) -> Result<Box<dyn ChannelAdapter>>;

/// Each channel flag's adapter. A later channel adds one row.
const ADAPTERS: &[(&str, MakeAdapter)] = &[
    ("stdio", |_, _, _| Ok(Box::new(StdioAdapter::new()))),
    ("webhook", webhook),
    ("telegram", telegram),
    ("slack", slack),
    ("discord", discord),
    ("obsidian", obsidian),
];

/// Reads an adapter config file. A missing file reads as an empty one, so every key takes its
/// crate default; a missing required key is an error that names the file.
fn read_config<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> Result<T> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    toml::from_str(&text).with_context(|| format!("adapter config {}", path.display()))
}

fn webhook(_: &Account, path: &std::path::Path, _: u64) -> Result<Box<dyn ChannelAdapter>> {
    let config: WebhookConfig = read_config(path)?;
    Ok(Box::new(WebhookAdapter::new(config)?))
}

/// The account file's `requestTimeoutSecs` wins when it has the key. A missing file has no key, so
/// the chan setting applies.
fn telegram(
    _: &Account,
    path: &std::path::Path,
    http_timeout: u64,
) -> Result<Box<dyn ChannelAdapter>> {
    let file: toml::Table = read_config(path)?;
    let omitted = !file.contains_key("requestTimeoutSecs");
    let mut config: TelegramConfig = read_config(path)?;
    if omitted {
        config.request_timeout_secs = http_timeout.max(1);
    }
    Ok(Box::new(TelegramAdapter::new(config)?))
}

fn discord(_: &Account, path: &std::path::Path, _: u64) -> Result<Box<dyn ChannelAdapter>> {
    let config: DiscordConfig = read_config(path)?;
    Ok(Box::new(DiscordAdapter::new(config)?))
}

/// The offset file sits beside the account config.
fn obsidian(_: &Account, path: &std::path::Path, _: u64) -> Result<Box<dyn ChannelAdapter>> {
    let config: ObsidianConfig = read_config(path)?;
    Ok(Box::new(ObsidianAdapter::new(
        config,
        path.with_extension("offset"),
    )?))
}

/// Slack's crate takes both tokens in its config and does not run the credential, so the tokens
/// come from the account's credential argv here, as `frank-chan-discord` reads its own.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SlackFile {
    api_base: String,
    reconnect_ms: u64,
    #[serde(default = "default_request_timeout_secs")]
    request_timeout_secs: u64,
    /// Each is optional: an absent key is the old program's behaviour, the bound off.
    #[serde(default)]
    socket_idle_secs: Option<u64>,
    #[serde(default)]
    retry_after_max_secs: Option<u64>,
    #[serde(default)]
    envelope_window: Option<usize>,
}

fn default_request_timeout_secs() -> u64 {
    8
}

fn slack(account: &Account, path: &std::path::Path, _: u64) -> Result<Box<dyn ChannelAdapter>> {
    let file: SlackFile = read_config(path)?;
    let tokens = pick(&run_credential(&account.credential)?)?;
    Ok(Box::new(SlackAdapter::new(SlackConfig {
        api_base: file.api_base,
        app_token: tokens.app,
        bot_token: tokens.bot,
        reconnect_ms: file.reconnect_ms,
        request_timeout_secs: file.request_timeout_secs,
        socket_idle_secs: file.socket_idle_secs,
        retry_after_max_secs: file.retry_after_max_secs,
        envelope_window: file.envelope_window,
    })?))
}

/// Runs a credential argv (no shell). It must exit 0; its stdout is returned untrimmed.
fn run_credential(argv: &[String]) -> Result<String> {
    let Some((program, args)) = argv.split_first() else {
        bail!("credential command is empty");
    };
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .context("running the credential command")?;
    if !output.status.success() {
        bail!("credential command failed: {}", output.status);
    }
    String::from_utf8(output.stdout).context("credential command printed non-UTF-8 output")
}

enum Command {
    Version,
    Help,
    Run(Run),
}

struct Run {
    /// `--stdio` was given: the account must be a stdio account.
    stdio: bool,
    account: String,
    dir: Option<PathBuf>,
}

/// The build identity `build.rs` stamped into this binary.
const BUILD_ID: BuildId = BuildId {
    version: env!("FRANK_VERSION"),
    sha: env!("FRANK_BUILD_SHA"),
};

/// The chat-call deadline, seconds: the row default of `rpc.callTimeoutSecs` at cd5a1377ec8.
const CALL_TIMEOUT_SECS: u64 = 30;
/// The daemon-wire record cap, bytes: the row default of `rpc.recordMaxBytes` at cd5a1377ec8.
const RECORD_MAX_BYTES: usize = 67_108_864;

/// Publishes the daemon-wire limits before any connection: frank-rpc panics on a connection with no
/// record-cap reader installed, and a chat call with no installed deadline waits without bound. No
/// `rpc` group is registered in `frank-settings`, so the old row defaults stand in and the keys are not
/// read; frank-chan does not read the `[rpc]` table that `frank-panel` reads.
fn install_wire_limits() {
    frank_rpc::transport::install_record_cap(|| RECORD_MAX_BYTES);
    frank_rpc::host::install_call_deadline(|| Duration::from_secs(CALL_TIMEOUT_SECS));
}

fn main() -> ExitCode {
    install_build_id(BUILD_ID);
    install_wire_limits();
    let command = match parse(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(reason) => {
            eprintln!("frank-chan: {reason}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match command {
        Command::Version => {
            let id = build_id();
            println!("frank-chan {} ({})", id.version, id.sha);
            ExitCode::SUCCESS
        }
        Command::Help => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Command::Run(run) => match serve(run) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("frank-chan: {error:#}");
                ExitCode::FAILURE
            }
        },
    }
}

/// Reads the arguments. `--account` is required; the account's `channel` picks the adapter row.
fn parse(mut args: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut stdio = false;
    let mut account = None;
    let mut dir = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" => return Ok(Command::Version),
            "--help" | "-h" => return Ok(Command::Help),
            "--stdio" => stdio = true,
            "--account" => {
                let id = args.next().ok_or("--account needs an id")?;
                account = Some(id);
            }
            "--dir" => {
                let path = args.next().ok_or("--dir needs a path")?;
                dir = Some(PathBuf::from(path));
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let account = account.ok_or("--account is required")?;
    Ok(Command::Run(Run {
        stdio,
        account,
        dir,
    }))
}

fn serve(run: Run) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .enable_io()
        .build()
        .context("starting the channel's runtime")?;
    runtime.block_on(run_account(run))
}

/// Reads the agent directory and the settings the channel program runs with. The project layer is
/// not read: the project is never trusted here, so the global layer alone decides, as a headless
/// run with no stored trust decision does. The old setup's notice that the project file is not applied
/// for an untrusted run (`setup.rs:260` at cd5a1377ec8) is not printed. Unlike the old `Setup::load`,
/// this does not apply the
/// selected profile's `[settings]` patches (`FRANK_PROFILE`, `activeProfile`) and runs none of its
/// setup checks (bash config, children, `init.seedDir`, model sets, the `[ai]` text install). Their
/// owners exist in this tree (`frank_settings::Loaded::apply_profile`, `frank_tools` bash config,
/// `frank_mcp` children, `frank_settings::assets`, `frank_config::text::load`), but frank-chan does not
/// depend on the crates that call them.
fn read_settings() -> Result<(PathBuf, frank_settings::Loaded)> {
    let cwd = std::env::current_dir()?;
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?;
    let agent_dir = frank_config::app::process_agent_dir(&app)?;
    let global_file = agent_dir.join(frank_settings::FILE);
    let project_file = cwd.join(&app.project_config_dir).join(frank_settings::FILE);
    let loaded = frank_settings::load(&global_file, &project_file, false)?;
    for warning in &loaded.warnings {
        eprintln!("{warning}");
    }
    Ok((agent_dir, loaded))
}

async fn run_account(run: Run) -> Result<()> {
    let (agent_dir, loaded) = read_settings().context("reading settings")?;
    let chan = loaded.settings.get::<ChanSettings>();
    let row = chan
        .accounts
        .get(&run.account)
        .with_context(|| format!("no channel account \"{}\" in chan.accounts", run.account))?;
    let account = row.clone().into_account(&run.account)?;
    let channel = account.channel.as_str();
    if run.stdio && channel != "stdio" {
        bail!(
            "account \"{}\" is on channel \"{}\", not \"stdio\"",
            run.account,
            channel
        );
    }
    let make = ADAPTERS
        .iter()
        .find(|(name, _)| *name == channel)
        .map(|(_, make)| make)
        .with_context(|| format!("no adapter for channel \"{channel}\""))?;
    let chan_dir = agent_dir.join(&chan.dir);
    let config = chan_dir.join(format!("{channel}-{}.toml", run.account));
    let adapter = make(&account, &config, chan.telegram_http_timeout_secs)?;
    let store = Store::new(std::path::absolute(chan_dir).context("resolving the channel store dir")?)?;
    let paths = match run.dir {
        Some(dir) => DaemonPaths::new(dir),
        None => {
            let daemon = loaded.settings.get::<DaemonSettings>();
            DaemonPaths::resolve(&daemon.dir, &agent_dir)
                .context("resolving the daemon directory")?
        }
    };
    let cwd = match chan.cwd.as_str() {
        "" => agent_dir.clone(),
        cwd if std::path::Path::new(cwd).is_absolute() => PathBuf::from(cwd),
        cwd => agent_dir.join(cwd),
    };
    let client = RpcDaemon::connect(&paths.socket(), cwd)
        .await
        .context("connecting to the daemon")?;
    frank_chan_router::run(adapter.as_ref(), &account, &store, Box::new(client)).await
}
