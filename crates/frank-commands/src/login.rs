//! Source: earlier Frank cd5a1377ec8: crates/frank-modes/src/login.rs
//! `frank login [provider]`: signs a provider in by its auth kind. An `oauth` or `device` provider runs
//! its flow and stores the login under `<agent_dir>/oauth`, with the account row in `accounts.toml`; an
//! `apiKey` provider takes its key through the one add owner (`accounts::add`) with the catalog row's
//! base URL; a `none` provider needs no sign-in. The rows are the `[[providers]]` catalog rows in order,
//! then the custom provider row. With no provider, `frank login` lists the rows, as the chat's picker does.

use std::io::IsTerminal;
use std::path::Path;
use std::process::Command;

use anyhow::{Result, bail};
use frank_ai::accounts::{AccountCredential, AccountRow};
use frank_ai::catalog::{self, AuthKind, CredentialFormat};
use frank_ai::oauth::config::{LoginConfig, LoginFlow};
use frank_ai::oauth::login::{Pasted, Prompt, device_login, login};
use frank_ai::oauth::xai::DevicePrompt;
use frank_archive::accounts::{
    account_names, auth_dir, load as load_accounts, shown_account, upsert_account,
};
use frank_config::model_verbs;
use frank_runtime::runtime::setup::Setup;
use frank_settings::panel::{LoginSettings, XaiLoginSettings};
use frank_tui::table::{self, Align};

use crate::accounts;

/// The value of the custom provider row. Provider ids are slugs with no spaces, so no catalog row takes
/// it. An empty value would not do: the select list draws an empty-valued row as a header the cursor
/// skips.
pub const CUSTOM: &str = "custom provider";

/// One row of the sign-in list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The provider id the row signs in to, or `CUSTOM`.
    pub id: String,
    /// How the provider authenticates. `None` for the custom row.
    pub auth: Option<AuthKind>,
    /// The catalog's base URL, when it names one.
    pub base_url: Option<String>,
    /// The account rows for this provider as `frank provider list` shows them: `name (label)` or the label.
    pub accounts: Vec<String>,
    /// Whether `frank provider add` made this provider, so no shipped row names it.
    pub added: bool,
}

impl Row {
    /// The text the row shows first: the provider id (`(added)` after a provider `frank provider add`
    /// made), or `CUSTOM` for the custom row.
    pub fn label(&self) -> String {
        if self.auth.is_none() {
            CUSTOM.to_owned()
        } else {
            accounts::row_label(&self.id, self.added)
        }
    }

    /// How the provider signs in, in plain words.
    pub fn sign_in(&self) -> &'static str {
        match self.auth {
            None => "name, base address and key",
            Some(AuthKind::ApiKey) => "API key",
            Some(AuthKind::OAuth) => "OAuth login",
            Some(AuthKind::Device) => "device code login",
            Some(AuthKind::None) => "no key needed",
        }
    }

    /// The row's description: how it signs in, its base URL, and whether an account row exists.
    pub fn description(&self) -> String {
        let Some(auth) = self.auth else {
            return self.sign_in().to_owned();
        };
        let url = self
            .base_url
            .as_deref()
            .unwrap_or("no base URL in the catalog");
        let status = if !self.accounts.is_empty() {
            format!("signed in ({})", self.accounts.join(", "))
        } else if auth == AuthKind::None {
            "no sign-in needed".to_owned()
        } else {
            "not signed in".to_owned()
        };
        format!("{} · {url} · {status}", self.sign_in())
    }
}

/// The sign-in rows: one per provider in `entries` in order, then the custom row. A row's accounts are
/// the account rows that name its provider, matched as `frank provider list` matches them.
pub fn rows(
    entries: &[accounts::ProviderEntry],
    account_rows: &[AccountRow],
    names: &std::collections::BTreeMap<String, String>,
) -> Vec<Row> {
    let mut rows: Vec<Row> = entries
        .iter()
        .map(|entry| Row {
            id: entry.row.id.clone(),
            auth: Some(entry.row.auth),
            base_url: entry.row.base_url.clone(),
            accounts: accounts::account_labels(account_rows, &entry.row)
                .iter()
                .map(|label| shown_account(names, label))
                .collect(),
            added: entry.added,
        })
        .collect();
    rows.push(Row {
        id: CUSTOM.to_owned(),
        auth: None,
        base_url: None,
        accounts: Vec::new(),
        added: false,
    });
    rows
}

