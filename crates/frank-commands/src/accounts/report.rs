//! The `frank accounts` report: the table `run` prints and `text` returns, and the cell each column shows.

use super::account_labels;
use anyhow::Result;
use frank_ai::accounts::{AccountCredential, AccountRow};
use frank_ai::catalog::{self, AuthKind, CredentialFormat, ModelRow, ProviderRow};
use frank_ai::credentials;
use frank_ai::retry::ProviderError;
use frank_archive::accounts;
use frank_archive::metrics::forecast::{self, Outlook};
use frank_archive::metrics::plan_value::{self, PlanValue};
use frank_archive::metrics::quota::{self, BalanceReading, LatestWindow, WindowClimb};
use frank_runtime::runtime;
use frank_runtime::runtime::setup::Setup;
use frank_tui::table::{self, Align};
use frank_types::{FailureCode, now_ms};

/// Prints the `frank accounts` report. The load warnings go to stderr before the report on stdout.
pub async fn run(trust_override: Option<bool>) -> Result<()> {
    let (warnings, text) = text(trust_override).await;
    runtime::setup::print_warnings(&warnings);
    print!("{}", text?);
    Ok(())
}

/// The `frank accounts` report: a header, one row per account (accounts.toml accounts in label
/// order, then login files in file-name order), then one row per shipped provider that no account
/// row names. Exits 0 when
/// `accounts.toml` parses and an unreadable credential is a row's freshness. A `settings.toml`,
/// `models.toml` or `accounts.toml` that does not parse fails the command. The warnings come back
/// beside the result, because they go to stderr even when the report fails.
pub async fn text(trust_override: Option<bool>) -> (Vec<String>, Result<String>) {
    let setup = match Setup::load(trust_override) {
        Ok(setup) => setup,
        Err(error) => return (Vec::new(), Err(error)),
    };
    let auth_dir = accounts::auth_dir(setup.global_only.settings.auth_dir.as_deref());
    let mut loaded = match accounts::load(&setup.agent_dir, auth_dir) {
        Ok(loaded) => loaded,
        Err(error) => return (Vec::new(), Err(error)),
    };
    let mut warnings = std::mem::take(&mut loaded.warnings);
    let result = report(&setup, loaded, &mut warnings).await;
    (warnings, result)
}

