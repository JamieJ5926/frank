//! Source: earlier Frank cd5a1377ec8: crates/frank-modes/src/accounts.rs
//! `frank accounts`: the accounts from `accounts.toml` and the `authDir` files, each with its label, provider,
//! credential source and whether its credential reads. It prints no key material. Each account's
//! credential is probed once and the key is dropped unprinted; a probe that fails is reported as
//! `unreadable` and its error text is not printed, because a failed credential command's stderr can
//! carry anything it was given.
//! `set` and `rm` edit `accounts.toml` through the loader's parse and print no credential.

use crate::provider_admin::{self, KeyStore, ListFailure, SystemKeyStore};
use crate::provider_models::{self, FetchedModel};
use anyhow::{Context, Result, bail};
use frank_ai::accounts::{AccountCredential, AccountRow, AccountsFile};
use frank_ai::catalog::{self, AuthKind, ModelRow, ProviderRow};
use frank_ai::oauth::login::checked_label;
use frank_ai::retry::credential_error;
use frank_archive::accounts;
use frank_runtime::runtime::setup::Setup;
use frank_tui::table::{self, Align};
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;
use toml_edit::{DocumentMut, ImDocument, Item, Key, RawString, Table, TableLike, Value};

pub use crate::provider_admin::OnExisting;
pub(crate) use report::preset;
pub use report::{run, text};

mod report;

/// The home directory the provider descriptors live under: `<home>/.frank/providers.d`.
pub fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .context("HOME is not set")
}

/// `frank provider add`: stores `key` for the provider `name`. A shipped provider takes its base URL
/// and account label from its `[[providers]]` row; `base_url` overrides the URL. The key goes into
/// the keychain, then the descriptor the Providers tab reads, then the `[accounts.<label>]` row that
/// reads the key back. Every conflict is checked, and the model list fetched, before the first write,
/// so a refused request or a key the provider refuses leaves no key, descriptor or row behind. The
/// chat's `/add-provider`, `frank provider add` and the sign-ins (`frank login <id>`, `/login`) call
/// this, so this is the one path that writes a provider key.
/// `on_existing` says what a provider that already has a descriptor does. `fetch` says whether the
/// provider's model list is fetched into `models.toml`, under `accounts.modelFetchTimeoutSecs`.
/// Returns the result line.
pub fn add(
    setup: &Setup,
    name: &str,
    base_url: Option<&str>,
    key: &str,
    on_existing: OnExisting,
    fetch: bool,
) -> Result<String> {
    let keys = SystemKeyStore;
    add_with(
        &setup.agent_dir,
        &home_dir()?,
        &keys,
        name,
        None,
        base_url,
        key,
        on_existing,
        fetch.then(|| model_fetch_timeout(setup)),
    )
}

/// `frank login <id> --label <label>` for an `apiKey` provider: [`add`] for one more key of the
/// provider, under the account `label`. The provider's other keys and rows are left alone; a label
/// that already has a key gets the new one in its place.
pub fn add_labelled(
    setup: &Setup,
    name: &str,
    label: &str,
    base_url: Option<&str>,
    key: &str,
    fetch: bool,
) -> Result<String> {
    let keys = SystemKeyStore;
    add_with(
        &setup.agent_dir,
        &home_dir()?,
        &keys,
        name,
        Some(label),
        base_url,
        key,
        OnExisting::Replace,
        fetch.then(|| model_fetch_timeout(setup)),
    )
}

/// Where the key of a labelled account is stored.
pub struct LabelledKey {
    /// The account name in the key store.
    pub key_env: String,
    /// Whether `accounts.toml` already has the row, so a login replaces its key.
    pub exists: bool,
}

/// The account a key of the provider `slug` goes to when no label names one.
fn default_account(agent_dir: &Path, slug: &str) -> Result<String> {
    Ok(catalog::providers(agent_dir)?
        .iter()
        .find(|row| row.id == slug)
        .map_or_else(|| slug.to_owned(), |row| row.account_label().to_owned()))
}

/// Labels that differ only in case name one account. Fails when `label` has no row in `file` but is
/// another case of a row's label, or of the provider's default account `default`. `takes_label` says
/// whether the refused command has `--label`: `provider add`, `/add-provider` and a login without one
/// write the default account.
fn check_label_case(
    path: &Path,
    file: &AccountsFile,
    default: &str,
    label: &str,
    takes_label: bool,
) -> Result<()> {
    if file.accounts.iter().any(|row| row.label == label) {
        return Ok(());
    }
    let lower = label.to_lowercase();
    let existing = file
        .accounts
        .iter()
        .map(|row| row.label.as_str())
        .chain([default])
        .find(|other| *other != label && other.to_lowercase() == lower);
    if let Some(existing) = existing {
        let way_out = if takes_label {
            format!("pass --label {existing} for that account, or another name")
        } else {
            format!("run `frank accounts rm {existing}` to remove that row, then run this again")
        };
        bail!(
            "account '{label}' differs only in case from account '{existing}' in {}; {way_out}",
            path.display()
        );
    }
    Ok(())
}

/// The keychain name of the key `label` of the provider `slug` stores under when no row names one: the
/// provider's own name for its default account, else the name of the labelled key.
fn default_key_env(slug: &str, label: &str, default: &str) -> String {
    if label == default {
        provider_admin::key_env_for(slug)
    } else {
        provider_admin::labelled_key_env(slug, label)
    }
}

/// The stored key that `frank login <provider> --label <label>` writes. A row that is there keeps the
/// name it reads its key by, however it was added. A new row takes a name made from the provider and
/// the label, or the provider's own name when `label` is the provider's default account. Fails, with
/// nothing written, when the label is another case of an account, when the row is another provider's,
/// when its credential is not a stored key, or when another row reads the same key.
pub fn labelled_key(agent_dir: &Path, provider: &str, label: &str) -> Result<LabelledKey> {
    let label = checked_label(label)?;
    let slug = provider_admin::provider_slug(provider);
    let path = accounts::file_path(agent_dir)?;
    let file = parse_rows(&path, &read_accounts(&path)?)?;
    let default = default_account(agent_dir, &slug)?;
    check_label_case(&path, &file, &default, &label, true)?;
    let row = file.accounts.iter().find(|row| row.label == label);
    let key_env = match row {
        Some(row) if row.provider != slug => bail!(
            "account '{label}' in {} belongs to {}; pass --label with another name",
            path.display(),
            row.provider
        ),
        Some(row) => {
            let stored: Option<String> = match &row.credential {
                AccountCredential::Stored { account } => Some(account.clone()),
                // An older add wrote the `security` argv, which names the key fourth.
                AccountCredential::Command { argv, .. } => argv
                    .get(3)
                    .filter(|name| accounts::check_key_account(agent_dir, &label, name).is_ok())
                    .cloned(),
                // A key read from the environment holds no keychain item, so a stored key takes the name a new row would.
                AccountCredential::Env { .. } => Some(default_key_env(&slug, &label, &default)),
                AccountCredential::LoginFile { .. } | AccountCredential::Oauth { .. } => None,
            };
            stored.with_context(|| {
                format!(
                    "account '{label}' in {} does not read a stored key; pass --label with another name",
                    path.display()
                )
            })?
        }
        None => default_key_env(&slug, &label, &default),
    };
    if accounts::key_used_elsewhere(agent_dir, &label, &key_env)? {
        bail!(
            "account '{label}' would share the stored key {key_env} with another account in {}; pass --label with another name",
            path.display()
        );
    }
    Ok(LabelledKey {
        key_env,
        exists: row.is_some(),
    })
}