/// The sign-in rows for the loaded setup and its `accounts.toml`, with a warning for each provider
/// descriptor that does not load.
pub fn sign_in_rows(trust_override: Option<bool>) -> Result<(Vec<Row>, Vec<String>)> {
    let setup = Setup::load(trust_override)?;
    let auth = auth_dir(setup.global_only.settings.auth_dir.as_deref());
    let file = load_accounts(&setup.agent_dir, auth)?.file;
    let names = account_names(&setup.agent_dir);
    let (entries, warnings) = accounts::provider_entries(&setup.agent_dir, &accounts::home_dir()?)?;
    Ok((rows(&entries, &file.accounts, &names), warnings))
}

/// `frank login` with no provider: the sign-in rows as a table, the rows the chat's picker shows.
pub fn list(trust_override: Option<bool>) -> Result<String> {
    let (sign_in, warnings) = sign_in_rows(trust_override)?;
    for warning in warnings {
        eprintln!("frank: {warning}");
    }
    let mut table = vec![
        ["provider", "sign in", "base url", "account"]
            .map(str::to_owned)
            .to_vec(),
    ];
    for row in sign_in {
        let (base_url, account) = match row.auth {
            Some(_) => (
                row.base_url.clone().unwrap_or_else(|| "unset".to_owned()),
                if row.accounts.is_empty() {
                    "none".to_owned()
                } else {
                    row.accounts.join(",")
                },
            ),
            None => ("-".to_owned(), "-".to_owned()),
        };
        table.push(vec![
            row.label(),
            row.sign_in().to_owned(),
            base_url,
            account,
        ]);
    }
    Ok(table::lines(&table, &[Align::Left; 4]).join("\n") + "\n")
}

/// What choosing a row starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// The custom provider row: its name, base address and key.
    Custom,
    /// An `oauth` or `device` provider: its sign-in flow. `takes_key` is set when the row names a key
    /// page, so the same provider also takes a key, with the base URL the catalog names, if any.
    Flow {
        provider: String,
        base_url: Option<String>,
        takes_key: bool,
    },
    /// An `apiKey` provider: its key, with the base URL the catalog names, if any.
    Key {
        provider: String,
        base_url: Option<String>,
    },
    /// A `none` provider: nothing to sign in to.
    NoSignIn {
        provider: String,
        base_url: Option<String>,
    },
}

/// What choosing the row `value` starts. A value no provider row names is an error that lists the
/// known ids.
pub fn choose(agent_dir: &Path, value: &str) -> Result<Choice> {
    if value == CUSTOM {
        return Ok(Choice::Custom);
    }
    // A descriptor that does not load is no provider here; `frank login` with no id lists its warning.
    let (entries, _warnings) = accounts::provider_entries(agent_dir, &accounts::home_dir()?)?;
    let Some(entry) = entries.iter().find(|entry| entry.row.id == value) else {
        let known: Vec<&str> = entries.iter().map(|entry| entry.row.id.as_str()).collect();
        bail!(
            "unknown provider '{value}': no provider row names it; known providers: {}",
            known.join(", ")
        );
    };
    let provider = entry.row.id.clone();
    let base_url = entry.row.base_url.clone();
    Ok(match entry.row.auth {
        AuthKind::OAuth | AuthKind::Device => Choice::Flow {
            provider,
            base_url,
            takes_key: entry.row.key_page.is_some(),
        },
        AuthKind::ApiKey => Choice::Key { provider, base_url },
        AuthKind::None => Choice::NoSignIn { provider, base_url },
    })
}

/// The one line that says what else `provider` needs before a route reaches it, read after its key is
/// stored. The provider must be on (`frank provider on`), and a model row must draw on its account: the
/// shipped rows read their own credential command, so a stored key reaches a route only through a row
/// whose `accounts` names the label.
pub fn next_step(provider: &str, trust_override: Option<bool>) -> Result<String> {
    next_step_for(provider, None, None, trust_override)
}