async fn report(
    setup: &Setup,
    loaded: accounts::Loaded,
    warnings: &mut Vec<String>,
) -> Result<String> {
    let file = loaded.file;
    let rows = catalog::load_merged(&setup.agent_dir)?;
    let now = now_ms() as i64;
    let accounts_settings = setup
        .global_only
        .settings
        .get::<frank_settings::providers::AccountsSettings>();
    let lookback_ms = i64::from(accounts_settings.forecast_lookback_mins) * 60_000;
    // A report only reads, so it opens the index read-only: `open` takes the write lock and fails
    // while the daemon writes. The reads share one transaction, so percent and pace come from one snapshot.
    let (windows, balances, values, climbs) = match setup.index_location().open_read_only()? {
        Some(frank_archive::index::Store { conn, .. }) => {
            let tx = conn.unchecked_transaction()?;
            let windows = quota::latest_active(&tx)?;
            let balances = quota::latest_balance(&tx)?;
            let values = plan_value::plan_values(&tx, now)?;
            let climbs = quota::window_climb(&tx, now.saturating_sub(lookback_ms))?;
            (windows, balances, values, climbs)
        }
        None => (Vec::new(), Vec::new(), Vec::new(), Vec::new()),
    };
    let providers = catalog::providers(&setup.agent_dir)?;
    let names = accounts::account_names(&setup.agent_dir);
    let mut table = vec![
        [
            "label",
            "provider",
            "preset",
            "source",
            "freshness",
            "expires",
            "usage left",
            "hours left",
            "api value",
            "balance",
        ]
        .map(str::to_owned)
        .to_vec(),
    ];
    for account in &file.accounts {
        let has_balance_spec = providers
            .iter()
            .any(|row| row.id == account.provider && row.balance.is_some());
        if account.balance
            && has_balance_spec
            && let Some(reading) = balances
                .iter()
                .filter(|reading| {
                    reading.account_key == account.label
                        && reading.provider == account.provider
                        && reading.unit == "usd"
                })
                .max_by_key(|reading| reading.observed_at_ms)
        {
            let mark = account
                .low_balance_usd
                .unwrap_or(accounts_settings.low_balance_usd);
            if mark > 0.0 && reading.remaining < mark {
                warnings.push(format!(
                    "warning: account '{}' balance ${:.2} is under lowBalanceUsd ${:.2}",
                    account.label, reading.remaining, mark
                ));
            }
        }
        let own = windows.iter().filter(|window| {
            window.account_key == account.label && window.provider == account.provider
        });
        let shown = if frank_archive::accounts::usage::polls_account(account) {
            own.clone()
                .max_by(|a, b| a.used_percent.total_cmp(&b.used_percent))
        } else {
            None
        };
        if let Some(window) = shown {
            let left = 100.0 - window.used_percent;
            let mark = account
                .low_usage_percent
                .unwrap_or(accounts_settings.low_usage_percent);
            if mark > 0.0 && left < mark {
                warnings.push(format!(
                    "warning: account '{}' usage left {:.0}% is under lowUsagePercent {:.0}%",
                    account.label, left, mark
                ));
            }
        }
        let carrier = rows
            .iter()
            .find(|row| row.model.provider == account.provider);
        let spec = providers
            .iter()
            .any(|row| row.id == account.provider && row.balance.is_some());
        table.push(vec![
            accounts::shown_account(&names, &account.label),
            account.provider.clone(),
            preset(setup, &account.provider).to_owned(),
            source_name(&account.credential).to_owned(),
            if preset(setup, &account.provider) == "disabled" {
                "disabled".to_owned()
            } else {
                freshness(carrier, account).await
            },
            expires(&account.credential),
            usage_left(account, shown, now),
            hours_left(account, own, &climbs, lookback_ms, now),
            api_value(account, shown, &values),
            balance_column(account, spec, &balances, now),
        ]);
    }
    for provider in &providers {
        let label = provider.account_label();
        if !account_labels(&file.accounts, provider).is_empty() {
            continue;
        }
        table.push(vec![
            label.to_owned(),
            provider.id.clone(),
            preset(setup, &provider.id).to_owned(),
            "-".to_owned(),
            unconfigured(provider).to_owned(),
            "-".to_owned(),
            "n/a".to_owned(),
            "n/a".to_owned(),
            "n/a".to_owned(),
            match provider.auth {
                AuthKind::ApiKey => "no account".to_owned(),
                AuthKind::None | AuthKind::OAuth | AuthKind::Device => "off".to_owned(),
            },
        ]);
    }
    let mut text = String::new();
    for line in table::lines(&table, &[Align::Left; 10]) {
        text.push_str(&line);
        text.push('\n');
    }
    Ok(text)
}

/// The `preset` cell: `disabled` when `disabledProviders` lists the provider, else `enabled`. The
/// settings are loaded with the preset expansion, so a shipped provider missing from
/// `enabledProviders` is listed there.
pub(crate) fn preset(setup: &Setup, provider: &str) -> &'static str {
    if setup
        .global_only
        .settings
        .disabled_providers
        .iter()
        .any(|id| id == provider)
    {
        "disabled"
    } else {
        "enabled"
    }
}

/// The freshness of a catalog provider with no `accounts.toml` row: a key-less provider needs none,
/// any other is `no account` until `frank provider add` writes one.
pub(crate) fn unconfigured(provider: &ProviderRow) -> &'static str {
    match provider.auth {
        AuthKind::None => "no key needed",
        AuthKind::ApiKey => "no account",
        AuthKind::OAuth | AuthKind::Device => "no login",
    }
}