/// The model-list fetch timeout: `accounts.modelFetchTimeoutSecs`.
fn model_fetch_timeout(setup: &Setup) -> Duration {
    Duration::from_secs(
        setup
            .global_only
            .settings
            .get::<frank_settings::providers::AccountsSettings>()
            .model_fetch_timeout_secs
            .get(),
    )
}

/// [`add`] with the key store and the home directory passed in: the key goes to `keys` and the
/// descriptor to `<home>/.frank/providers.d`. A test runs the owner on a memory store and a scratch
/// home through this. `label` names the account of a further key; `None` is the provider's default
/// account. `fetch` is the model-list fetch timeout, or `None` to write no model rows.
// The nine arguments are the dirs, the key store, the request and the fetch choice.
#[allow(clippy::too_many_arguments)]
pub(crate) fn add_with(
    agent_dir: &Path,
    home: &Path,
    keys: &dyn KeyStore,
    name: &str,
    label: Option<&str>,
    base_url: Option<&str>,
    key: &str,
    on_existing: OnExisting,
    fetch: Option<Duration>,
) -> Result<String> {
    let slug = provider_admin::provider_slug(name);
    let shipped = catalog::providers(agent_dir)?
        .into_iter()
        .find(|row| row.id == slug);
    let default_label = account_default_label(&slug, shipped.as_ref())?;
    let provider_key = provider_admin::key_env_for(&slug);
    let further = label.is_some();
    // A further key goes to the endpoint the provider was added with, before the catalog's.
    let (label, key_env, added_endpoint) = match label {
        Some(label) => {
            if base_url.is_some() {
                bail!(
                    "--base-url does not go with --label: a further key uses the base URL {slug} already has. To change it, run `frank login {slug} --base-url URL --key-from-stdin`, which replaces the provider's own key"
                );
            }
            (
                label.to_owned(),
                labelled_key(agent_dir, &slug, label)?.key_env,
                provider_admin::descriptors(home)
                    .0
                    .into_iter()
                    .find(|descriptor| descriptor.name == slug)
                    .map(|descriptor| descriptor.endpoint),
            )
        }
        None => {
            let path = accounts::file_path(agent_dir)?;
            let file = parse_rows(&path, &read_accounts(&path)?)?;
            check_label_case(&path, &file, &default_label, &default_label, false)?;
            (default_label, provider_key.clone(), None)
        }
    };
    let endpoint = base_url
        .map(str::to_owned)
        .or(added_endpoint)
        .or_else(|| shipped.as_ref().and_then(|row| row.base_url.clone()))
        .with_context(|| {
            if further {
                format!(
                    "{slug} has no base URL; run `frank login {slug} --base-url URL --key-from-stdin` without --label first"
                )
            } else {
                format!("{slug} has no base URL in the catalog; pass --base-url URL")
            }
        })?;
    accounts::check_key_account(agent_dir, &label, &key_env)?;
    if on_existing == OnExisting::Refuse {
        provider_admin::refuse_existing(home, &slug).map_err(anyhow::Error::msg)?;
    }
    let api = shipped.as_ref().and_then(|row| row.api.as_deref());
    let list = fetch
        .map(|timeout| {
            fetch_models(&slug, api, &endpoint, key, timeout, |status| {
                format!("{slug} refused the key (HTTP {status}); nothing was saved. Check the key you entered, then run the same command again.")
            })
        })
        .transpose()?;
    if key_env == provider_key {
        provider_admin::add_provider(home, keys, name, &endpoint, key, on_existing)
            .map_err(anyhow::Error::msg)?;
    } else {
        // The descriptor names the provider's own key, so a further key leaves it as it is.
        keys.set(&key_env, key).map_err(anyhow::Error::msg)?;
    }
    let path = accounts::upsert_key_account(agent_dir, &label, &slug, &key_env)?;
    let result = format!(
        "provider {slug}: key in keychain (service frank, account {key_env}); account row '{label}' in {}",
        path.display()
    );
    Ok(with_models(
        agent_dir, &slug, &endpoint, &label, list, result,
    ))
}

/// The account label a key of the provider `slug` takes when no label names one: the catalog row's
/// account for a shipped provider, else the provider's own name.
fn account_default_label(slug: &str, shipped: Option<&ProviderRow>) -> Result<String> {
    Ok(match shipped {
        Some(row) => match row.auth {
            AuthKind::ApiKey => row.account_label().to_owned(),
            AuthKind::None => bail!("{slug} needs no key; its catalog rows name its base URL"),
            // A login provider with a key page takes a key too, under its own account label.
            AuthKind::OAuth | AuthKind::Device if row.key_page.is_some() => {
                row.account_label().to_owned()
            }
            AuthKind::OAuth | AuthKind::Device => {
                bail!("{slug} signs in with a login, not a key; run `frank login {slug}`")
            }
        },
        None => slug.to_owned(),
    })
}

/// A provider's answer to the model-list fetch, held until its rows are written.
struct ModelList {
    shipped: provider_models::ShippedRow,
    /// The listed models, or the reason there is no list.
    models: Result<Vec<FetchedModel>, String>,
}

/// Fetches the model list of the provider `slug` from `endpoint` with `key`, before anything is saved.
/// A key the provider refuses is a credential error, whose message `refused` writes from the HTTP
/// status. Any other failure is kept in the list, for the notice [`write_models`] returns.
fn fetch_models(
    slug: &str,
    api: Option<&str>,
    endpoint: &str,
    key: &str,
    timeout: Duration,
    refused: impl FnOnce(u16) -> String,
) -> Result<ModelList> {
    let shipped = provider_models::ShippedRow::load(slug, api)?;
    let models = match provider_models::fetch(&shipped, endpoint, key, timeout) {
        Ok(models) => Ok(models),
        Err(ListFailure::KeyRefused(status)) => {
            return Err(credential_error(anyhow::Error::msg(refused(status))));
        }
        Err(ListFailure::Other(reason)) => Err(reason),
    };
    Ok(ModelList { shipped, models })
}

/// Writes the rows of `list` into `models.toml` and returns the line that counts them, or the notice
/// that says why there are none.
fn write_models(
    agent_dir: &Path,
    slug: &str,
    endpoint: &str,
    label: &str,
    list: ModelList,
) -> String {
    let ModelList { shipped, models } = list;
    let written = models.and_then(|models| {
        provider_models::write(agent_dir, slug, &shipped, endpoint, label, &models)
    });
    match written {
        Ok(written) => format!(
            "provider {slug}: {} model rows written to models.toml ({} already present, {} incomplete)",
            written.added, written.present, written.incomplete
        ),
        Err(reason) => provider_models::notice(slug, &reason),
    }
}

