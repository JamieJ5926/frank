//! API key lookup. The credential is the row's `credential_command`, or the credential of the
//! account a call names: an argv whose stdout is the key, a Claude subscription login from which the access
//! token is taken, a login file of an auth directory, or a Claude OAuth login refreshed on demand.
//! A command runs at request time, so the key is never written to a file or the catalog. A `key`
//! credential's key is kept in process memory for its `credentialTtlSecs`; a login and a login file
//! are read on every call. A Claude subscription login's expiry is checked each time, an OAuth login is
//! refreshed near expiry, and a login file's token is sent as it was read unless the file's
//! own expiry metadata (`expiresAt` Unix ms, or `expired` as RFC 3339) has passed, in which
//! case it is refused by name (see `auth_file`). Neither imported source is refreshed by
//! Frank: the owning tool renews it.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use tokio::process::Command;

use crate::accounts::{AccountCredential, AccountRow};
use crate::catalog::{CredentialFormat, ModelRow, credential_env_name, env_credential};
use crate::oauth::{refresh, store};
use crate::retry::{ProviderError, credential_error};

pub mod auth_file;
mod imported_login;

/// Returns the API key for `row`. The key comes from `account` when one is given, else from the
/// row's own credential command. A `key` credential's key comes from the cache while it is fresh;
/// otherwise the command runs and its output is cached. A `claudeCodeOauth` credential is read on
/// every call, so an expired login is refused each time; a login file is read on every call
/// and its token is sent as read unless the file's own expiry metadata has passed.
/// Errors: an empty argv, a command that cannot start or exits non-zero, empty output, or a login
/// file that cannot be read or holds no access token.
/// The command line sets a key for a provider once, before the first request, with `set_runtime_key`;
/// it lives in memory only, and it is returned before any credential source is read for that provider.
pub async fn api_key_for(row: &ModelRow, account: Option<&AccountRow>) -> Result<String> {
    let source = match account {
        Some(account) => Source::of_account(account),
        None => Source::of_row(row)?,
    };
    // A login file is told apart by its write time, not by its token.
    let file = matches!(source, Source::LoginFile { .. } | Source::Oauth { .. });
    let key = key_for(&row.model.provider, &row.model.id, source).await?;
    if !file {
        digests().insert(
            digest_name(row, account),
            Sha256::digest(key.as_bytes()).into(),
        );
    }
    Ok(key)
}

/// A digest of the key each command, stored or environment credential last gave, by account label
/// or, for a row's own credential, by `provider/id`. It tells a replaced key from a refused one.
static DIGESTS: LazyLock<Mutex<HashMap<String, [u8; 32]>>> = LazyLock::new(Mutex::default);

fn digests() -> MutexGuard<'static, HashMap<String, [u8; 32]>> {
    DIGESTS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn digest_name(row: &ModelRow, account: Option<&AccountRow>) -> String {
    account.map_or_else(
        || row.model.key().to_string(),
        |account| account.label.clone(),
    )
}

/// The digest of the key `api_key_for` last returned for the account label or row key `name`.
pub(crate) fn key_digest(name: &str) -> Option<[u8; 32]> {
    digests().get(name).copied()
}

/// Reads the key of `account`, or of the row, again past the cache, so `key_digest` names the key
/// the next request would send. Only a key this process has read before is read again: a relayed
/// row reads none here. A login file is left alone: its write time tells a new sign-in.
pub(crate) async fn reread(row: &ModelRow, account: Option<&AccountRow>) {
    if matches!(
        account.map(|account| &account.credential),
        Some(AccountCredential::LoginFile { .. } | AccountCredential::Oauth { .. })
    ) || key_digest(&digest_name(row, account)).is_none()
    {
        return;
    }
    drop_cached(row, account);
    // A key that cannot be read is not a new key: the caller's refusal stands.
    let _ = api_key_for(row, account).await;
}

/// Drops the cached key for `row` and `account`, so the next read sees a replaced key.
pub(crate) fn drop_cached(row: &ModelRow, account: Option<&AccountRow>) {
    let label = account.map_or("", |account| account.label.as_str());
    if let Some(labels) = cache()
        .get_mut(row.model.provider.as_str())
        .and_then(|by_id| by_id.get_mut(row.model.id.as_str()))
    {
        labels.remove(label);
    }
}