/// [`next_step`] for the account `label`, or for the provider's default account when it is `None`.
/// `base_url` is the base URL the login was given; the suggested `models add` command carries it when
/// it differs from the provider row's endpoint or that row names none.
fn next_step_for(
    provider: &str,
    label: Option<&str>,
    base_url: Option<&str>,
    trust_override: Option<bool>,
) -> Result<String> {
    let setup = Setup::load(trust_override)?;
    let account = account_of(&setup.agent_dir, provider, label)?;
    let mut missing = Vec::new();
    if accounts::preset(&setup, provider) == "disabled" {
        missing.push(format!("switch it on with `frank provider on {provider}`"));
    }
    let models = catalog::load_merged(&setup.agent_dir)?;
    if !models
        .iter()
        .any(|row| row.model.provider == provider && row.accounts.contains(&account))
    {
        let (entries, _) = accounts::provider_entries(&setup.agent_dir, &accounts::home_dir()?)?;
        let provider_row = entries.into_iter().map(|entry| entry.row).find(|row| row.id == provider);
        let api = provider_row
            .as_ref()
            .and_then(|row| row.api.clone())
            .unwrap_or_else(|| "openai-completions".to_owned());
        let base_flag = match (
            provider_row.as_ref().and_then(|row| row.base_url.as_deref()),
            base_url,
        ) {
            (known, Some(url)) if known != Some(url) => {
                let quoted = url.replace('\'', "'\\''");
                format!(" --base-url '{quoted}'")
            }
            _ => String::new(),
        };
        let flags = format!("--provider {provider} --api {api}{base_flag}");
        missing.push(match provider_row.and_then(|row| row.default_model) {
            Some(default_id) if !models.iter().any(|row| {
                row.model.provider == provider && row.model.id == default_id
            }) => {
                format!("add a model row with `frank config models add {default_id} {flags}`")
            }
            _ => format!("add a model row with `frank config models add <model-id> {flags}`"),
        });
    }
    Ok(if missing.is_empty() {
        format!("{provider} is on and a model row draws on account {account}")
    } else {
        format!("still needed for {provider}: {}", missing.join("; "))
    })
}

/// The account a key of `provider` is stored under: `label`, or the provider's default account.
fn account_of(agent_dir: &Path, provider: &str, label: Option<&str>) -> Result<String> {
    if let Some(label) = label {
        return Ok(label.to_owned());
    }
    Ok(catalog::providers(agent_dir)?
        .iter()
        .find(|row| row.id == provider)
        .map_or_else(|| provider.to_owned(), |row| row.account_label().to_owned()))
}

/// The model id a provider's catalog row names as its default, when it names one.
fn default_model(agent_dir: &Path, provider: &str) -> Result<Option<String>> {
    Ok(catalog::providers(agent_dir)?
        .into_iter()
        .find(|row| row.id == provider)
        .and_then(|row| row.default_model))
}

/// Makes a model row draw on the account a login just stored, so the key reaches a route. Nothing is
/// written when the default already draws on the account, when the provider names no default model, or when
/// no row exists for that model. Check the merged overlay before publishing: a gateway's
/// credentialCommand can override the account list.
fn ensure_model_row(setup: &Setup, provider: &str, label: Option<&str>) -> Result<()> {
    let agent_dir = &setup.agent_dir;
    let path = agent_dir.join(catalog::USER_MODELS_FILE);
    let _lock = model_verbs::lock(&path).map_err(anyhow::Error::msg)?;
    let old = model_verbs::read(&path).map_err(anyhow::Error::msg)?;
    let account = account_of(agent_dir, provider, label)?;
    let rows = catalog::rows_with_models(agent_dir, Some(&old))?;
    let Some(default_id) = default_model(agent_dir, provider)? else {
        return Ok(());
    };
    let Some(default) = rows
        .iter()
        .find(|row| row.model.provider == provider && row.model.id == default_id)
    else {
        return Ok(());
    };
    // A fetched non-default row does not fix the route chat will start on.
    if default.accounts.contains(&account) {
        return Ok(());
    }
    // On first labelled login the shipped account placeholder need not exist. Keep
    // real accounts and their order, but don't leave an unresolvable first step.
    let auth = auth_dir(setup.global_only.settings.auth_dir.as_deref());
    let file = load_accounts(agent_dir, auth)?.file;
    let placeholder = account_of(agent_dir, provider, None)?;
    let mut draws = default.accounts.clone();
    if !file.accounts.iter().any(|row| row.label == placeholder) {
        draws.retain(|name| name != &placeholder);
    }
    draws.push(account.clone());
    let labels = toml::Value::Array(draws.into_iter().map(toml::Value::String).collect());
    let fields = [("accounts".to_owned(), labels)];
    let edited = model_verbs::set(&old, &path, provider, &default_id, &fields)
        .map_err(anyhow::Error::msg)?;
    let candidate = crate::model_verbs::candidate(setup, &edited.text)?;
    let Some(bound) = candidate.iter().find(|row| {
        row.model.provider == provider && row.model.id == default_id && row.accounts.contains(&account)
    }) else {
        // Preserve the gateway and its credentials. The next step suggests a separate row.
        return Ok(());
    };
    let step = frank_ai::accounts::route_step(
        bound,
        &file,
        &frank_archive::accounts::file_path(agent_dir)?,
        frank_types::now_ms(),
    )?;
    if step.is_none() {
        return Ok(());
    }
    frank_config::app::refuse_lane_live_write(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV, &setup.app)?;
    model_verbs::publish(&path, &old, &edited.text).map_err(anyhow::Error::msg)?;
    Ok(())
}

