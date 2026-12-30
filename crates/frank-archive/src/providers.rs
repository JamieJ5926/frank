//! The Providers tab's rows: one `ProviderInfo` per model catalog entry, and one for each provider
//! that no model entry names, carrying the wire it speaks, the url it calls and where its key comes
//! from. The key itself is never read into a row:
//! a credential command runs, its output is thrown away, and only its exit status is kept.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use anyhow::Result;
use frank_ai::accounts::{AccountCredential, AccountRow, AccountsFile};
use frank_ai::catalog::{self, CredentialFormat, ModelRow};
use frank_config::app::is_command_shell;
use frank_panel_wire::{CredentialInfo, ProviderInfo, redact_url};

use crate::accounts;

/// The Providers tab's rows: the model rows in catalog order, then one row with an empty `id` for
/// each provider no model row names. `current` is the `(provider, id)` the session uses, whose row
/// carries the home marker.
///
/// The caller passes the global-layer settings (the old Setup's `global_only`) and the agent
/// directory; the accounts and the merged catalog are read from there, then each distinct
/// credential command runs once. A command that cannot start, or ends non-zero, makes its row's
/// credential `failing`; the output, the stderr and the exit code's meaning are not kept. Blocking:
/// it runs commands, so a caller on a screen loop calls it from a blocking thread.
pub fn rows(
    agent_dir: &Path,
    settings: &frank_settings::Settings,
    current: Option<(&str, &str)>,
) -> Result<Vec<ProviderInfo>> {
    let auth_dir = accounts::auth_dir(settings.auth_dir.as_deref());
    let file = accounts::load(agent_dir, auth_dir)?.file;
    let catalog_rows = catalog::load_merged(agent_dir)?;
    let mut probed: BTreeMap<Vec<String>, CredentialInfo> = BTreeMap::new();
    let mut out: Vec<ProviderInfo> = catalog_rows
        .iter()
        .map(|row| {
            let credential = match source(row, &file) {
                Source::Login => CredentialInfo::Login,
                Source::Env => CredentialInfo::Env,
                Source::Unset => CredentialInfo::Unset,
                Source::Command { argv, format } => probe(argv, format, &mut probed),
            };
            ProviderInfo {
                provider: row.model.provider.clone(),
                id: row.model.id.clone(),
                api: row.model.api.clone(),
                base_url: redact_url(&row.model.base_url),
                credential,
                home: current == Some((row.model.provider.as_str(), row.model.id.as_str())),
                off: settings.disabled_providers.contains(&row.model.provider),
                accounts: account_labels(&file, |account| account.provider == row.model.provider),
            }
        })
        .collect();
    for provider in catalog::providers(agent_dir)? {
        if catalog_rows
            .iter()
            .any(|row| row.model.provider == provider.id)
        {
            continue;
        }
        let of_provider = |account: &AccountRow| {
            account.provider == provider.id || account.label == provider.account_label()
        };
        let account = file.accounts.iter().find(|account| of_provider(account));
        let credential = match account_source(account) {
            Source::Command { argv, format } => probe(argv, format, &mut probed),
            Source::Login => CredentialInfo::Login,
            Source::Env => CredentialInfo::Env,
            Source::Unset if provider.has_credential(&file.accounts) => CredentialInfo::Env,
            Source::Unset => CredentialInfo::Unset,
        };
        out.push(ProviderInfo {
            provider: provider.id.clone(),
            id: String::new(),
            api: provider.api.clone().unwrap_or_default(),
            base_url: provider
                .base_url
                .as_deref()
                .map(redact_url)
                .unwrap_or_default(),
            credential,
            home: false,
            off: settings.disabled_providers.contains(&provider.id),
            accounts: account_labels(&file, of_provider),
        });
    }
    Ok(out)
}

/// The labels of the configured accounts that `matches` picks.
fn account_labels(file: &AccountsFile, matches: impl Fn(&AccountRow) -> bool) -> Vec<String> {
    file.accounts
        .iter()
        .filter(|account| matches(account))
        .map(|account| account.label.clone())
        .collect()
}