/// Returns the fresh login for `account`, resolved the same way `api_key_for` resolves its key: an
/// OAuth account's login through `refresh::fresh_login`. A non-OAuth account has no login to
/// return, so this fails the way a login read would be refused.
pub async fn fresh_for(row: &ModelRow, account: &AccountRow) -> Result<store::StoredLogin> {
    let source = Source::of_account(account);
    match &source {
        Source::Oauth { store, label } => {
            let who = who(&row.model.id, source.account());
            refresh::fresh_login(store)
                .await
                .map_err(|error| refresh_refused(store, label, &who, error))
        }
        _ => bail!(
            "account '{}' for model '{}' has no login",
            account.label, row.model.id
        ),
    }
}

/// The key of `account` for `provider`, for a call that names no model row, such as a balance poll.
/// It reads the same credential and cache as `api_key_for` with that account, under the model id
/// `""`.
pub async fn account_key(provider: &str, account: &AccountRow) -> Result<String> {
    key_for(provider, "", Source::of_account(account)).await
}

async fn key_for(provider: &str, model: &str, source: Source<'_>) -> Result<String> {
    if let Some(key) = runtime_key(provider) {
        return Ok(key);
    }
    match &source {
        Source::Command {
            format: CredentialFormat::Key,
            ttl_secs,
            ..
        } => {
            if let Some(key) = lookup(provider, model, &source) {
                return Ok(key);
            }
            let key = fetch(model, &source).await?;
            store(provider, model, &source, *ttl_secs, &key);
            Ok(key)
        }
        _ => fetch(model, &source).await,
    }
}

/// Whether `provider` has a key of its own now: a runtime key set with `set_runtime_key`, or a
/// non-empty value in the environment variable its catalogue row's `credentialEnv` names. The key
/// is read but never returned.
pub fn has_own_key(provider: &str) -> bool {
    runtime_keys().contains_key(provider)
        || matches!(
            credential_env_name(provider),
            Ok(Some(name)) if env_credential(name).is_some()
        )
}

/// Whether `key` is `provider`'s own key now: its runtime key, or the non-empty value of the variable its
/// `credentialEnv` names. A key read from a subscription login is neither.
pub fn is_own_key(provider: &str, key: &str) -> bool {
    runtime_key(provider).as_deref() == Some(key)
        || matches!(
            credential_env_name(provider),
            Ok(Some(name)) if env_credential(name).as_deref() == Some(key)
        )
}

/// Drops the cached key for `row` and `account`, so the next `api_key_for` call runs the command
/// again. A provider calls this when the API answers 401, then calls `api_key_for` once more. An
/// OAuth login is marked for a refresh instead, since the API rejected its access token.
pub fn invalidate_for(row: &ModelRow, account: Option<&AccountRow>) {
    drop_cached(row, account);
    if let Some(AccountRow {
        credential: AccountCredential::Oauth { store },
        ..
    }) = account
    {
        refresh::force_refresh(store);
    }
}

/// The credential a call draws from, borrowed from the row or the account it names.
enum Source<'a> {
    /// A credential command: the row's own, or an account's `Command`. A row whose command fails
    /// falls back to `env_fallback`, the provider's `credentialEnv` variable name, when it has one.
    Command {
        command: &'a [String],
        format: CredentialFormat,
        ttl_secs: u32,
        account: Option<&'a str>,
        env_fallback: Option<&'static str>,
    },
    /// A login file of an auth directory, read on every call.
    LoginFile { path: &'a Path, label: &'a str },
    /// A Claude OAuth login at `store`, refreshed through `oauth::refresh::fresh_login`. Never
    /// cached here: the refresh helper decides when the access token is replaced.
    Oauth { store: &'a Path, label: &'a str },
    /// A key in the platform key store, named by the account's `storedKey` and read on every call.
    Stored { label: &'a str, account: &'a str },
    /// A key read from an environment variable on every call: the one a provider row's `credentialEnv`
    /// names (`account` is `None`), or the one an account's `keyEnv` names (`account` is its label).
    Env {
        name: &'a str,
        account: Option<&'a str>,
    },
}

impl<'a> Source<'a> {
    fn of_row(row: &'a ModelRow) -> Result<Self> {
        let env_name = credential_env_name(&row.model.provider)?;
        if row.credential_command.is_empty()
            && let Some(name) = env_name
        {
            return Ok(Self::Env {
                name,
                account: None,
            });
        }
        let names_provider = row.accounts.iter().all(|label| label == &row.model.provider);
        let env_fallback = if names_provider { env_name } else { None };
        Ok(Self::Command {
            command: row.credential_command.as_slice(),
            format: row.credential_format,
            ttl_secs: row.credential_ttl_secs,
            account: None,
            env_fallback,
        })
    }