/// Prints the result line of a stored key, makes a model row draw on its account, then prints the next
/// step.
fn report_key(
    setup: &Setup,
    provider: &str,
    label: Option<&str>,
    base_url: Option<&str>,
    line: &str,
    trust_override: Option<bool>,
) -> Result<()> {
    println!("{line}");
    ensure_model_row(setup, provider, label)?;
    println!("{}", next_step_for(provider, label, base_url, trust_override)?);
    Ok(())
}

/// `frank login <id>` for an `apiKey` provider: stores `key` through the one add owner, with the
/// catalog row's base URL unless `base_url` names another, then prints the result line and the next
/// step. A `label` stores it as a further key under that account; without one it replaces the key of
/// the provider's default account.
pub fn add_key(
    provider: &str,
    label: Option<&str>,
    base_url: Option<&str>,
    key: &str,
    trust_override: Option<bool>,
    fetch: bool,
) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let line = match label {
        Some(label) => accounts::add_labelled(&setup, provider, label, base_url, key, fetch)?,
        None => accounts::add(
            &setup,
            provider,
            base_url,
            key,
            accounts::OnExisting::Replace,
            fetch,
        )?,
    };
    report_key(&setup, provider, label, base_url, &line, trust_override)
}

/// `frank login <id> --key-env VAR` for an `apiKey` provider: [`accounts::add_env`] reads `key` from
/// the variable `var`, then prints the result line and the next step. Nothing reaches the OS key store.
pub fn add_env_key(
    provider: &str,
    label: Option<&str>,
    base_url: Option<&str>,
    var: &str,
    key: &str,
    trust_override: Option<bool>,
    fetch: bool,
) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let line = accounts::add_env(&setup, provider, label, base_url, var, key, fetch)?;
    report_key(&setup, provider, label, base_url, &line, trust_override)
}

/// The two lines `frank login` prints when it has the sign-in URL.
pub fn url_notice(url: &str) -> String {
    format!("Open this URL to sign in:\n{url}")
}

/// The three lines `frank login xai` prints when the device flow hands out its code: the URL to
/// open, then the code to enter there.
pub fn device_notice(prompt: &DevicePrompt) -> String {
    format!(
        "Open this URL to sign in:\n{}\nEnter this code: {}\n",
        prompt.url, prompt.user_code
    )
}

/// Runs one login for `provider`. The sign-in URL is always printed, and opened in a browser when
/// `open_browser` is set. The device flow has nothing to open, so it prints its URL and code and
/// leaves the browser alone.
pub async fn run(
    provider: &str,
    label: Option<&str>,
    open_browser: bool,
    trust_override: Option<bool>,
) -> Result<()> {
    let mut printer = |notice: &str| println!("{notice}");
    let mut pasted = typed_lines();
    let (warnings, text) = text(
        provider,
        label,
        open_browser,
        trust_override,
        &mut printer,
        &mut pasted,
    )
    .await;
    for warning in &warnings {
        eprintln!("{warning}");
    }
    print!("{}", text?);
    Ok(())
}