/// Where one row's key comes from.
enum Source<'a> {
    /// An argv whose stdout is the key, and how that stdout is read.
    Command {
        argv: &'a [String],
        format: CredentialFormat,
    },
    /// A login: an account's `oauthFile` or a login file from `authDir`.
    Login,
    /// An account's `keyEnv`: the key is read from the environment.
    Env,
    /// Nothing: the row names accounts that are not configured, or names neither accounts nor a
    /// credential command.
    Unset,
}

/// The source a row's key comes from: its first named account that `accounts.toml` holds, else its
/// own credential command.
fn source<'a>(row: &'a ModelRow, file: &'a AccountsFile) -> Source<'a> {
    if !row.accounts.is_empty() {
        let account = row
            .accounts
            .iter()
            .find_map(|label| file.accounts.iter().find(|account| &account.label == label));
        // The Claude keychain row names only its provider's own label, which is absent until `frank login`:
        // its own credential command is the source.
        let own_login = account.is_none()
            && row.accounts.iter().all(|label| label == &row.model.provider)
            && !row.credential_command.is_empty();
        if own_login {
            return Source::Command {
                argv: &row.credential_command,
                format: row.credential_format,
            };
        }
        return account_source(account);
    }
    if row.credential_command.is_empty() {
        return Source::Unset;
    }
    Source::Command {
        argv: &row.credential_command,
        format: row.credential_format,
    }
}

/// The source of an account's credential: its command or a login, and `Unset` when no account is
/// given.
fn account_source(account: Option<&AccountRow>) -> Source<'_> {
    match account.map(|account| &account.credential) {
        Some(AccountCredential::Command { argv, format, .. }) => Source::Command {
            argv,
            format: *format,
        },
        Some(
            AccountCredential::Oauth { .. }
            | AccountCredential::LoginFile { .. }
            | AccountCredential::Stored { .. },
        ) => Source::Login,
        Some(AccountCredential::Env { .. }) => Source::Env,
        None => Source::Unset,
    }
}

/// Runs one credential command and reports what the source is, or that it failed. The same argv
/// runs once per call, so rows that share a command share the result.
fn probe(
    argv: &[String],
    format: CredentialFormat,
    probed: &mut BTreeMap<Vec<String>, CredentialInfo>,
) -> CredentialInfo {
    if let Some(known) = probed.get(argv) {
        return known.clone();
    }
    let read = run(argv);
    let credential = match read {
        Ok(()) if env_read(argv) => CredentialInfo::Env,
        Ok(()) if format == CredentialFormat::ClaudeCodeOauth => CredentialInfo::Login,
        Ok(()) => CredentialInfo::Command,
        Err(exit_code) => CredentialInfo::Failing { exit_code },
    };
    probed.insert(argv.to_vec(), credential.clone());
    credential
}

/// Whether `argv` exited zero (`Ok`), or the code it exited with (`Err(Some(code))`); `Err(None)`
/// when the command never started or a signal ended it. The output is discarded, never logged.
fn run(argv: &[String]) -> Result<(), Option<i32>> {
    let Some((program, args)) = argv.split_first() else {
        return Err(None);
    };
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|_| None)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(output.status.code())
    }
}

/// Whether a credential command only prints one environment variable, so the key lives in the
/// environment rather than in a command's output: `printenv NAME`, or a shell line that is
/// `printenv NAME`, `$NAME` or `${NAME}` and nothing else.
fn env_read(argv: &[String]) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    if program.rsplit('/').next() == Some("printenv") {
        return true;
    }
    if !is_command_shell(program) {
        return false;
    }
    let Some(at) = args.iter().position(|arg| arg == "-c") else {
        return false;
    };
    args.get(at + 1).is_some_and(|line| {
        let line = line.trim().trim_matches(|c| c == '"' || c == '\'');
        let name = line
            .strip_prefix("printenv ")
            .or_else(|| {
                line.strip_prefix("${")
                    .and_then(|rest| rest.strip_suffix('}'))
            })
            .or_else(|| line.strip_prefix('$'));
        name.is_some_and(|name| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}