    fn of_account(account: &'a AccountRow) -> Self {
        let label = account.label.as_str();
        match &account.credential {
            AccountCredential::Command {
                argv,
                format,
                ttl_secs,
            } => Self::Command {
                command: argv.as_slice(),
                format: *format,
                ttl_secs: *ttl_secs,
                account: Some(label),
                env_fallback: None,
            },
            AccountCredential::LoginFile { path } => Self::LoginFile {
                path: path.as_path(),
                label,
            },
            AccountCredential::Oauth { store } => Self::Oauth {
                store: store.as_path(),
                label,
            },
            AccountCredential::Stored { account } => Self::Stored {
                label,
                account: account.as_str(),
            },
            AccountCredential::Env { var } => Self::Env {
                name: var.as_str(),
                account: Some(label),
            },
        }
    }

    fn account(&self) -> Option<&'a str> {
        match self {
            Self::Command { account, .. } | Self::Env { account, .. } => *account,
            Self::LoginFile { label, .. }
            | Self::Oauth { label, .. }
            | Self::Stored { label, .. } => Some(*label),
        }
    }
}

async fn fetch(model: &str, source: &Source<'_>) -> Result<String> {
    let who = who(model, source.account());
    match source {
        Source::Command {
            command,
            format,
            env_fallback,
            ..
        } => {
            let error = match run_command(&who, command, *format).await {
                Ok(key) => return Ok(key),
                Err(error) => error,
            };
            let Some(name) = *env_fallback else {
                return Err(credential_error(error));
            };
            if let Some(key) = env_credential(name) {
                return Ok(key);
            }
            Err(credential_error(error.context(format!(
                "credential command failed; environment variable {name} is unset or empty"
            ))))
        }
        Source::LoginFile { path, .. } => auth_file::checked_access_token(path)
            .with_context(|| format!("reading the login for {who}")),
        Source::Oauth { store, label } => {
            let login = refresh::fresh_login(store)
                .await
                .map_err(|error| refresh_refused(store, label, &who, error))?;
            Ok(login.access_token)
        }
        Source::Stored { account, .. } => {
            let read = KEY_STORE.get().ok_or_else(|| {
                anyhow!("no key store is installed, so {who} cannot read its storedKey")
            })?;
            read(account).map_err(|error| anyhow!("reading the storedKey for {who}: {error}"))
        }
        Source::Env { name, .. } => env_credential(name).ok_or_else(|| {
            anyhow!("{who} has no key: environment variable {name} is unset or empty")
        }),
    }
}

/// The error of a refused refresh. A login whose access token had run out names its account and
/// expiry on one line, followed by the refusal. A login still inside its expiry, refused on a 401,
/// keeps the refresh context. A refusal stays a `ProviderError`, so the account is still retired.
fn refresh_refused(store: &Path, label: &str, who: &str, error: anyhow::Error) -> anyhow::Error {
    let expired_at = store::read(store)
        .ok()
        .map(|login| login.expires_at_ms)
        .filter(|&expires_at_ms| store::now_ms().is_ok_and(|now| expires_at_ms <= now));
    let Some(expires_at_ms) = expired_at else {
        return error.context(format!("refreshing the login for {who}"));
    };
    let Ok(expired) = imported_login::expiry_text(expires_at_ms) else {
        return error.context(format!("refreshing the login for {who}"));
    };
    let line =
        format!("account '{label}': access token expired at {expired}; refresh failed: {error:#}");
    match error.downcast::<ProviderError>() {
        Ok(refused) => ProviderError {
            message: line,
            ..refused
        }
        .into(),
        Err(_) => anyhow!(line),
    }
}

/// The `[accounts]` default for `credentialTimeoutSecs`. The number lives in this text, not in a
/// code literal; settings load replaces it through [`configure`].
const TIMEOUT_DEFAULTS: &str = "credentialTimeoutSecs = 30\n";

static TIMEOUT_SECS: LazyLock<RwLock<Option<u64>>> = LazyLock::new(|| RwLock::new(None));

/// Sets how long a credential command may run, from `accounts.credentialTimeoutSecs`.
/// A second call replaces the first. Settings load refuses `0`.
pub fn configure(secs: u64) {
    *TIMEOUT_SECS.write().unwrap_or_else(PoisonError::into_inner) = Some(secs);
}

/// Reads a provider key from the platform key store, by the name a `storedKey` gives.
pub type KeyStoreRead = fn(&str) -> Result<String, String>;

static KEY_STORE: OnceLock<KeyStoreRead> = OnceLock::new();