/// `usage left` for an account: 100 minus the highest used percent among its latest windows, then
/// `age=<N>s` for the observation of the window that set that percent, then `resets <UTC minute>`
/// when that window has a cycle end. `shown` is that highest-used window, `None` when the poll does
/// not cover the account or it has no window row yet: the former is `n/a` and the latter `unpolled`.
fn usage_left(account: &AccountRow, shown: Option<&LatestWindow>, now: i64) -> String {
    if !frank_archive::accounts::usage::polls_account(account) {
        return "n/a".to_owned();
    }
    match shown {
        Some(window) => {
            let secs = (now - window.observed_at_ms).max(0) / 1000;
            let left = format!("{:.0}% age={secs}s", 100.0 - window.used_percent);
            match window.cycle_end_ms.and_then(utc_minute) {
                Some(reset) => format!("{left} resets {reset}"),
                None => left,
            }
        }
        None => "unpolled".to_owned(),
    }
}

/// `hours left` for an account, at the pace of [`forecast::window_forecast`] over its `windows`:
/// `0h` when one is used up, `too little data` when one has no pace (too few readings, or it has
/// started again since the last one), else `~<N>h (<window>)` for the window that runs out first
/// among those that run out before they start again. When every climbing window starts again
/// first, the cell says so after the window. `no climb` when none moved.
fn hours_left<'a>(
    account: &AccountRow,
    windows: impl Iterator<Item = &'a LatestWindow>,
    climbs: &[WindowClimb],
    lookback_ms: i64,
    now: i64,
) -> String {
    if !frank_archive::accounts::usage::polls_account(account) {
        return "n/a".to_owned();
    }
    let mut seen = false;
    let mut unknown = false;
    // Ordered so that a window that runs out before it starts again comes first.
    let mut soonest: Option<(bool, i64, &str)> = None;
    for window in windows {
        seen = true;
        // The reading is from before the window started again, so it says nothing about this one.
        if window.cycle_end_ms.is_some_and(|end| end <= now) {
            unknown = true;
            continue;
        }
        let row = forecast::window_forecast(window, climbs, lookback_ms);
        match row.outlook {
            Outlook::Out => return "0h".to_owned(),
            Outlook::Unknown => unknown = true,
            Outlook::Flat => {}
            Outlook::RunsOut | Outlook::ResetsFirst => {
                if let Some(out) = row.runs_out_ms {
                    // The pace from an old reading put the run-out before now: it is used up by now.
                    if row.outlook == Outlook::RunsOut && out <= now {
                        return "0h".to_owned();
                    }
                    let found = (
                        row.outlook == Outlook::ResetsFirst,
                        out,
                        window.window_id.as_str(),
                    );
                    soonest = Some(soonest.map_or(found, |best| best.min(found)));
                }
            }
        }
    }
    if !seen {
        return "unpolled".to_owned();
    }
    if unknown {
        return "too little data".to_owned();
    }
    let Some((resets_first, out, window_id)) = soonest else {
        return "no climb".to_owned();
    };
    let hours = match (out - now) / 3_600_000 {
        0 => "<1h".to_owned(),
        hours => format!("~{hours}h"),
    };
    if resets_first {
        format!("{hours} ({window_id}, resets first)")
    } else {
        format!("{hours} ({window_id})")
    }
}

/// `api value` for an account: the API-priced spend since the cycle began of the same window
/// `usage left` names, as `$X.XX`, or `n/a` when it has no active plan window.
fn api_value(account: &AccountRow, shown: Option<&LatestWindow>, values: &[PlanValue]) -> String {
    let Some(window) = shown else {
        return "n/a".to_owned();
    };
    match values.iter().find(|value| {
        value.label == account.label
            && value.provider == window.provider
            && value.window_id == window.window_id
    }) {
        Some(value) => format!("${:.2}", value.api_usd),
        None => "n/a".to_owned(),
    }
}

/// `balance` for an account: `off` unless the account turns `balance` on and its provider has a
/// balance descriptor. Then the newest stored reading as `<amount> <unit> (<age>)`, or `unpolled`.
fn balance_column(
    account: &AccountRow,
    has_spec: bool,
    readings: &[BalanceReading],
    now: i64,
) -> String {
    if !account.balance || !has_spec {
        return "off".to_owned();
    }
    let reading = readings
        .iter()
        .filter(|reading| {
            reading.account_key == account.label && reading.provider == account.provider
        })
        .max_by_key(|reading| reading.observed_at_ms);
    match reading {
        Some(reading) => {
            let amount = if reading.unit == "usd" {
                format!("${:.2}", reading.remaining)
            } else {
                format!("{:.0}", reading.remaining)
            };
            let age = age_ago((now - reading.observed_at_ms).max(0) / 1000);
            format!("{amount} {} ({age})", reading.unit)
        }
        None => "unpolled".to_owned(),
    }
}

