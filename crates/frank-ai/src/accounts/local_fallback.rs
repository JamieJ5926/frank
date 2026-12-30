//! The route step type, its shared resolution, and the expansion that adds each relayed row's
//! peer-local fallback.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use anyhow::{Result, bail};

use super::{AccountCredential, AccountRow, AccountsFile, ModelRow};
use crate::catalog::CredentialFormat;
use crate::credentials::has_own_key;

/// The skipped-fallback warnings already printed by this process.
static WARNED: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(Mutex::default);

/// An empty `accounts` means the row's own credential command.
#[derive(Debug, Clone)]
pub struct RouteStep {
    pub row: ModelRow,
    pub accounts: Vec<AccountRow>,
    /// How many leading `accounts` the route's rotation covers. A ranked step lists its stored logins,
    /// then the row's keychain login, then its saved key accounts. The rotation covers the stored
    /// logins, or the keychain alone when no stored login is ranked, so a lane starts on a stored login
    /// while one exists and reaches the keychain and then the key only by walking on from it. `0` when
    /// the step is not ranked: its rotation covers every account.
    pub logins: usize,
}

/// The step a row takes: its `accounts` labels resolved, in order. When every listed account is
/// disabled at `now_ms`, the provider's other enabled accounts of the file follow them, in the order
/// the file is read. `None` when there are none: the row then leaves the route. A relayed row
/// (`relay` set) leaves out a label the file does not define, with one warning, except the provider id
/// label on a row with its own credential command (the Claude keychain login), which it leaves out
/// silently. Any other row leaves out the provider id label silently when the row has its own
/// credential command or its provider has its own key (`has_own_key`), and refuses any other missing
/// label. A row whose labels are all left out becomes a step with no accounts, so its own key is used.
pub fn route_step(
    row: &ModelRow,
    file: &AccountsFile,
    path: &Path,
    now_ms: u64,
) -> Result<Option<RouteStep>> {
    resolve_step(row, file, path, now_ms, row.relay.is_some())
}

