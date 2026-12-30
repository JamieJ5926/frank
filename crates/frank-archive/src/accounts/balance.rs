//! Polls the balance endpoint of each account that turned `balance` on, for a provider whose
//! catalog row carries a balance descriptor, and records the remaining amount in the metrics index.
//! The GET and its parse are `frank_ai::balance`.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use frank_ai::accounts::AccountRow;
use frank_ai::balance::{BalanceSpec, BalanceUnit, fetch_balance};
use frank_ai::catalog::{self, ProviderRow};
use frank_ai::credentials::account_key;
use rusqlite::Connection;

use crate::accounts;
use crate::metrics::quota;
use frank_settings::Settings;

/// Reads the balance of each account with `balance = true` whose provider has a balance descriptor,
/// and records each reading. A failed account is a warning, and the others still poll. No account
/// with the toggle off, a provider that is off (`disabledProviders` after the preset expansion), and
/// no provider without a descriptor, makes a call. Each GET fails after `timeout_secs`. `switches` is
/// the global layer with the active profile laid over it and the preset expansion applied, so a
/// profile's `enabledProviders` decides which providers are skipped.
pub async fn poll_once(
    conn: &Connection,
    agent_dir: &Path,
    switches: &Settings,
    now_ms: i64,
    timeout_secs: u64,
) -> Result<Vec<String>> {
    let loaded = accounts::load(agent_dir, accounts::auth_dir(switches.auth_dir.as_deref()))?;
    let providers = catalog::providers(agent_dir)?;
    let timeout = Duration::from_secs(timeout_secs);
    let mut warnings = Vec::new();
    let now = u64::try_from(now_ms).unwrap_or(0);
    for account in loaded
        .file
        .accounts
        .iter()
        .filter(|account| account.balance && !account.is_disabled_at(now))
    {
        let Some(provider) = providers
            .iter()
            .find(|provider| provider.id == account.provider)
        else {
            continue;
        };
        if switches.disabled_providers.contains(&provider.id) {
            continue;
        }
        let Some(spec) = provider.balance.as_ref() else {
            continue;
        };
        if let Err(error) = poll_account(
            conn,
            provider,
            account,
            spec,
            timeout,
            now_ms,
            &mut warnings,
        )
        .await
        {
            warnings.push(format!(
                "frank: warning: balance poll for account '{}' failed: {error:#}",
                account.label
            ));
        }
    }
    Ok(warnings)
}

/// Polls one account and records its reading.
async fn poll_account(
    conn: &Connection,
    provider: &ProviderRow,
    account: &AccountRow,
    spec: &BalanceSpec,
    timeout: Duration,
    now_ms: i64,
    warnings: &mut Vec<String>,
) -> Result<()> {
    let base_url = provider
        .base_url
        .as_deref()
        .with_context(|| format!("provider '{}' has no baseUrl", provider.id))?;
    let key = account_key(&provider.id, account).await?;
    let remaining = fetch_balance(base_url, spec, &key, timeout).await?;
    let unit = match spec.unit {
        BalanceUnit::Usd => "usd",
        BalanceUnit::Tokens => "tokens",
    };
    if let Err(error) = quota::record_balance(
        conn,
        &account.label,
        &account.provider,
        remaining,
        unit,
        now_ms,
    ) {
        warnings.push(format!(
            "frank: warning: balance poll for account '{}' failed: {error:#}",
            account.label
        ));
    }
    Ok(())
}
