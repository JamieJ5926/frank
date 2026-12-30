// Source: cd5a1377ec8:crates/frank-cli/src/commands/mcp.rs

use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use frank_headless::signals::Signals;
use frank_mcp_commands::mcp_list::ListSetup;
use frank_mcp_commands::mcp_login::LoginSetup;
use frank_runtime::runtime::SessionFlags;
use frank_runtime::runtime::setup::{Setup, print_warnings};
use frank_settings::chat::ChatSettings;
use frank_settings::panel::LoginSettings;

use super::{exit_code, lane_guarded};
use crate::mcp_args::McpCmd;

pub(crate) async fn run(
    cmd: &McpCmd,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
) -> ExitCode {
    match cmd {
        McpCmd::List { json } => match list(*json, trust_override).await {
            Ok(code) => code,
            Err(error) => exit_code(Err::<(), _>(error)),
        },
        McpCmd::Add { name, definition } => guarded(|| {
            exit_code(frank_admin::mcp_manage::add(
                trust_override,
                name,
                definition,
            ))
        }),
        McpCmd::Remove { name } => {
            guarded(|| exit_code(frank_admin::mcp_manage::remove(trust_override, name)))
        }
        McpCmd::Login { name, no_browser } => match lane_refusal() {
            Some(refused) => refused,
            None => exit_code(login(name, !no_browser, trust_override).await),
        },
        McpCmd::Logout { name } => {
            guarded(|| exit_code(logout(name, trust_override)))
        }
        McpCmd::Import { from } => guarded(|| {
            exit_code(frank_admin::mcp_import::run(
                from.as_deref(),
                trust_override,
            ))
        }),
        McpCmd::Serve => exit_code(
            Box::pin(frank_stdio::mcp_serve::run(
                trust_override,
                flags,
                &crate::stdio_seams::CliPromptDaemon,
            ))
            .await,
        ),
    }
}

/// Lists the configured servers. The handlers go in before the settings load, so a stop signal
/// during the load is caught.
async fn list(json: bool, trust_override: Option<bool>) -> Result<ExitCode> {
    let mut signals = Signals::new(|_| {})?;
    let setup = Setup::load(trust_override)?;
    let argv_max_chars = setup
        .loaded
        .settings
        .get::<ChatSettings>()
        .exit_sender_argv_max_chars;
    let interrupt = async {
        let shutdown = signals.recv(argv_max_chars).await;
        u8::try_from(shutdown.exit_code).expect("a signal exit code fits in u8")
    };
    let spill_dir = setup.spill_dir();
    let mut warnings = Vec::new();
    let plugins = setup.plugin_mcp(&mut warnings)?;
    print_warnings(&warnings);
    let list_setup = ListSetup {
        agent_dir: &setup.agent_dir,
        cwd: &setup.cwd,
        trusted: setup.trusted,
        app: &setup.app,
        children: &setup.children,
        settings: &setup.loaded.settings,
        spill_dir: &spill_dir,
        plugins: &plugins,
    };
    frank_mcp_commands::mcp_list::run(&list_setup, json, interrupt, &print_warnings).await
}

/// Signs one server in. The caller has already run the lane refusal.
async fn login(name: &str, open_browser: bool, trust_override: Option<bool>) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let project_config = setup.project_config();
    let callback_connection = Duration::from_secs(
        setup
            .global_only
            .settings
            .get::<LoginSettings>()
            .callback_connection_secs,
    );
    let mut warnings = Vec::new();
    let plugins = setup.plugin_mcp(&mut warnings)?;
    print_warnings(&warnings);
    let login_setup = LoginSetup {
        agent_dir: &setup.agent_dir,
        project_config: project_config.as_deref(),
        mcp: &setup.app.mcp,
        callback_connection,
        plugins: &plugins,
    };
    frank_mcp_commands::mcp_login::run(
        name,
        open_browser,
        &login_setup,
        &crate::stdio_seams::CliSignInPage,
    )
    .await
}

fn logout(name: &str, trust_override: Option<bool>) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    frank_mcp_commands::mcp_login::logout(name, &setup.agent_dir)
}

/// Refuses `mcp login` from a lane tool process before its await. The check is built the way
/// `commands::lane_guarded` builds it.
fn lane_refusal() -> Option<ExitCode> {
    let app = match frank_config::app::load(|_| Ok(())) {
        Ok(app) => app,
        Err(error) => return Some(exit_code(Err::<(), _>(error))),
    };
    frank_config::app::refuse_lane_live_write(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV, &app)
        .err()
        .map(|error| exit_code(Err(error)))
}

/// Runs a write behind the lane guard, which reads the app document it refuses on.
fn guarded(write: impl FnOnce() -> ExitCode) -> ExitCode {
    match frank_config::app::load(|_| Ok(())) {
        Ok(app) => lane_guarded(&app, write),
        Err(error) => exit_code(Err::<(), _>(error)),
    }
}