/// Writes the rows of `list` and appends the line about them to `result`. Without a list, when the
/// fetch is off, the result is returned as it is.
fn with_models(
    agent_dir: &Path,
    slug: &str,
    endpoint: &str,
    label: &str,
    list: Option<ModelList>,
    result: String,
) -> String {
    match list {
        Some(list) => format!(
            "{result}\n{}",
            write_models(agent_dir, slug, endpoint, label, list)
        ),
        None => result,
    }
}

/// `frank login <id> --key-env VAR` for an `apiKey` provider: the key stays in the environment variable
/// `VAR`, and the `[accounts.<label>]` row reads it on every request. Nothing is written to the OS key
/// store. A provider the catalog does not list and no descriptor names gets its descriptor from `base_url`, which is
/// then the only place its base URL is kept; any other provider's descriptor is left as it is. A stored key the row
/// held before is deleted from the OS key store once the row reads `VAR`, unless another row still names it. `key` is
/// the value `read_key` took from `VAR`, for the model-list fetch when `fetch` is set. `base_url` names the endpoint
/// for that fetch, else the provider's own. The fetch runs before the first write, so a key the provider refuses
/// changes nothing.
pub fn add_env(
    setup: &Setup,
    name: &str,
    label: Option<&str>,
    base_url: Option<&str>,
    var: &str,
    key: &str,
    fetch: bool,
) -> Result<String> {
    let home = home_dir()?;
    let slug = provider_admin::provider_slug(name);
    let shipped = catalog::providers(&setup.agent_dir)?
        .into_iter()
        .find(|row| row.id == slug);
    let default_label = account_default_label(&slug, shipped.as_ref())?;
    let path = accounts::file_path(&setup.agent_dir)?;
    let file = parse_rows(&path, &read_accounts(&path)?)?;
    let label = match label {
        Some(label) => {
            let label = checked_label(label)?;
            check_label_case(&path, &file, &default_label, &label, true)?;
            if let Some(row) = file.accounts.iter().find(|row| row.label == label)
                && row.provider != slug
            {
                bail!(
                    "account '{label}' in {} belongs to {}; pass --label with another name",
                    path.display(),
                    row.provider
                );
            }
            label
        }
        None => {
            check_label_case(&path, &file, &default_label, &default_label, false)?;
            default_label
        }
    };
    let added_endpoint = provider_admin::descriptors(&home)
        .0
        .into_iter()
        .find(|descriptor| descriptor.name == slug)
        .map(|descriptor| descriptor.endpoint);
    // A provider the catalog does not list and no descriptor names gets one from its base URL, as a stored key does.
    let undescribed = shipped.is_none() && added_endpoint.is_none();
    let endpoint = base_url
        .map(str::to_owned)
        .or(added_endpoint)
        .or_else(|| shipped.as_ref().and_then(|row| row.base_url.clone()))
        .with_context(|| format!("{slug} has no base URL in the catalog; pass --base-url URL"))?;
    let api = shipped.as_ref().and_then(|row| row.api.as_deref());
    let list = fetch
        .then(|| {
            fetch_models(&slug, api, &endpoint, key, model_fetch_timeout(setup), |status| {
                format!("{slug} refused the key (HTTP {status}); nothing was saved. Check the key in {var}, then run the same command again.")
            })
        })
        .transpose()?;
    // The key a row stored is read before the row switches to the variable, and deleted once it has.
    let replaced_key = stored_key_of_label(&setup.agent_dir, &label)?;
    let (path, replaced) = accounts::upsert_env_account(&setup.agent_dir, &label, &slug, var)?;
    if let Some(base) = base_url
        && undescribed
    {
        provider_admin::add_env_descriptor(&home, &slug, base).map_err(anyhow::Error::msg)?;
    }
    let replaced = replaced.map(|field| format!(", replacing its {field}")).unwrap_or_default();
    let mut result = format!(
        "provider {slug}: key read from {var}; account row '{label}' in {}{replaced}",
        path.display()
    );
    if let Some(old) = replaced_key
        && !key_read_elsewhere(&setup.agent_dir, &[&label], &old)?
    {
        result.push_str(&format!("; {}", delete_key(&old)?));
    }
    Ok(with_models(
        &setup.agent_dir,
        &slug,
        &endpoint,
        &label,
        list,
        result,
    ))
}

/// Fails, before a pasted key is read, when this computer has no OS key store to keep it in. The
/// message names the variable the key can be set in instead, and the `frank login --key-env` or
/// `frank provider add --key-env` run that reads it. Any other key store state is left to the write
/// that follows.
pub fn check_pasted_key_store(agent_dir: &Path, provider: &str) -> Result<()> {
    match frank_config::keychain::store_name() {
        Ok(_) => Ok(()),
        Err(error @ frank_config::keychain::KeyStoreError::NoStore { .. }) => {
            let slug = provider_admin::provider_slug(provider);
            let listed = catalog::providers(agent_dir)?
                .into_iter()
                .find(|row| row.id == slug);
            let var = listed
                .as_ref()
                .and_then(|row| row.credential_env.clone())
                .unwrap_or_else(|| provider_admin::key_env_for(&slug));
            let run = match listed {
                Some(_) => format!("frank login {slug} --key-env {var}"),
                None => format!("frank provider add {slug} --base-url URL --key-env {var}"),
            };
            bail!(
                "this computer has nowhere safe to keep a pasted key ({error}). Set {var} to the key in your shell and run `{run}`"
            )
        }
        Err(_) => Ok(()),
    }
}

/// The key store item the `[accounts.<label>]` row stores its key in (`storedKey`, or the keychain argv an older add
/// wrote). `None` for a row that stores none, and when no row has the label.
fn stored_key_of_label(agent_dir: &Path, label: &str) -> Result<Option<String>> {
    let path = accounts::file_path(agent_dir)?;
    let raw = read_accounts(&path)?;
    let (_, _, doc) = parse_accounts(&path, &raw)?;
    Ok(account_rows(&doc)
        .find(|(row_label, _)| *row_label == label)
        .and_then(|(_, row)| stored_key(agent_dir, label, row)))
}

/// The environment variable the `[accounts.<label>]` row reads its key from, when the row is a `keyEnv`
/// row. `None` for every other row and when no row has the label.
fn env_var_of(agent_dir: &Path, label: &str) -> Result<Option<String>> {
    let path = accounts::file_path(agent_dir)?;
    let file = parse_rows(&path, &read_accounts(&path)?)?;
    Ok(file
        .accounts
        .iter()
        .find(|row| row.label == label)
        .and_then(|row| match &row.credential {
            AccountCredential::Env { var } => Some(var.clone()),
            _ => None,
        }))
}

