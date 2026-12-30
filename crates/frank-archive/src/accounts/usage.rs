//! Polls the usage endpoint of each Anthropic, xAI and ChatGPT OAuth account and of each OpenCode Go key
//! account, and records its subscription windows in the metrics index. The endpoint read and its parse are `frank_ai::oauth::usage`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex, PoisonError};

use anyhow::{Result, bail};
use frank_ai::accounts::{AccountCredential, AccountRow};
use frank_ai::catalog::CredentialFormat;
use frank_ai::oauth::refresh::fresh_login;
use frank_ai::oauth::usage::{
    fetch_chatgpt_usage, fetch_claude_usage, fetch_opencode_usage, fetch_xai_usage,
};
use frank_ai::retry::ProviderError;
use frank_types::{FailureCode, QuotaWindow};
use rusqlite::Connection;

use crate::accounts;
use crate::metrics::quota;
use frank_settings::Settings;

/// The xAI billing URLs and token-auth value a poll reads with, re-exported so the daemon names
/// them without a dependency on `frank-ai`.
pub use frank_ai::oauth::usage::XaiEndpoints;

/// The refresh token each account's login held when the endpoint refused it, by account label. A
/// poll skips an account whose stored login still holds that token, so a dead login is not sent to
/// the endpoint on every poll. A new login, or a refresh that succeeds, stores another token and so
/// clears the mark. Held in memory: a daemon restart sends each refused refresh once more.
static REFUSED: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The label the Usage tab prints for a poller window id. `five_hour` is `5h` and `seven_day` is
/// `weekly`. Any other id is printed as stored.
pub fn window_label(window_id: &str) -> &str {
    match window_id {
        "five_hour" => "5h",
        "seven_day" => "weekly",
        other => other,
    }
}

/// What one poll read: each account that polled with its windows, and a warning for each that
/// failed.
pub struct Polled {
    pub readings: Vec<(String, Vec<QuotaWindow>)>,
    pub warnings: Vec<String>,
}

/// Whether the usage poll reads accounts of this provider.
pub fn polls(provider: &str) -> bool {
    matches!(provider, "anthropic" | "xai" | "chatgpt" | "opencode")
}

/// Whether the usage poll reads this account: its provider is polled, and its credential is an OAuth
/// login, a Claude subscription login or, for `opencode`, an OpenCode Go key.
pub fn polls_account(account: &AccountRow) -> bool {
    polls(&account.provider)
        && match &account.credential {
            AccountCredential::Oauth { .. } => true,
            AccountCredential::Command {
                format: CredentialFormat::ClaudeCodeOauth,
                ..
            } => true,
            AccountCredential::Command {
                format: CredentialFormat::Key,
                ..
            } => account.provider == "opencode",
            AccountCredential::LoginFile { .. }
            | AccountCredential::Stored { .. }
            | AccountCredential::Env { .. } => false,
        }
}

/// Polls every Anthropic, xAI, ChatGPT and OpenCode Go account once and records each window it reports. An
/// account with an OAuth login, a Claude subscription `credentialCommand` or an OpenCode Go key is read; any
/// other account is a warning naming why it was skipped. A failed account is a warning, and the others still poll.
/// `switches` is the global layer with the active
/// profile laid over it and the preset expansion applied, so a profile's `enabledProviders` decides
/// which providers are skipped.
#[allow(clippy::too_many_arguments)]
pub async fn poll_once(
    conn: &Connection,
    agent_dir: &Path,
    switches: &Settings,
    base_url: &str,
    chatgpt_url: &str,
    beta: &str,
    xai: &XaiEndpoints<'_>,
    opencode_url: &str,
) -> Result<Polled> {
    let loaded = accounts::load(agent_dir, accounts::auth_dir(switches.auth_dir.as_deref()))?;
    let now = chrono::Utc::now().timestamp_millis();
    let mut polled = Polled {
        readings: Vec::new(),
        warnings: Vec::new(),
    };
    for account in &loaded.file.accounts {
        if !polls(&account.provider) {
            polled.warnings.push(skip_warning(&account.label, "its provider is not polled for usage"));
            continue;
        }
        if account.is_disabled_at(u64::try_from(now).unwrap_or(0)) {
            polled.warnings.push(skip_warning(&account.label, "the account is disabled"));
            continue;
        }
        if switches.disabled_providers.contains(&account.provider) {
            polled.warnings.push(skip_warning(&account.label, "its provider is disabled in the settings"));
            continue;
        }
        if !polls_account(account) {
            polled.warnings.push(skip_warning(
                &account.label,
                "its credential is not an OAuth login, a Claude subscription login or an OpenCode Go key",
            ));
            continue;
        }
        let outcome = match &account.credential {
            AccountCredential::Oauth { store } => {
                poll_account(
                    conn,
                    account,
                    store,
                    base_url,
                    chatgpt_url,
                    beta,
                    xai,
                    opencode_url,
                    now,
                )
                .await
            }
            _ => {
                poll_command_account(
                    conn,
                    account,
                    base_url,
                    chatgpt_url,
                    beta,
                    xai,
                    opencode_url,
                    now,
                )
                .await
            }
        };
        match outcome {
            Ok((Some(windows), warning)) => {
                if let Some(warning) = warning {
                    polled.warnings.push(warning);
                }
                polled.readings.push((account.label.clone(), windows))
            }
            // An OpenCode 403 carries its warning. With none, the account holds a login the endpoint refused
            // in an earlier poll.
            Ok((None, warning)) => polled.warnings.push(warning.unwrap_or_else(|| {
                skip_warning(&account.label, "its login was refused; run `frank login` again")
            })),
            Err(error) => polled.warnings.push(format!(
                "frank: warning: usage poll for account '{}' failed: {error:#}",
                account.label
            )),
        }
    }
    Ok(polled)
}