fn resolve_step(
    row: &ModelRow,
    file: &AccountsFile,
    path: &Path,
    now_ms: u64,
    relayed: bool,
) -> Result<Option<RouteStep>> {
    let mut accounts = Vec::with_capacity(row.accounts.len());
    let mut missing = Vec::new();
    for label in &row.accounts {
        let Some(account) = file.accounts.iter().find(|account| &account.label == label) else {
            let provider_label = label == &row.model.provider;
            let own_login = provider_label && !row.credential_command.is_empty();
            if relayed {
                if !own_login {
                    missing.push(label.as_str());
                }
                continue;
            }
            if own_login || (provider_label && has_own_key(&row.model.provider)) {
                continue;
            }
            bail!(
                "model {} names account '{label}', which {} does not define",
                row.model.key(),
                path.display()
            );
        };
        check_provider(row, account, path)?;
        accounts.push(account.clone());
    }
    if !missing.is_empty() {
        if accounts.is_empty() {
            let labels = missing
                .iter()
                .map(|label| format!("'{label}'"))
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "model {} names no account that {} defines (missing: {labels}), so no usable account is left",
                row.model.key(),
                path.display()
            );
        }
        for label in &missing {
            warn_once(format!(
                "warning: model {}: account '{label}' left out: {} does not define it",
                row.model.key(),
                path.display()
            ));
        }
    }
    // Every listed account disabled: the provider's other enabled accounts stand in for them. This is
    // decided on the listed accounts before the login ranking adds its synthetic keychain account.
    let named_disabled = !accounts.is_empty()
        && accounts
            .iter()
            .all(|account| account.is_disabled_at(now_ms));
    let others: Vec<AccountRow> = if named_disabled {
        file.accounts
            .iter()
            .filter(|account| {
                account.provider == row.model.provider
                    && !account.is_disabled_at(now_ms)
                    && !accounts.iter().any(|named| named.label == account.label)
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    if named_disabled && others.is_empty() {
        return Ok(None);
    }
    let mut logins = 0;
    if !relayed
        && !accounts.is_empty()
        && row.credential_format == CredentialFormat::ClaudeCodeOauth
        && !row.credential_command.is_empty()
        && !accounts.iter().any(is_login)
    {
        let mut ranked: Vec<AccountRow> = file
            .accounts
            .iter()
            .filter(|account| account.provider == row.model.provider)
            .filter(|account| is_login(account) && !account.is_disabled_at(now_ms))
            .cloned()
            .collect();
        // The rotation covers the stored logins, or the keychain alone when none is ranked. The keychain
        // follows the stored logins, so the walk reaches it only after they refuse.
        logins = ranked.len().max(1);
        ranked.push(keychain_account(row));
        ranked.append(&mut accounts);
        accounts = ranked;
    }
    let standing_in: Vec<AccountRow> = others
        .into_iter()
        .filter(|other| !accounts.iter().any(|account| account.label == other.label))
        .collect();
    accounts.extend(standing_in);
    Ok(Some(RouteStep {
        row: row.clone(),
        accounts,
        logins,
    }))
}

/// Whether `account` signs in with a Claude subscription login rather than a saved key.
pub fn is_login(account: &AccountRow) -> bool {
    matches!(
        account.credential,
        AccountCredential::Oauth { .. }
            | AccountCredential::LoginFile { .. }
            | AccountCredential::Command {
                format: CredentialFormat::ClaudeCodeOauth,
                ..
            }
    )
}

/// The row's own login command as an account, so a login can be ranked before a saved key account and an own-login check can call `api_key_for` without the provider's env fallback.
/// It stands for the row's own credential command; pinning the key account's label with `--account`
/// skips it.
pub fn keychain_account(row: &ModelRow) -> AccountRow {
    AccountRow {
        label: format!("{}.keychain", row.model.provider),
        provider: row.model.provider.clone(),
        credential: AccountCredential::Command {
            argv: row.credential_command.clone(),
            format: row.credential_format,
            ttl_secs: row.credential_ttl_secs,
        },
        usage_limit_tokens: None,
        disabled_until: None,
        balance: false,
        low_balance_usd: None,
        low_usage_percent: None,
    }
}

/// Prints `line` to stderr unless this process has already printed it.
fn warn_once(line: String) {
    let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
    if !warned.contains(&line) {
        eprintln!("{line}");
        warned.insert(line);
    }
}

fn check_provider(row: &ModelRow, account: &AccountRow, path: &Path) -> Result<()> {
    if account.provider != row.model.provider {
        bail!(
            "model {} names account '{}' in {}, but that account is for provider '{}'",
            row.model.key(),
            account.label,
            path.display(),
            account.provider
        );
    }
    Ok(())
}

/// Adds each relayed row's peer-local fallback after that row, resolving the fallback row's
/// `accounts` labels the same way [`route_step`] resolves a relayed row's, so a label this machine
/// does not define is left out with one warning. The relayed row comes first and the machine's own
/// row with the same model key second, so a failed call on the relayed row moves to the local row.
/// A fallback that resolves to no account is left out with one warning too.
pub fn with_local_fallbacks(
    steps: Vec<RouteStep>,
    file: &AccountsFile,
    path: &Path,
    now_ms: u64,
) -> Result<Vec<RouteStep>> {
    let mut expanded = Vec::with_capacity(steps.len());
    for step in steps {
        let fallback = step
            .row
            .relay
            .as_ref()
            .and_then(|_| step.row.fallback.clone());
        expanded.push(step);
        if let Some(row) = fallback {
            match resolve_step(&row, file, path, now_ms, true) {
                Ok(step) => expanded.extend(step),
                Err(error) => {
                    warn_once(format!("warning: local fallback left out: {error:#}"));
                }
            }
        }
    }
    Ok(expanded)
}