/// Reads the key `frank provider add` and `frank login <id>` store: from stdin when `from_stdin` is
/// set, else from the environment variable `key_env`. The clap arguments make the two exclusive. The
/// key is trimmed and returned; it is never printed.
pub fn read_key(from_stdin: bool, key_env: Option<&str>) -> Result<String> {
    let key = match (from_stdin, key_env) {
        (true, None) => {
            let mut key = String::new();
            std::io::stdin()
                .read_to_string(&mut key)
                .context("reading the key from stdin")?;
            key
        }
        (false, Some(var)) => {
            let value = std::env::var_os(var)
                .with_context(|| format!("environment variable {var} is not set"))?;
            value
                .into_string()
                .map_err(|_| anyhow::anyhow!("environment variable {var} is not valid UTF-8"))?
        }
        _ => bail!("give the key with --key-from-stdin or --key-env VAR"),
    };
    let key = key.trim();
    if key.is_empty() {
        bail!("the key is empty");
    }
    Ok(key.to_owned())
}

/// The labels of the account rows that name `row`'s provider or its key account, in file order. The
/// account column of `frank provider list`, the `/login` rows and `frank login` read it from here.
pub fn account_labels(rows: &[AccountRow], row: &ProviderRow) -> Vec<String> {
    let label = row.account_label();
    rows.iter()
        .filter(|account| account.provider == row.id || account.label == label)
        .map(|account| account.label.clone())
        .collect()
}

/// One provider row shared by `frank provider list`, the sign-in rows and `frank login <id>`: a shipped
/// `[[providers]]` row, or a provider `frank provider add` made (`added`).
pub struct ProviderEntry {
    pub row: ProviderRow,
    pub added: bool,
}

/// The provider rows: every `[[providers]]` row of the catalog in catalog order (shipped, then the
/// user's `models.toml`), then one apiKey row per descriptor under `<home>/.frank/providers.d` whose
/// name no catalog row takes. The second value is a warning for each descriptor file that does not
/// load; the caller decides where it is shown.
pub fn provider_entries(
    agent_dir: &Path,
    home: &Path,
) -> Result<(Vec<ProviderEntry>, Vec<String>)> {
    let mut entries: Vec<ProviderEntry> = catalog::providers(agent_dir)?
        .into_iter()
        .map(|row| ProviderEntry { row, added: false })
        .collect();
    let (descriptors, warnings) = provider_admin::descriptors(home);
    for descriptor in descriptors {
        // A shipped row keeps its id: the descriptor of a shipped provider is its key, not a new row.
        if entries.iter().any(|entry| entry.row.id == descriptor.name) {
            continue;
        }
        entries.push(ProviderEntry {
            row: ProviderRow {
                id: descriptor.name,
                auth: AuthKind::ApiKey,
                base_url: Some(descriptor.endpoint),
                api: Some("openai-completions".to_owned()),
                key_account: None,
                default_model: None,
                balance: None,
                credential_env: None,
                title: None,
                key_page: None,
                kind: frank_ai::catalog::ProviderKind::Unknown,
            },
            added: true,
        });
    }
    Ok((entries, warnings))
}

/// The text a provider row shows for its id: `(added)` marks a provider `frank provider add` made.
pub fn row_label(id: &str, added: bool) -> String {
    if added {
        format!("{id} (added)")
    } else {
        id.to_owned()
    }
}

/// `frank provider rm`: removes the provider's `accounts.toml` row, its descriptor and its key in the
/// login keychain, then every other row of the provider that reads a stored key, with that key. A key
/// that a remaining row or another provider uses stays, and so does a row with a credential of its
/// own. The result says whether each key was deleted.
pub fn remove(setup: &Setup, name: &str) -> Result<String> {
    let slug = provider_admin::provider_slug(name);
    let key_env = provider_admin::key_env_for(&slug);
    let shipped = catalog::providers(&setup.agent_dir)?
        .into_iter()
        .find(|row| row.id == slug);
    let label = match &shipped {
        Some(row) => match row.auth {
            AuthKind::ApiKey => row.account_label().to_owned(),
            AuthKind::None | AuthKind::OAuth | AuthKind::Device => {
                bail!("{slug} has no key account to remove; `frank login` owns its login")
            }
        },
        None => slug.clone(),
    };
    // An environment row holds no key store item, so the key store is not touched for it.
    let env_var = env_var_of(&setup.agent_dir, &label)?;
    // The account row goes first: it refuses a foreign credential before anything else is written.
    let account = accounts::remove_account(&setup.agent_dir, &label, &key_env)?;
    let further = remove_further_rows(&setup.agent_dir, &slug, &key_env)?;
    let key = if let Some(var) = &env_var {
        format!("key {var} is read from the environment, nothing stored")
    } else if key_read_elsewhere(&setup.agent_dir, &[&label], &key_env)? {
        format!("key {key_env} kept, another account row still uses it")
    } else {
        delete_key(&key_env)?
    };
    let descriptor =
        provider_admin::remove_provider(&home_dir()?, &slug).map_err(anyhow::Error::msg)?;
    let models = setup.agent_dir.join(catalog::USER_MODELS_FILE);
    let _lock = frank_config::model_verbs::lock(&models).map_err(anyhow::Error::msg)?;
    let fetched = frank_config::model_row::remove_fetched_catalog(&models, &slug)
        .map_err(anyhow::Error::msg)?;
    if !account && !descriptor && fetched == 0 && !further.removed {
        bail!("provider {slug}: no account row '{label}' and no descriptor");
    }
    let mut result = format!(
        "provider {slug}: removed account row '{label}' ({}) and descriptor ({}); {key}, fetched model rows removed: {fetched}",
        if account { "removed" } else { "none" },
        if descriptor { "removed" } else { "none" },
    );
    for line in further.lines {
        result.push('\n');
        result.push_str(&line);
    }
    Ok(result)
}

/// What `provider rm` did with the provider's other account rows: one line per row, and whether
/// any was removed.
struct FurtherRows {
    lines: Vec<String>,
    removed: bool,
}

/// Removes every row of the provider `slug` that reads a stored key, deleting that key first, so a
/// key that fails to delete leaves its row and `provider rm` can be run again. A row with another
/// credential stays. The provider's own key `key_env` is left to the caller.
fn remove_further_rows(agent_dir: &Path, slug: &str, key_env: &str) -> Result<FurtherRows> {
    let path = accounts::file_path(agent_dir)?;
    let raw = read_accounts(&path)?;
    let (_, _, doc) = parse_accounts(&path, &raw)?;
    let mut stored = Vec::new();
    let mut lines = Vec::new();
    for (label, row) in account_rows(&doc) {
        if row.get("provider").and_then(Item::as_str) != Some(slug) {
            continue;
        }
        match stored_key(agent_dir, label, row) {
            Some(key) => stored.push((label, key)),
            None => lines.push(format!(
                "account row '{label}' left in place: it does not read a stored key"
            )),
        }
    }
    let going: Vec<&str> = stored.iter().map(|(label, _)| *label).collect();
    let mut deleted: Vec<&str> = Vec::new();
    for (label, key) in &stored {
        // A file that cannot be written back fails here, before the key goes.
        delete_row(&path, label, true)?;
        let fate = if key == key_env {
            format!("it read the provider's key {key}")
        } else if deleted.contains(&key.as_str()) {
            format!("it read the key {key}, deleted above")
        } else if let Some(owner) = key_owner(agent_dir, key)? {
            format!("key {key} kept, it is the key of provider {owner}")
        } else if key_read_elsewhere(agent_dir, &going, key)? {
            format!("key {key} kept, another account row still uses it")
        } else {
            deleted.push(key);
            delete_key(key)?
        };
        delete_row(&path, label, false)?;
        lines.push(format!("account row '{label}' removed; {fate}"));
    }
    Ok(FurtherRows {
        lines,
        removed: !stored.is_empty(),
    })
}