/// Polls one account. Returns the windows and the warning the poll's write produced. `None` when the
/// stored login is one the endpoint refused in an earlier poll. A refusal of this poll's refresh is
/// recorded, so the next poll skips the account, and is returned as the warning this poll reports.
#[allow(clippy::too_many_arguments)]
async fn poll_account(
    conn: &Connection,
    account: &AccountRow,
    store: &Path,
    base_url: &str,
    chatgpt_url: &str,
    beta: &str,
    xai: &XaiEndpoints<'_>,
    opencode_url: &str,
    now_ms: i64,
) -> Result<(Option<Vec<QuotaWindow>>, Option<String>)> {
    let sent = frank_ai::oauth::store::read(store)?
        .refresh_token
        .unwrap_or_default();
    if refused_token(&account.label).as_deref() == Some(sent.as_str()) {
        return Ok((None, None));
    }
    let login = match fresh_login(store).await {
        Ok(login) => login,
        Err(error) => {
            let refused = error
                .downcast_ref::<ProviderError>()
                .is_some_and(|failure| failure.code == FailureCode::CredentialRefused);
            if refused {
                REFUSED
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(account.label.clone(), sent);
            }
            return Err(error);
        }
    };
    REFUSED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&account.label);
    read_windows(
        conn,
        account,
        &login.access_token,
        login.account_id.as_deref(),
        base_url,
        chatgpt_url,
        beta,
        xai,
        opencode_url,
        now_ms,
    )
    .await
}

/// Polls one account whose credential command prints a Claude subscription login or an OpenCode Go key.
/// The command's access token is read with `account_key`, and the windows are read and recorded as
/// `poll_account` does. A refused or expired login is an error, which the caller reports as a warning.
#[allow(clippy::too_many_arguments)]
async fn poll_command_account(
    conn: &Connection,
    account: &AccountRow,
    base_url: &str,
    chatgpt_url: &str,
    beta: &str,
    xai: &XaiEndpoints<'_>,
    opencode_url: &str,
    now_ms: i64,
) -> Result<(Option<Vec<QuotaWindow>>, Option<String>)> {
    let access_token = frank_ai::credentials::account_key(&account.provider, account).await?;
    read_windows(
        conn,
        account,
        &access_token,
        None,
        base_url,
        chatgpt_url,
        beta,
        xai,
        opencode_url,
        now_ms,
    )
    .await
}

/// Reads the account's windows from its provider's usage endpoint with `access_token`, and records
/// them. `account_id` is the login's ChatGPT account id, which the ChatGPT read requires. Returns the
/// windows and the warning the write produced.
#[allow(clippy::too_many_arguments)]
async fn read_windows(
    conn: &Connection,
    account: &AccountRow,
    access_token: &str,
    account_id: Option<&str>,
    base_url: &str,
    chatgpt_url: &str,
    beta: &str,
    xai: &XaiEndpoints<'_>,
    opencode_url: &str,
    now_ms: i64,
) -> Result<(Option<Vec<QuotaWindow>>, Option<String>)> {
    let windows = match account.provider.as_str() {
        "anthropic" => fetch_claude_usage(base_url, access_token, beta, now_ms).await?,
        "xai" => fetch_xai_usage(xai, access_token, now_ms).await?,
        "chatgpt" => match account_id.filter(|id| !id.is_empty()) {
            Some(id) => fetch_chatgpt_usage(chatgpt_url, access_token, id, now_ms).await?,
            None => bail!(
                "the chatgpt login for '{}' carries no account id; run `frank login chatgpt` again",
                account.label
            ),
        },
        "opencode" => match fetch_opencode_usage(opencode_url, access_token, now_ms).await? {
            Some(windows) => windows,
            None => {
                return Ok((
                    None,
                    Some(skip_warning(
                        &account.label,
                        "its key has no OpenCode Go subscription (HTTP 403)",
                    )),
                ));
            }
        },
        other => bail!("no usage endpoint for provider '{other}'"),
    };
    let warning = quota::record(conn, &account.label, &account.provider, &windows, now_ms)
        .err()
        .map(|error| {
            format!(
                "frank: warning: usage poll for account '{}' failed: {error:#}",
                account.label
            )
        });
    Ok((Some(windows), warning))
}

fn skip_warning(label: &str, reason: &str) -> String {
    format!("frank: warning: usage poll skips account '{label}': {reason}")
}

fn refused_token(label: &str) -> Option<String> {
    REFUSED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(label)
        .cloned()
}