/// `Ns ago`, `Nm ago`, `Nh ago` or `Nd ago` for an age in whole seconds.
fn age_ago(secs: i64) -> String {
    match secs {
        0..=59 => format!("{secs}s ago"),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

fn source_name(credential: &AccountCredential) -> &'static str {
    match credential {
        AccountCredential::Command {
            format: CredentialFormat::Key,
            ..
        } => "command",
        AccountCredential::Command {
            format: CredentialFormat::ClaudeCodeOauth,
            ..
        } => "claudeCodeOauth",
        AccountCredential::LoginFile { .. } => "loginFile",
        AccountCredential::Oauth { .. } => "oauth",
        AccountCredential::Stored { .. } => "storedKey",
        AccountCredential::Env { .. } => "keyEnv",
    }
}

/// `unused` when no shipped or user row takes this provider, else whether its credential reads.
async fn freshness(carrier: Option<&ModelRow>, account: &AccountRow) -> String {
    // A disabled account is not read at all: its login is never refreshed.
    if let Some(label) = account
        .disabled_label()
        .filter(|_| account.is_disabled_at(now_ms()))
    {
        return label;
    }
    let Some(row) = carrier else {
        return "unused".to_owned();
    };
    match credentials::api_key_for(row, Some(account)).await {
        Ok(_) => "ready".to_owned(),
        Err(error) => match error.downcast_ref::<ProviderError>() {
            // A login that expired and was refused names its expiry: show it, not a sign-in fault.
            Some(refused)
                if refused.code == FailureCode::CredentialRefused
                    && refused.message.contains("expired at") =>
            {
                expired_text(&refused.message)
            }
            // A refused token refresh is an account failure: the login has to be signed in again.
            Some(_) => "no login".to_owned(),
            None => "unreadable".to_owned(),
        },
    }
}

/// `expired <ISO>` for a refused login whose error names its expiry after `expired at`: either
/// Unix ms (the credential-command refusal) or an RFC 3339 timestamp (a login file's `expired`
/// field, rendered by `expired_error`). An RFC 3339 value starts with digits then `-`, so its
/// year must not be read as Unix ms. Without a usable expiry the cell is `expired` alone.
fn expired_text(message: &str) -> String {
    let Some(rest) = message.split("expired at ").nth(1) else {
        return "expired".to_owned();
    };
    let token = rest
        .split(|c: char| c.is_whitespace() || c == ';')
        .next()
        .unwrap_or_default();
    let instant = if token.contains('-') {
        chrono::DateTime::parse_from_rfc3339(token)
            .ok()
            .map(|at| at.format("%Y-%m-%dT%H:%MZ").to_string())
    } else {
        token
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|digits| digits.parse::<i64>().ok())
            .and_then(utc_minute)
    };
    match instant {
        Some(at) => format!("expired {at}"),
        None => "expired".to_owned(),
    }
}

/// The `expires` cell: the UTC minute an Oauth login's access token expires, from its store's
/// `expiresAt`. `-` for a credential that is not an Oauth login, `unreadable` when the store does not read.
fn expires(credential: &AccountCredential) -> String {
    let AccountCredential::Oauth { store } = credential else {
        return "-".to_owned();
    };
    frank_ai::oauth::store::read(store)
        .ok()
        .and_then(|login| utc_minute(login.expires_at_ms))
        .unwrap_or_else(|| "unreadable".to_owned())
}

/// A Unix-ms instant as `2026-12-06T11:24Z`, or `None` when it is out of range.
fn utc_minute(ms: i64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(ms).map(|at| at.format("%Y-%m-%dT%H:%MZ").to_string())
}