/// The `accounts.<label>` rows of the document, however each is written.
fn account_rows<'a>(
    doc: &'a ImDocument<&str>,
) -> impl Iterator<Item = (&'a str, &'a dyn TableLike)> {
    doc.as_table()
        .get("accounts")
        .and_then(Item::as_table_like)
        .into_iter()
        .flat_map(|rows| rows.iter())
        .filter_map(|(label, item)| Some((label, item.as_table_like()?)))
}

/// The key store account that the row `label` reads: its `storedKey`, or the name in the `security`
/// argv an older add wrote. `None` for a credential of the person's own.
fn stored_key(agent_dir: &Path, label: &str, row: &dyn TableLike) -> Option<String> {
    if let Some(key) = row.get("storedKey").and_then(Item::as_str) {
        return Some(key.to_owned());
    }
    let name = row
        .get("credentialCommand")
        .and_then(Item::as_array)?
        .get(3)?
        .as_str()?;
    accounts::check_key_account(agent_dir, label, name)
        .is_ok()
        .then(|| name.to_owned())
}

/// Whether a row not listed in `except` names the key `key`, as its `storedKey` or as a word of its
/// credential command.
fn key_read_elsewhere(agent_dir: &Path, except: &[&str], key: &str) -> Result<bool> {
    let path = accounts::file_path(agent_dir)?;
    let raw = read_accounts(&path)?;
    let (_, _, doc) = parse_accounts(&path, &raw)?;
    Ok(account_rows(&doc)
        .filter(|(label, _)| !except.contains(label))
        .any(|(_, row)| {
            row.get("storedKey").and_then(Item::as_str) == Some(key)
                || row
                    .get("credentialCommand")
                    .and_then(Item::as_array)
                    .is_some_and(|argv| argv.iter().any(|word| word.as_str() == Some(key)))
        }))
}

/// The provider that takes a key and whose own key is `key`: a catalog provider or an added one.
/// `frank provider rm` deletes such a key.
fn key_owner(agent_dir: &Path, key: &str) -> Result<Option<String>> {
    // The load error is not printed: it can quote a line of models.toml that holds a key.
    let shipped = catalog::providers(agent_dir).map_err(|_| {
        anyhow::anyhow!("models.toml does not load, so whose key {key} is cannot be told")
    })?;
    if let Some(row) = shipped
        .into_iter()
        .find(|row| row.auth == AuthKind::ApiKey && provider_admin::key_env_for(&row.id) == key)
    {
        return Ok(Some(row.id));
    }
    Ok(provider_admin::descriptors(&home_dir()?)
        .0
        .into_iter()
        .find(|descriptor| descriptor.key_env == key)
        .map(|descriptor| descriptor.name))
}

/// Deletes the key `key` from the OS key store, and says whether it was there.
fn delete_key(key: &str) -> Result<String> {
    let store = frank_config::keychain::store_name().map_err(anyhow::Error::msg)?;
    Ok(if SystemKeyStore.delete(key).map_err(anyhow::Error::msg)? {
        format!("key {key} deleted from {store}")
    } else {
        format!("key {key} not found in {store}")
    })
}

/// `frank provider models`: fetches the model list of the provider `name` with its stored key and
/// writes the rows it does not already have into `models.toml`. The key is read from the keychain and
/// never printed. Returns the result line. A key the provider refuses is an error; any other failed
/// fetch returns its notice.
pub fn models(setup: &Setup, name: &str) -> Result<String> {
    let slug = provider_admin::provider_slug(name);
    let home = home_dir()?;
    let (entries, _warnings) = provider_entries(&setup.agent_dir, &home)?;
    let (descriptors, _) = provider_admin::descriptors(&home);
    let Some(entry) = entries.into_iter().find(|entry| entry.row.id == slug) else {
        bail!("unknown provider {slug}");
    };
    let label = if entry.added {
        slug.clone()
    } else {
        entry.row.account_label().to_owned()
    };
    let keys = SystemKeyStore;
    match entry.row.auth {
        AuthKind::ApiKey => {}
        AuthKind::None => bail!("{slug} needs no key; its catalog rows name its base URL"),
        AuthKind::OAuth | AuthKind::Device => {
            bail!("{slug} signs in with a login, not a key; `frank login {slug}` owns it")
        }
    }
    let env_var = env_var_of(&setup.agent_dir, &label)?;
    let key = match &env_var {
        Some(var) => read_key(false, Some(var))?,
        None => {
            let key_env = provider_admin::key_env_for(&slug);
            let Some(key) = keys.get(&key_env).map_err(anyhow::Error::msg)? else {
                bail!("no key stored for {slug}; run frank provider add {slug} first");
            };
            key
        }
    };
    let endpoint: String = descriptors
        .into_iter()
        .find(|descriptor| descriptor.name == slug)
        .map(|descriptor| descriptor.endpoint)
        .or_else(|| entry.row.base_url.clone())
        .with_context(|| format!("{slug} has no base URL in the catalog; pass --base-url URL"))?;
    let api = entry.row.api.as_deref();
    let timeout = model_fetch_timeout(setup);
    let list = fetch_models(&slug, api, &endpoint, &key, timeout, |status| {
        let next = match &env_var {
            Some(var) => format!("Check the key in {var}, then run the same command again."),
            None => format!("Replace the stored key with `frank login {slug} --key-from-stdin`."),
        };
        format!("{slug} refused the key (HTTP {status}); nothing was saved. {next}")
    })?;
    Ok(write_models(
        &setup.agent_dir,
        &slug,
        &endpoint,
        &label,
        list,
    ))
}

