//! The `/mcp`, `/accounts`, `/usage`, `/seats` and `/login` commands. Each runs the `text` function
//! of its `frank` subcommand, so the transcript shows the report the subcommand prints. The
//! `/login` picker lists the sign-in rows of `frank login` (`login::sign_in_rows`), as pi's `/login`
//! lists its providers (pi-mono 746d995, interactive-mode.ts:6002).

use std::path::{Path, PathBuf};

use anyhow::Error;
use frank_ai::oauth::login::Pasted;
use frank_tui_chat::chat::SelectItem;
use frank_fmt::text::fill;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::{JoinError, JoinHandle};

use super::add_provider_prompt::AddProvider;
use super::state::{ChatState, Pick, PickRow};
use frank_commands::{accounts, login, seats};
use frank_diagnostics::usage;
use frank_mcp_commands::mcp_list;
use frank_runtime::runtime::setup::Setup;

/// Which report a command starts.
pub enum Info {
    Mcp,
    Accounts,
    Usage,
    Seats,
    /// Signs in to the named provider.
    Login(String),
}

/// A finished report: the warnings the subcommand writes to stderr first, then the report exactly
/// as the subcommand prints it. A report that failed carries its error instead of a report.
pub struct Output {
    pub warnings: Vec<String>,
    pub report: String,
    pub error: Option<String>,
}

/// Runs `info` on a task, so the chat keeps drawing while it runs. A login sends its sign-in
/// URL through `urls` as the flow reaches it.
pub fn start(
    info: Info,
    trust_override: Option<bool>,
    session_dir: Option<PathBuf>,
    urls: UnboundedSender<String>,
    paste: Pasted,
) -> JoinHandle<Output> {
    match info {
        Info::Mcp => tokio::spawn(run_mcp(trust_override)),
        Info::Accounts => tokio::spawn(run_accounts(trust_override)),
        Info::Seats => tokio::task::spawn_blocking(move || run_seats(trust_override)),
        Info::Usage => {
            tokio::task::spawn_blocking(move || run_usage(session_dir.as_deref(), trust_override))
        }
        Info::Login(provider) => tokio::spawn(run_login(provider, trust_override, urls, paste)),
    }
}

/// Leaves a finished report in the transcript: its warnings, then its report, then its error. That
/// is the order the CLI writes them. A task that stopped shows as an error row.
pub fn finish(state: &mut ChatState, joined: Result<Output, JoinError>) {
    match joined {
        Ok(output) => {
            for warning in output.warnings {
                state.push_warning(warning);
            }
            if !output.report.is_empty() {
                state.push_row_notice(output.report.trim_end_matches('\n').to_owned());
            }
            if let Some(error) = output.error {
                state.push_error(error);
            }
        }
        Err(error) => {
            let text = fill(
                &state.texts().report_task_failed_reason,
                &[("error", &error.to_string())],
            );
            state.push_error(text);
        }
    }
}

/// Opens the `/login` picker over the sign-in `rows`, with `query` as its filter.
pub fn open_login_picker(
    state: &mut ChatState,
    query: &str,
    max_visible: usize,
    rows: &[login::Row],
) {
    let items = rows
        .iter()
        .map(|row| PickRow {
            item: SelectItem {
                hint: None,
                directory: false,
                value: row.id.clone(),
                label: row.label(),
                description: Some(row.description()),
            },
            search: format!("{} {}", row.label(), row.description()),
            default: false,
            current: false,
        })
        .collect();
    state.open_pick(
        Pick::Login,
        items,
        query.to_owned(),
        String::new(),
        max_visible,
    );
}