/// The lines a person types on the terminal, read on a thread so a browser login can end on a pasted
/// address. Stdin that is not a terminal gives no lines, and the channel is closed at once.
fn typed_lines() -> Pasted {
    let (sender, lines) = tokio::sync::mpsc::unbounded_channel();
    if std::io::stdin().is_terminal() {
        std::thread::spawn(move || {
            for line in std::io::stdin().lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
    }
    lines
}

/// The line that tells a person what to paste when a browser sign-in cannot reach this computer.
pub const PASTE_HINT: &str = "After you sign in, the browser shows a page that cannot load: copy its whole address and paste it here.";

/// The `frank login` result line once the login is stored, and the warnings the command writes to
/// stderr. `on_notice` receives the finished text the flow prints while it waits, so the caller
/// decides where it is shown and does not wrap it again. `paste` receives the lines a person types
/// while the browser sign-in waits. The browser opens the URL when `open_browser` is set. A login that
/// fails still returns the warnings produced before the failure.
pub async fn text(
    provider: &str,
    label: Option<&str>,
    open_browser: bool,
    trust_override: Option<bool>,
    on_notice: &mut (dyn FnMut(&str) + Send),
    paste: &mut Pasted,
) -> (Vec<String>, Result<String>) {
    let setup = match Setup::load(trust_override) {
        Ok(setup) => setup,
        Err(error) => return (Vec::new(), Err(error)),
    };
    let settings = setup.global_only.settings.get::<LoginSettings>();
    // The provider's name is free when `accounts.toml` holds no account of the provider under any label.
    let loaded = match load_accounts(
        &setup.agent_dir,
        auth_dir(setup.global_only.settings.auth_dir.as_deref()),
    ) {
        Ok(loaded) => loaded,
        Err(error) => return (Vec::new(), Err(error)),
    };
    let name_free = !loaded
        .file
        .accounts
        .iter()
        .any(|account| account.provider == provider);
    let mut warnings = Vec::new();
    let outcome = match provider {
        "anthropic" => {
            let config = browser_config(settings);
            browser(
                &setup.agent_dir,
                &config,
                provider,
                label,
                name_free,
                open_browser,
                on_notice,
                paste,
                &mut warnings,
            )
            .await
        }
        "chatgpt" => {
            let config = chatgpt_config(settings);
            browser(
                &setup.agent_dir,
                &config,
                provider,
                label,
                name_free,
                open_browser,
                on_notice,
                paste,
                &mut warnings,
            )
            .await
        }
        "xai" => {
            let config = device_config(&settings.xai);
            device_login(
                &setup.agent_dir,
                &config,
                provider,
                label,
                name_free,
                &mut |prompt: &DevicePrompt| on_notice(&device_notice(prompt)),
            )
            .await
        }
        other => {
            let error = anyhow::anyhow!("frank login has no sign-in for the provider {other:?}");
            return (Vec::new(), Err(error));
        }
    };
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => return (warnings, Err(error)),
    };

    let label = outcome.login.label.as_str();
    let oauth_file = match outcome.store_path.file_name() {
        Some(file) => file.to_string_lossy().into_owned(),
        None => {
            let error = anyhow::anyhow!("the login store path has no file name");
            return (warnings, Err(error));
        }
    };
    let accounts = match upsert_account(&setup.agent_dir, label, provider, &oauth_file) {
        Ok(path) => path,
        Err(error) => return (warnings, Err(error)),
    };
    let mut report = format!(
        "frank: logged in {provider} as {label}; store {} (mode 0600); accounts {}\n",
        outcome.store_path.display(),
        accounts.display()
    );
    // The saved keys a row ranks a login ahead of: only these rows use the new login.
    let ranked: Vec<String> = match catalog::load_merged(&setup.agent_dir) {
        Ok(rows) => rows
            .iter()
            .filter(|row| {
                row.model.provider == provider
                    && row.credential_format == CredentialFormat::ClaudeCodeOauth
                    && !row.credential_command.is_empty()
            })
            .flat_map(|row| row.accounts.iter().cloned())
            .collect(),
        Err(error) => return (warnings, Err(error)),
    };
    let saved_key = loaded.file.accounts.iter().find(|account| {
        account.provider == provider
            && ranked.contains(&account.label)
            && matches!(
                account.credential,
                AccountCredential::Stored { .. }
                    | AccountCredential::Command {
                        format: CredentialFormat::Key,
                        ..
                    }
            )
    });
    if let Some(key) = saved_key {
        report.push_str(&format!(
            "frank: {provider} models now use this login; a print or json run with --account {} uses the saved key instead (the interactive chat ignores --account).\n",
            key.label
        ));
    }
    (warnings, Ok(report))
}

/// Runs a browser login for `provider`. The address and the paste hint go to `on_notice`, the address
/// is opened when `open_browser` is set, and a refused paste is shown and the wait goes on.
#[allow(clippy::too_many_arguments)]
async fn browser(
    agent_dir: &Path,
    config: &LoginConfig,
    provider: &str,
    label: Option<&str>,
    name_free: bool,
    open_browser: bool,
    on_notice: &mut (dyn FnMut(&str) + Send),
    paste: &mut Pasted,
    warnings: &mut Vec<String>,
) -> Result<frank_ai::oauth::login::Outcome> {
    login(
        agent_dir,
        config,
        provider,
        label,
        name_free,
        &mut |prompt: Prompt<'_>| match prompt {
            Prompt::Url(url) => {
                on_notice(&url_notice(url));
                on_notice(PASTE_HINT);
                if open_browser {
                    warnings.extend(open_in_browser(url));
                }
            }
            Prompt::Refused(message) => on_notice(message),
        },
        paste,
    )
    .await
}