/// `frank provider list`: every shipped provider, then each provider `frank provider add` made (marked
/// `(added)`), with how it authenticates, its base URL, and whether its account row exists.
pub fn list(setup: &Setup) -> Result<String> {
    let auth_dir = accounts::auth_dir(setup.global_only.settings.auth_dir.as_deref());
    let file = accounts::load(&setup.agent_dir, auth_dir)?.file;
    let names = accounts::account_names(&setup.agent_dir);
    let (entries, warnings) = provider_entries(&setup.agent_dir, &home_dir()?)?;
    for warning in warnings {
        eprintln!("frank: {warning}");
    }
    let mut table = vec![
        ["provider", "auth", "base url", "account"]
            .map(str::to_owned)
            .to_vec(),
    ];
    for entry in entries {
        let row = &entry.row;
        let labels = account_labels(&file.accounts, row);
        let account = if labels.is_empty() {
            "none".to_owned()
        } else {
            labels
                .iter()
                .map(|label| accounts::shown_account(&names, label))
                .collect::<Vec<_>>()
                .join(",")
        };
        table.push(vec![
            row_label(&row.id, entry.added),
            auth_name(row.auth).to_owned(),
            row.base_url.clone().unwrap_or_else(|| "unset".to_owned()),
            account,
        ]);
    }
    Ok(table::lines(&table, &[Align::Left; 4]).join("\n") + "\n")
}

fn auth_name(auth: AuthKind) -> &'static str {
    match auth {
        AuthKind::None => "none",
        AuthKind::ApiKey => "apiKey",
        AuthKind::OAuth => "oauth",
        AuthKind::Device => "device",
    }
}

/// The credential `frank accounts set` gives a row: the argv that prints its key, or the OAuth store
/// file.
pub enum AccountSource {
    Command(Vec<String>),
    OauthFile(String),
}

/// The keys of an `accounts.toml` row that name its credential. A row holds exactly one of them.
const SOURCE_KEYS: [&str; 4] = ["credentialCommand", "oauthFile", "storedKey", "keyEnv"];

/// One `frank accounts set` request. A field left `None` keeps what the row has. `disabled_until` is
/// a unix-ms integer or an RFC 3339 date, as `accounts.toml` reads it.
pub struct AccountSet<'a> {
    pub label: &'a str,
    pub provider: Option<&'a str>,
    pub source: Option<AccountSource>,
    pub usage_limit_tokens: Option<u64>,
    pub disabled_until: Option<&'a str>,
}

/// The row a `set` left or an `rm` took out: its provider and the key that names its credential.
/// The credential itself is never held here, so no caller can print it.
pub struct AccountChange {
    pub label: String,
    pub provider: Option<String>,
    pub source: Option<&'static str>,
    pub path: PathBuf,
    /// Where the label of a removed row is still named. Empty for a `set`.
    pub used_by: Vec<String>,
}

impl AccountChange {
    fn of(label: &str, row: Option<&dyn TableLike>, path: PathBuf) -> Self {
        Self {
            label: label.to_owned(),
            provider: row
                .and_then(|row| row.get("provider"))
                .and_then(Item::as_str)
                .map(str::to_owned),
            source: row.and_then(|row| SOURCE_KEYS.into_iter().find(|key| row.contains_key(key))),
            path,
            used_by: Vec::new(),
        }
    }
}

/// `frank accounts set`: changes the `accounts.<label>` row of `<agent_dir>/accounts.toml`, or appends
/// a new row after the file's text as a login does. A new source replaces the row's old one. Only the
/// bytes of the named row change, and new text takes the file's line ending; a row written inside an
/// inline table has that table reprinted. Comments and keys the request does not name are kept. A dry
/// run writes nothing.
pub fn set_account(agent_dir: &Path, set: &AccountSet<'_>, dry_run: bool) -> Result<AccountChange> {
    let path = accounts::file_path(agent_dir)?;
    let raw = read_accounts(&path)?;
    let (bom, text, doc) = parse_accounts(&path, &raw)?;
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut fields = Table::new();
    apply(&mut fields, set)?;
    let mut change = AccountChange::of(set.label, Some(&fields), path);
    let next = match find_row(&doc, set.label) {
        Some((inline, _, item)) => {
            let row = item.as_table_like().with_context(|| {
                format!(
                    "account '{}' in {} is not a table",
                    set.label,
                    change.path.display()
                )
            })?;
            let old = AccountChange::of(set.label, Some(row), PathBuf::new());
            change.provider = change.provider.or(old.provider);
            change.source = change.source.or(old.source);
            let splices = match (inline, item.as_table()) {
                (None, Some(table)) => {
                    field_splices(text, table, &fields, eol).with_context(|| {
                        format!(
                            "account '{}' in {} has no key of its own to add after",
                            set.label,
                            change.path.display()
                        )
                    })?
                }
                _ => vec![reprint(&doc, inline, set.label, eol, |item| {
                    let row = if inline == Some(Inline::Accounts) {
                        item.as_table_like_mut()
                            .and_then(|rows| rows.get_mut(set.label))
                    } else {
                        Some(item)
                    };
                    match row.and_then(Item::as_table_like_mut) {
                        Some(row) => apply(row, set),
                        None => Ok(()),
                    }
                })?],
            };
            spliced(text, splices)
        }
        None => with_new_row(text, set.label, fields, eol),
    };
    write_accounts(&change.path, &format!("{bom}{next}"), dry_run)?;
    Ok(change)
}

/// `frank accounts rm`: removes the `accounts.<label>` row, whatever its credential is, and keeps
/// every other byte. The row's lines and the comment directly above them go; comments a blank line
/// sets apart stay. A row inside a whole `accounts = { ... }` inline table has that table reprinted.
/// A stored key the row reads is deleted too, and a line on stderr says so, unless another row uses
/// it or it is a provider's own key, which `frank provider rm` deletes. A login file, and a key
/// that a credential command reads from the person's environment or files, are not touched. A label
/// the file does not hold is an error. A dry run writes and deletes nothing. A label still named
/// elsewhere is removed all the same, and the result lists where.
pub fn rm_account(
    agent_dir: &Path,
    label: &str,
    home_accounts: &[String],
    dry_run: bool,
) -> Result<AccountChange> {
    let path = accounts::file_path(agent_dir)?;
    let raw = read_accounts(&path)?;
    let (_, _, doc) = parse_accounts(&path, &raw)?;
    let Some((_, _, item)) = find_row(&doc, label) else {
        bail!("no account '{label}' in {}", path.display());
    };
    let mut change = AccountChange::of(label, item.as_table_like(), path);
    change.used_by = label_uses(agent_dir, label, change.provider.as_deref(), home_accounts);
    // A file that cannot be written back fails here, before the key goes.
    delete_row(&change.path, label, true)?;
    let key = item
        .as_table_like()
        .and_then(|row| stored_key(agent_dir, label, row));
    // The key goes before its row: a key that fails to delete leaves the row to run `rm` on again.
    let fate = match key {
        None => None,
        Some(key) => Some(if let Some(owner) = key_owner(agent_dir, &key)? {
            format!("key {key} kept, `frank provider rm {owner}` deletes it")
        } else if key_read_elsewhere(agent_dir, &[label], &key)? {
            format!("key {key} kept, another account row still uses it")
        } else if dry_run {
            format!("dry run: key {key} would be deleted")
        } else {
            delete_key(&key)?
        }),
    };
    delete_row(&change.path, label, dry_run)?;
    if let Some(fate) = fate {
        eprintln!("frank: {fate}");
    }
    Ok(change)
}