/// Sets the key store reader that `storedKey` accounts read through. It is set once per process;
/// a second call keeps the first.
pub fn install_key_store(read: KeyStoreRead) {
    let _ = KEY_STORE.set(read);
}

pub(crate) fn timeout_secs() -> u64 {
    if let Some(secs) = *TIMEOUT_SECS.read().unwrap_or_else(PoisonError::into_inner) {
        return secs;
    }
    let table: toml::Table = toml::from_str(TIMEOUT_DEFAULTS).expect("credential timeout defaults");
    u64::try_from(
        table["credentialTimeoutSecs"]
            .as_integer()
            .expect("credentialTimeoutSecs"),
    )
    .expect("credentialTimeoutSecs")
}

async fn run_command(who: &str, command: &[String], format: CredentialFormat) -> Result<String> {
    let output = run_argv(who, command).await?;
    let stdout =
        String::from_utf8(output.stdout).context("credential command output is not UTF-8")?;
    let key = stdout.trim();
    match format {
        CredentialFormat::Key => {
            if key.is_empty() {
                bail!("credential command for {who} printed no key");
            }
            Ok(key.to_owned())
        }
        CredentialFormat::ClaudeCodeOauth => imported_login::access_token(who, key),
    }
}

/// Runs a credential command and returns its output once it exits zero.
async fn run_argv(who: &str, command: &[String]) -> Result<std::process::Output> {
    let Some((program, args)) = command.split_first() else {
        bail!("{who} has an empty credential_command");
    };
    let secs = timeout_secs();
    let child = Command::new(program)
        .args(args)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("running credential command for {who}"))?;
    // The child is owned by this future. Dropping the wait, or the timeout firing, drops it, and
    // `kill_on_drop` stops the process instead of leaving it running.
    let output = match tokio::time::timeout(Duration::from_secs(secs), child.wait_with_output())
        .await
    {
        Ok(result) => result.with_context(|| format!("running credential command for {who}"))?,
        Err(_elapsed) => {
            bail!("credential command for {who} timed out after {secs}s")
        }
    };
    if !output.status.success() {
        bail!(
            "credential command for {who} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output)
}

fn who(id: &str, account: Option<&str>) -> String {
    match (id.is_empty(), account) {
        (true, Some(label)) => format!("account '{label}'"),
        (true, None) => "provider key".to_string(),
        (false, Some(label)) => format!("model '{id}' via account '{label}'"),
        (false, None) => format!("model '{id}'"),
    }
}

/// A cached key and the instant it stops being usable. The key is a secret, so this never derives
/// `Debug`.
struct Entry {
    key: String,
    expires_at: Instant,
}

/// Keyed by provider, then model id, then account label (`""` for the row's own credential);
/// lookups probe with borrowed strings.
type Cache = HashMap<String, HashMap<String, HashMap<String, Entry>>>;

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

/// A panic while the lock is held cannot leave the map half-written, since each operation is one
/// insert or remove, so a poisoned lock is still safe to use.
fn cache() -> MutexGuard<'static, Cache> {
    CACHE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The run's key for each provider id, set from `--api-key`. One process is one run, so it is never
/// written to a file.
static RUNTIME_KEYS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);

/// Sets the key `api_key_for` returns for `provider`, ahead of every credential source.
pub fn set_runtime_key(provider: &str, key: &str) {
    runtime_keys().insert(provider.to_owned(), key.to_owned());
}

/// Removes the key `set_runtime_key` set for `provider` and returns it, so a caller that set a trial key
/// can set the earlier one back.
pub fn remove_runtime_key(provider: &str) -> Option<String> {
    runtime_keys().remove(provider)
}

fn runtime_key(provider: &str) -> Option<String> {
    runtime_keys().get(provider).cloned()
}

fn runtime_keys() -> MutexGuard<'static, HashMap<String, String>> {
    RUNTIME_KEYS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lookup(provider: &str, model: &str, source: &Source<'_>) -> Option<String> {
    let map = cache();
    let entry = map
        .get(provider)?
        .get(model)?
        .get(source.account().unwrap_or(""))?;
    (Instant::now() < entry.expires_at).then(|| entry.key.clone())
}

fn store(provider: &str, model: &str, source: &Source<'_>, ttl_secs: u32, key: &str) {
    let entry = Entry {
        key: key.to_owned(),
        expires_at: Instant::now() + Duration::from_secs(u64::from(ttl_secs)),
    };
    cache()
        .entry(provider.to_owned())
        .or_default()
        .entry(model.to_owned())
        .or_default()
        .insert(source.account().unwrap_or("").to_owned(), entry);
}