/// Starts what choosing a sign-in row runs. A sign-in flow is returned for the caller to start as a
/// report task; the key step and the custom steps open the `/add` flow in the composer; a
/// provider that needs no sign-in gets a notice; a failure is an error row.
pub fn choose_login(agent_dir: &Path, state: &mut ChatState, value: &str) -> Option<Info> {
    match login::choose(agent_dir, value) {
        Ok(login::Choice::Flow { provider, .. }) => return Some(Info::Login(provider)),
        Ok(login::Choice::Key { provider, base_url }) => {
            let steps = if base_url.is_some() {
                "key"
            } else {
                "endpoint, then key"
            };
            state.add_provider = Some(AddProvider::from_login(
                Some(&provider),
                base_url.as_deref(),
            ));
            state.push_notice(format!(
                "add-provider {provider}: {steps}; a key already stored for {provider} is replaced (key is not logged)"
            ));
        }
        Ok(login::Choice::Custom) => {
            state.add_provider = Some(AddProvider::from_login(None, None));
            state.push_notice(
                "add-provider: name, then endpoint, then key; a key already stored under that name is replaced (key is not logged)".to_owned(),
            );
        }
        Ok(login::Choice::NoSignIn { provider, base_url }) => state.push_notice(format!(
            "{provider} needs no sign-in; its base URL is {}",
            base_url.as_deref().unwrap_or("unset")
        )),
        Err(error) => state.push_error(format!("login failed: {error:#}")),
    }
    None
}

fn failed(label: &str, error: Error) -> String {
    format!("{label} failed: {error:#}")
}

fn plain(text: String) -> Output {
    Output {
        warnings: Vec::new(),
        report: text,
        error: None,
    }
}

/// The output of a report that failed: the warnings it wrote before the failure, then its error.
fn errored(warnings: Vec<String>, error: String) -> Output {
    Output {
        warnings,
        report: String::new(),
        error: Some(error),
    }
}

async fn run_mcp(trust_override: Option<bool>) -> Output {
    let setup = match Setup::load(trust_override) {
        Ok(setup) => setup,
        Err(error) => return errored(Vec::new(), failed("mcp list", error)),
    };
    let mut warnings = Vec::new();
    let plugins = match setup.plugin_mcp(&mut warnings) {
        Ok(plugins) => plugins,
        Err(error) => return errored(warnings, failed("mcp list", error)),
    };
    let spill_dir = setup.spill_dir();
    let list = mcp_list::ListSetup {
        agent_dir: &setup.agent_dir,
        cwd: &setup.cwd,
        trusted: setup.trusted,
        app: &setup.app,
        children: &setup.children,
        settings: &setup.loaded.settings,
        spill_dir: &spill_dir,
        plugins: &plugins,
    };
    match mcp_list::text(
        &list,
        false,
        mcp_list::PieceOwner::Chat,
        std::future::pending(),
    )
    .await
    {
        Ok(mcp_list::Listing::Report(report)) => {
            let output = Output {
                warnings,
                report: report.text().to_owned(),
                error: None,
            };
            report.close().await;
            output
        }
        Ok(mcp_list::Listing::Interrupted(code)) => errored(
            warnings,
            format!("mcp list failed: interrupted with status {code}"),
        ),
        Err(error) => errored(warnings, failed("mcp list", error)),
    }
}

async fn run_accounts(trust_override: Option<bool>) -> Output {
    let (warnings, text) = accounts::text(trust_override).await;
    match text {
        Ok(report) => Output {
            warnings,
            report,
            error: None,
        },
        Err(error) => errored(warnings, failed("accounts", error)),
    }
}

fn run_seats(trust_override: Option<bool>) -> Output {
    match seats::text(trust_override) {
        Ok(text) => plain(text),
        Err(error) => errored(Vec::new(), failed("seats", error)),
    }
}

fn run_usage(session_dir: Option<&Path>, trust_override: Option<bool>) -> Output {
    let (warnings, text) = usage::text::<frank_commands::table::CliTable>(&usage::Request::default(), session_dir, trust_override);
    match text {
        Ok(report) => Output {
            warnings,
            report,
            error: None,
        },
        Err(error) => errored(warnings, failed("usage", error)),
    }
}

async fn run_login(
    provider: String,
    trust_override: Option<bool>,
    urls: UnboundedSender<String>,
    mut pasted: Pasted,
) -> Output {
    let mut on_notice = |notice: &str| {
        let _ = urls.send(notice.to_owned());
    };
    let (warnings, text) =
        login::text(&provider, None, true, trust_override, &mut on_notice, &mut pasted).await;
    match text {
        Ok(report) => Output {
            warnings,
            report,
            error: None,
        },
        Err(error) => errored(warnings, failed("login", error)),
    }
}