/// Writes the accounts file without the `accounts.<label>` row. A file without it stays as it was.
fn delete_row(path: &Path, label: &str, dry_run: bool) -> Result<()> {
    let raw = read_accounts(path)?;
    let (bom, text, doc) = parse_accounts(path, &raw)?;
    let Some((inline, key, item)) = find_row(&doc, label) else {
        return Ok(());
    };
    let splices = if inline == Some(Inline::Accounts) {
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        vec![reprint(&doc, inline, label, eol, |rows| {
            if let Some(rows) = rows.as_table_like_mut() {
                rows.remove(label);
            }
            Ok(())
        })?]
    } else {
        let mut blocks = Vec::new();
        row_blocks(text, key, item, &mut blocks);
        blocks
            .into_iter()
            .map(|block| (comment_start(text, &block)..block.end, String::new()))
            .collect()
    };
    let next = spliced(text, splices);
    write_accounts(path, &format!("{bom}{next}"), dry_run)
}

/// Where the account label `label` is named outside its own row: the model rows that draw a key
/// from it, and `accounts.homeAccounts`. An entry there that equals the row's provider id lists the
/// provider's accounts, so it is not a use of the label.
fn label_uses(
    agent_dir: &Path,
    label: &str,
    provider: Option<&str>,
    home_accounts: &[String],
) -> Vec<String> {
    let names = |row: &ModelRow| row.accounts.iter().any(|account| account == label);
    let mut uses: Vec<String> = match catalog::load_merged(agent_dir) {
        Ok(rows) => rows
            .iter()
            .filter(|row| names(row) || row.fallback.as_deref().is_some_and(names))
            .map(|row| format!("model row {}", row.model.key()))
            .collect(),
        // The load error is not printed: it can quote a line of models.toml that holds a key.
        Err(_) => vec!["possibly a model row (models.toml does not load)".to_owned()],
    };
    if provider != Some(label) && home_accounts.iter().any(|entry| entry == label) {
        uses.push("setting accounts.homeAccounts".to_owned());
    }
    uses
}

/// Writes the fields `set` names into `row`.
fn apply(row: &mut dyn TableLike, set: &AccountSet<'_>) -> Result<()> {
    if let Some(provider) = set.provider {
        put(row, "provider", provider.into());
    }
    if let Some(source) = &set.source {
        let (key, mut value) = match source {
            AccountSource::Command(argv) => (
                "credentialCommand",
                Value::Array(argv.iter().map(String::as_str).collect()),
            ),
            AccountSource::OauthFile(file) => ("oauthFile", file.as_str().into()),
        };
        replace_source(row, key, &mut value);
        put(row, key, value);
    }
    if let Some(tokens) = set.usage_limit_tokens {
        let tokens = i64::try_from(tokens).context("usageLimitTokens is too large")?;
        put(row, "usageLimitTokens", tokens.into());
    }
    if let Some(until) = set.disabled_until {
        let value = until
            .parse::<i64>()
            .map_or_else(|_| until.into(), Value::from);
        put(row, "disabledUntil", value);
    }
    Ok(())
}

/// Removes the row's credential key of another kind than `key`, moving the comments written above
/// and after it to the new one.
fn replace_source(row: &mut dyn TableLike, key: &str, value: &mut Value) {
    let Some(old) = SOURCE_KEYS
        .into_iter()
        .find(|other| *other != key && row.contains_key(other))
    else {
        return;
    };
    let above = row.key(old).map(|old| old.leaf_decor().clone());
    if let Some(after) = row.get(old).and_then(Item::as_value) {
        *value.decor_mut() = after.decor().clone();
    }
    for other in SOURCE_KEYS {
        if other != key {
            row.remove(other);
        }
    }
    row.insert(key, Item::Value(value.clone()));
    if let (Some(above), Some(mut new)) = (above, row.key_mut(key)) {
        *new.leaf_decor_mut() = above;
    }
}

/// Sets `key` in `row`. A value that replaces another keeps the comment written after it.
fn put(row: &mut dyn TableLike, key: &str, mut value: Value) {
    match row.get_mut(key) {
        Some(item) => {
            if let Some(old) = item.as_value() {
                *value.decor_mut() = old.decor().clone();
            }
            *item = Item::Value(value);
        }
        None => {
            row.insert(key, Item::Value(value));
        }
    }
}

/// The file's text. A missing file is empty.
fn read_accounts(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// `raw` split into its byte order mark, if it has one, and the text after it, with that text's
/// document. The document's spans are byte offsets into the text.
fn parse_accounts<'a>(
    path: &Path,
    raw: &'a str,
) -> Result<(&'a str, &'a str, ImDocument<&'a str>)> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let bom = &raw[..raw.len() - text.len()];
    let doc = ImDocument::parse(text).map_err(|error| invalid_line(path, text, error.span()))?;
    Ok((bom, text, doc))
}

/// The error for text that is not a valid accounts file. A TOML error quotes the line it stopped at,
/// and that line can hold a key, so only the line number is told.
fn invalid_line(path: &Path, text: &str, span: Option<Range<usize>>) -> anyhow::Error {
    let line = span.map_or(1, |span| {
        text.bytes()
            .take(span.start)
            .filter(|byte| *byte == b'\n')
            .count()
            + 1
    });
    anyhow::anyhow!(
        "{} is not a valid accounts file: line {line} (not shown, it can hold a key)",
        path.display()
    )
}

/// The rows of `text` as the loader reads them. A TOML error names its line without quoting it.
fn parse_rows(path: &Path, text: &str) -> Result<AccountsFile> {
    frank_ai::accounts::parse(text).map_err(|error| {
        match error.downcast_ref::<toml::de::Error>() {
            Some(toml) => invalid_line(path, text, toml.span()),
            None => error,
        }
    })
}

/// The `accounts.<label>` item of the document.
fn account_item<'a>(doc: &'a mut DocumentMut, label: &str) -> Option<&'a mut Item> {
    doc.get_mut("accounts")?.as_table_like_mut()?.get_mut(label)
}

/// The inline table a row is written in, which an edit has to reprint: the whole `accounts = { ... }`
/// value, or the row's own `{ ... }`.
#[derive(Clone, Copy, PartialEq)]
enum Inline {
    Accounts,
    Row,
}

/// The `accounts.<label>` row of the parsed document: the inline table it is written in, its key and
/// its item.
fn find_row<'a>(
    doc: &'a ImDocument<&str>,
    label: &str,
) -> Option<(Option<Inline>, &'a Key, &'a Item)> {
    let accounts = doc.as_table().get("accounts")?;
    let (key, item) = accounts.as_table_like()?.get_key_value(label)?;
    let inline = if accounts.is_value() {
        Some(Inline::Accounts)
    } else {
        item.is_value().then_some(Inline::Row)
    };
    Some((inline, key, item))
}

/// New text for a byte range of the file.
type Splice = (Range<usize>, String);