fn browser_config(settings: &LoginSettings) -> LoginConfig {
    let anthropic = &settings.anthropic;
    LoginConfig {
        provider: "anthropic".to_owned(),
        token_url: anthropic.token_url.clone(),
        client_id: anthropic.client_id.clone(),
        scope: anthropic.scope.clone(),
        refresh_skew_secs: anthropic.refresh_skew_secs,
        extra_query: vec![],
        flow: LoginFlow::Browser {
            authorize_url: anthropic.authorize_url.clone(),
            callback_port: anthropic.callback_port,
            callback_path: "/callback".to_owned(),
            callback_timeout_secs: settings.callback_timeout_secs,
            callback_connection_secs: settings.callback_connection_secs,
        },
    }
}

fn chatgpt_config(settings: &LoginSettings) -> LoginConfig {
    let chatgpt = &settings.chatgpt;
    LoginConfig {
        provider: "chatgpt".to_owned(),
        token_url: chatgpt.token_url.clone(),
        client_id: chatgpt.client_id.clone(),
        scope: chatgpt.scope.clone(),
        refresh_skew_secs: chatgpt.refresh_skew_secs,
        extra_query: vec![
            ("id_token_add_organizations".to_owned(), "true".to_owned()),
            ("codex_cli_simplified_flow".to_owned(), "true".to_owned()),
            ("originator".to_owned(), "codex_cli_rs".to_owned()),
        ],
        flow: LoginFlow::Browser {
            authorize_url: chatgpt.authorize_url.clone(),
            callback_port: chatgpt.callback_port,
            callback_path: "/auth/callback".to_owned(),
            callback_timeout_secs: settings.callback_timeout_secs,
            callback_connection_secs: settings.callback_connection_secs,
        },
    }
}

fn device_config(settings: &XaiLoginSettings) -> LoginConfig {
    LoginConfig {
        provider: "xai".to_owned(),
        token_url: settings.token_url.clone(),
        client_id: settings.client_id.clone(),
        scope: settings.scope.clone(),
        refresh_skew_secs: settings.refresh_skew_secs,
        extra_query: vec![],
        flow: LoginFlow::Device {
            poll_interval_secs: settings.poll_interval_secs,
            device_timeout_secs: settings.device_timeout_secs,
        },
    }
}

/// Opens `url` with the platform's opener. A failure is returned as the warning to print, because
/// the URL is already printed and the login can still be completed by hand.
pub fn open_in_browser(url: &str) -> Option<String> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    match Command::new(program).arg(url).status() {
        Ok(status) if status.success() => None,
        Ok(status) => Some(format!(
            "frank: {program} could not open the sign-in page: {status}"
        )),
        Err(error) => Some(format!("frank: running {program}: {error}")),
    }
}