/// `text` with each splice's range replaced by its text. The ranges do not overlap.
fn spliced(text: &str, mut splices: Vec<Splice>) -> String {
    splices.sort_by_key(|(range, _)| (range.start, range.end));
    let mut next = text.to_owned();
    for (range, new) in splices.into_iter().rev() {
        next.replace_range(range, &new);
    }
    next
}

/// The splice that prints the inline table `inline` names again after `edit` changed it.
fn reprint(
    doc: &ImDocument<&str>,
    inline: Option<Inline>,
    label: &str,
    eol: &str,
    edit: impl FnOnce(&mut Item) -> Result<()>,
) -> Result<Splice> {
    let span = match inline {
        Some(Inline::Accounts) => doc.as_table().get("accounts").and_then(Item::span),
        _ => find_row(doc, label).and_then(|(_, _, item)| item.span()),
    }
    .context("the row has no place in the file")?;
    let mut editable = doc.clone().into_mut();
    let item = match inline {
        Some(Inline::Accounts) => editable.get_mut("accounts"),
        _ => account_item(&mut editable, label),
    }
    .context("the row has no place in the file")?;
    edit(&mut *item)?;
    let value = item
        .as_value_mut()
        .context("the row is not an inline table")?;
    value.decor_mut().clear();
    Ok((span, with_eol(&value.to_string(), eol)))
}

/// `printed` with every line ending made `eol`. A `\r\n` it already holds stays one.
fn with_eol(printed: &str, eol: &str) -> String {
    printed.replace("\r\n", "\n").replace('\n', eol)
}

/// A run of whole lines that belongs to a row, and where the blank lines and comments before it
/// begin.
struct Block {
    start: usize,
    end: usize,
    floor: usize,
}

impl Block {
    /// The whole lines that hold `span`, whose leading text is `prefix`.
    fn of(text: &str, span: Range<usize>, prefix: Option<&RawString>) -> Self {
        let start = line_start(text, span.start);
        Self {
            start,
            end: text[span.end..]
                .find('\n')
                .map_or(text.len(), |at| span.end + at + 1),
            floor: prefix
                .and_then(RawString::span)
                .map_or(start, |at| at.start),
        }
    }
}

fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |newline| newline + 1)
}

/// Where the comment lines directly above `block` begin.
fn comment_start(text: &str, block: &Block) -> usize {
    let mut at = block.start;
    while at > block.floor {
        let above = line_start(text, at - 1);
        if !text[above..at].trim_start().starts_with('#') {
            break;
        }
        at = above;
    }
    at
}

/// The lines of the row item `item` under `key`: each `[header]` table with its keys, and each dotted
/// or inline key with its value.
fn row_blocks(text: &str, key: &Key, item: &Item, blocks: &mut Vec<Block>) {
    let tables: Vec<&Table> = match item {
        Item::Value(value) => {
            if let (Some(key_span), Some(value_span)) = (key.span(), value.span()) {
                let span = key_span.start..value_span.end;
                blocks.push(Block::of(text, span, key.leaf_decor().prefix()));
            }
            return;
        }
        Item::Table(table) => vec![table],
        Item::ArrayOfTables(tables) => tables.iter().collect(),
        Item::None => return,
    };
    for table in tables {
        // A header table's span runs from its header to its last value; a dotted or implicit table
        // has no lines but its keys'.
        let header = !table.is_implicit() && !table.is_dotted();
        if let (true, Some(span)) = (header, table.span()) {
            blocks.push(Block::of(text, span, table.decor().prefix()));
        }
        for (name, child) in table.iter() {
            let covered =
                header && (child.is_value() || child.as_table().is_some_and(Table::is_dotted));
            if let (false, Some(key)) = (covered, table.key(name)) {
                row_blocks(text, key, child, blocks);
            }
        }
    }
}

/// The splices that write `fields` into the header or dotted row `row`. `None` when a new key has no
/// line of the row to follow.
fn field_splices(text: &str, row: &Table, fields: &Table, eol: &str) -> Option<Vec<Splice>> {
    let mut splices = Vec::new();
    let mut added = Vec::new();
    for (name, item) in fields.iter() {
        let value = with_eol(&item.as_value()?.to_string(), eol);
        let mut others = SOURCE_KEYS.into_iter().filter(|other| {
            SOURCE_KEYS.contains(&name) && *other != name && row.contains_key(other)
        });
        if let Some(span) = row.get(name).and_then(Item::span) {
            splices.push((span, value));
        } else if let Some((key, old)) = others.next().and_then(|old| row.get_key_value(old)) {
            // Only the name and the value change, so the comments around them stay.
            splices.push((key.span()?, name.to_owned()));
            splices.push((old.span()?, value));
        } else {
            added.push(format!("{name} = {value}"));
        }
        for (key, old) in others.filter_map(|other| row.get_key_value(other)) {
            let block = Block::of(text, key.span()?.start..old.span()?.end, None);
            splices.push((block.start..block.end, String::new()));
        }
    }
    if added.is_empty() {
        return Some(splices);
    }
    let (end, prefix) = match row.span() {
        Some(span) if !row.is_dotted() => (Block::of(text, span, None).end, ""),
        _ => {
            let (key, value) = row
                .iter()
                .filter_map(|(name, item)| Some((row.key(name)?.span()?, item.as_value()?.span()?)))
                .max_by_key(|(_, value)| value.end)?;
            let block = Block::of(text, key.start..value.end, None);
            (block.end, &text[block.start..key.start])
        }
    };
    let lines: Vec<String> = added
        .into_iter()
        .map(|line| format!("{prefix}{line}"))
        .collect();
    let lines = lines.join(eol);
    let new = if text[..end].ends_with('\n') {
        format!("{lines}{eol}")
    } else {
        format!("{eol}{lines}")
    };
    splices.push((end..end, new));
    Some(splices)
}

/// `text` with the `[accounts.<label>]` table `row` after it. Every byte of `text` is kept.
fn with_new_row(text: &str, label: &str, row: Table, eol: &str) -> String {
    let mut rows = Table::new();
    rows.set_implicit(true);
    rows.insert(label, Item::Table(row));
    let mut doc = DocumentMut::new();
    doc.insert("accounts", Item::Table(rows));
    let mut next = text.to_owned();
    if !next.is_empty() {
        if !next.ends_with('\n') {
            next.push_str(eol);
        }
        next.push_str(eol);
    }
    next.push_str(&doc.to_string().replace('\n', eol));
    next
}

/// Checks `text` with the loader's parser, then replaces the file with the durable write a login uses
/// unless this is a dry run. A text the loader refuses leaves the file as it was.
fn write_accounts(path: &Path, text: &str, dry_run: bool) -> Result<()> {
    parse_rows(path, text).with_context(|| format!("not writing {}", path.display()))?;
    if dry_run {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    // `write_seat` is frank-config's public form of the durable write; frank-commands has no edge to
    // frank-fs.
    frank_config::seat_file::write_seat(path, text).map_err(anyhow::Error::msg)
}
