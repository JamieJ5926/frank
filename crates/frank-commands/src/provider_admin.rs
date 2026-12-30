//! The provider store the sidebar's Providers and Models tabs read and write: the provider rows, the
//! key store, the descriptor writes under `providers.d`, and `fetch_model_list`, the one GET behind
//! `provider models`. Lifted verbatim from earlier Frank cd5a1377ec8 `crates/sidebar/provider_admin.rs`.

use crate::providers_d;
use frank_config::keychain;
use std::io::Read;
use std::path::Path;
use std::process::Command;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderSource {
    Descriptor,
    ProxyAlias,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRow {
    pub name: String,
    pub source: ProviderSource,
    pub endpoint: String,
    pub key_env: String,
    pub key_set: bool,
    pub active: Vec<String>,
    pub available: Vec<String>,
    pub editable: bool,
}

pub trait KeyStore {
    fn set(&self, key_env: &str, key: &str) -> Result<(), String>;
    fn is_set(&self, key_env: &str) -> Result<bool, String>;
    /// `Ok(None)` when the key is not stored; a store that cannot be read is an `Err` naming it.
    fn get(&self, key_env: &str) -> Result<Option<String>, String>;
    /// Deletes the key. `Ok(false)` when there was none.
    fn delete(&self, key_env: &str) -> Result<bool, String>;
}

/// The login keychain's key store, read and written through `frank_config::keychain`.
#[derive(Debug, Default)]
pub struct SystemKeyStore;

impl KeyStore for SystemKeyStore {
    fn set(&self, key_env: &str, key: &str) -> Result<(), String> {
        if key_env.is_empty()
            || !key_env
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err("invalid key environment variable name".to_owned());
        }
        if key.contains(['\n', '\r', '\0']) {
            return Err("invalid key value".to_owned());
        }
        keychain::write(keychain::SERVICE, key_env, key).map_err(|error| error.to_string())
    }

    fn is_set(&self, key_env: &str) -> Result<bool, String> {
        self.get(key_env).map(|key| key.is_some())
    }

    fn get(&self, key_env: &str) -> Result<Option<String>, String> {
        match keychain::read(keychain::SERVICE, key_env) {
            Ok(key) => Ok(Some(key)),
            Err(keychain::KeyStoreError::Missing { .. }) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn delete(&self, key_env: &str) -> Result<bool, String> {
        keychain::delete(keychain::SERVICE, key_env).map_err(|error| error.to_string())
    }
}

pub fn key_env_for(name: &str) -> String {
    format!("FRANK_{}_API_KEY", env_word(name))
}

/// The key store name of a further key of the provider `name`, under the account `label`. The label
/// comes after `_API_KEY`, so it does not take the name of a provider called `<name>-<label>`.
pub fn labelled_key_env(name: &str, label: &str) -> String {
    format!("{}_{}", key_env_for(name), env_word(label))
}

fn env_word(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

pub fn provider_slug(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut separator = false;
    for character in name.trim().chars().flat_map(char::to_lowercase) {
        if character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_' {
            slug.push(character);
            separator = false;
        } else if !separator {
            slug.push('-');
            separator = true;
        }
    }
    slug.trim_matches('-').to_owned()
}

pub fn parse_proxy_aliases(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut fields = line.split('\t');
        let (Some(provider), Some(_name), Some(alias)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if fields.next().is_none() && !provider.trim().is_empty() && !alias.trim().is_empty() {
            out.push((provider.trim().to_owned(), alias.trim().to_owned()));
        }
    }
    out
}

pub fn proxy_aliases(script: &Path) -> Result<Vec<(String, String)>, String> {
    let output = Command::new("bun")
        .arg(script)
        .arg("--models")
        .output()
        .map_err(|error| format!("{}: {error}", script.display()))?;
    if !output.status.success() {
        return Err(format!("{}: --models exited with {}", script.display(), output.status));
    }
    Ok(parse_proxy_aliases(&String::from_utf8_lossy(&output.stdout)))
}

pub fn list(
    home: &Path,
    keys: &dyn KeyStore,
    aliases: &[(String, String)],
) -> Result<Vec<ProviderRow>, String> {
    let dir = providers_d::providers_dir(home);
    let loaded = providers_d::load_dir(&dir);
    let mut rows: Vec<ProviderRow> = Vec::new();
    for descriptor in loaded.descriptors {
        rows.push(ProviderRow {
            name: descriptor.name,
            source: ProviderSource::Descriptor,
            endpoint: descriptor.endpoint,
            key_set: keys.is_set(&descriptor.key_env)?,
            key_env: descriptor.key_env,
            active: descriptor.models,
            available: Vec::new(),
            editable: true,
        });
    }
    for (name, alias) in aliases {
        if let Some(row) = rows
            .iter_mut()
            .find(|row| row.source == ProviderSource::ProxyAlias && row.name == *name)
        {
            row.available.push(alias.clone());
            continue;
        }
        rows.push(ProviderRow {
            name: name.clone(),
            source: ProviderSource::ProxyAlias,
            endpoint: String::new(),
            key_env: String::new(),
            key_set: false,
            active: Vec::new(),
            available: vec![alias.clone()],
            editable: false,
        });
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

/// The provider descriptors under `home` in file-name order, and a warning for each file that does not
/// load. A descriptor is what `add_provider` wrote for a provider.
pub fn descriptors(home: &Path) -> (Vec<providers_d::ProviderDescriptor>, Vec<String>) {
    let loaded = providers_d::load_dir(&providers_d::providers_dir(home));
    let warnings = loaded
        .errors
        .into_iter()
        .map(|(path, error)| format!("provider descriptor {}: {error}", path.display()))
        .collect();
    (loaded.descriptors, warnings)
}

/// Why `fetch_model_list` has no list.
#[derive(Debug)]
pub enum ListFailure {
    /// The key was refused, with this HTTP status.
    KeyRefused(u16),
    /// Any other reason, in the words a notice shows.
    Other(String),
}

impl From<String> for ListFailure {
    fn from(reason: String) -> Self {
        Self::Other(reason)
    }
}

/// GETs `{endpoint}{path_suffix}` with `headers` and returns the `data` array of its body. The
/// endpoint's scheme and host are checked first, so a key is never sent over plain http to a remote host.
/// A 401, or a 403 whose body names an `authentication_error`, is `ListFailure::KeyRefused`.
pub fn fetch_model_list(
    endpoint: &str,
    path_suffix: &str,
    headers: &[(&str, &str)],
    timeout: std::time::Duration,
) -> Result<Vec<serde_json::Value>, ListFailure> {
    const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024;
    let (scheme, authority) = endpoint
        .split_once("://")
        .ok_or_else(|| "endpoint must start with https:// or http://localhost".to_owned())?;
    let authority = authority.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = if let Some(bracketed) = host.strip_prefix('[') {
        bracketed
            .split_once(']')
            .map_or(bracketed, |(host, _)| host)
    } else {
        host.split(':').next().unwrap_or_default()
    };
    match scheme {
        "https" => {}
        "http" if matches!(host, "localhost" | "127.0.0.1" | "::1") => {}
        "http" => {
            return Err(
                "refusing to send the key over plain http to a non-local host"
                    .to_owned()
                    .into(),
            );
        }
        _ => {
            return Err("endpoint must start with https:// or http://localhost"
                .to_owned()
                .into());
        }
    }
    let url = format!("{}{path_suffix}", endpoint.trim_end_matches('/'));
    let mut request = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|_| "unable to create provider client".to_owned())?
        .get(url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request
        .send()
        .map_err(|_| "provider model request failed".to_owned())?;
    if response.status().is_redirection() {
        return Err("provider redirected; update the base URL".to_owned().into());
    }
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let refused = match status {
            401 => true,
            // A 403 also answers a key that works but may not list models, so its body decides.
            403 => {
                let mut body = Vec::new();
                response.take(MAX_BODY_BYTES).read_to_end(&mut body).is_ok()
                    && String::from_utf8_lossy(&body).contains("authentication_error")
            }
            _ => false,
        };
        return Err(if refused {
            ListFailure::KeyRefused(status)
        } else {
            ListFailure::Other(format!("provider returned HTTP {status}"))
        });
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BODY_BYTES)
    {
        return Err("provider model response exceeds 2 MiB".to_owned().into());
    }
    let mut body = Vec::new();
    response
        .take(MAX_BODY_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|_| "provider returned invalid model data".to_owned())?;
    if body.len() as u64 > MAX_BODY_BYTES {
        return Err("provider model response exceeds 2 MiB".to_owned().into());
    }
    let mut body: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|_| "provider returned invalid model data".to_owned())?;
    body.get_mut("data")
        .and_then(serde_json::Value::as_array_mut)
        .map(std::mem::take)
        .ok_or_else(|| "provider response has no data array".to_owned().into())
}

/// What `add_provider` does when the provider already has a descriptor. `Refuse` is `frank provider add`
/// and `/add-provider`. `Replace` is a sign-in to that provider: it stores the new key and writes the new
/// endpoint, and keeps the models the descriptor lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnExisting {
    Refuse,
    Replace,
}

/// Fails when the provider `name` already has a descriptor, which `OnExisting::Refuse` does not replace.
pub fn refuse_existing(home: &Path, name: &str) -> Result<(), String> {
    let name = provider_slug(name);
    let descriptor = providers_d::providers_dir(home).join(format!("{name}.toml"));
    if descriptor.exists() {
        return Err(format!("provider {name:?} already exists"));
    }
    Ok(())
}

pub fn add_provider(
    home: &Path,
    keys: &dyn KeyStore,
    name: &str,
    endpoint: &str,
    key: &str,
    on_existing: OnExisting,
) -> Result<ProviderRow, String> {
    let name = provider_slug(name);
    let endpoint = endpoint.trim();
    if name.is_empty() {
        return Err("provider name is required".to_owned());
    }
    if endpoint.is_empty() || key.trim().is_empty() {
        return Err("provider endpoint and key are required".to_owned());
    }
    let models = match on_existing {
        OnExisting::Refuse => {
            refuse_existing(home, &name)?;
            Vec::new()
        }
        OnExisting::Replace => providers_d::load_dir(&providers_d::providers_dir(home))
            .descriptors
            .into_iter()
            .find(|descriptor| descriptor.name == name)
            .map(|descriptor| descriptor.models)
            .unwrap_or_default(),
    };
    let key_env = key_env_for(&name);
    let descriptor = providers_d::ProviderDescriptor {
        name: name.clone(),
        endpoint: endpoint.to_owned(),
        key_env: key_env.clone(),
        models,
    };
    // The key goes first: a key the keychain refuses leaves no descriptor behind.
    keys.set(&key_env, key)?;
    providers_d::write_descriptor(&providers_d::providers_dir(home), &descriptor)?;
    Ok(ProviderRow {
        name,
        source: ProviderSource::Descriptor,
        endpoint: endpoint.to_owned(),
        key_env,
        key_set: true,
        active: Vec::new(),
        available: Vec::new(),
        editable: true,
    })
}

/// Writes the descriptor `add_provider` writes, with no key stored: for a provider whose key the environment holds
/// (`frank provider add --key-env`). The account row reads the variable, so the keychain holds nothing for it. The
/// descriptor carries the endpoint, which is then the only place a custom provider's base URL is kept.
pub fn add_env_descriptor(home: &Path, name: &str, endpoint: &str) -> Result<(), String> {
    let name = provider_slug(name);
    let endpoint = endpoint.trim();
    if name.is_empty() {
        return Err("provider name is required".to_owned());
    }
    if endpoint.is_empty() {
        return Err("provider endpoint is required".to_owned());
    }
    let descriptor = providers_d::ProviderDescriptor {
        key_env: key_env_for(&name),
        name,
        endpoint: endpoint.to_owned(),
        models: Vec::new(),
    };
    providers_d::write_descriptor(&providers_d::providers_dir(home), &descriptor).map(drop)
}

/// Removes the descriptor `add_provider` wrote for `name`. Returns whether one existed. The keychain
/// item is not touched.
pub fn remove_provider(home: &Path, name: &str) -> Result<bool, String> {
    let path = providers_d::providers_dir(home).join(format!("{}.toml", provider_slug(name)));
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(format!("unable to remove {}", path.display())),
    }
}

pub fn save_active(home: &Path, name: &str, models: &[String]) -> Result<(), String> {
    let dir = providers_d::providers_dir(home);
    let loaded = providers_d::load_dir(&dir);
    let descriptor = loaded
        .descriptors
        .into_iter()
        .find(|descriptor| descriptor.name == provider_slug(name))
        .ok_or_else(|| format!("provider {name:?} not found"))?;
    let updated = providers_d::ProviderDescriptor {
        models: models.to_vec(),
        ..descriptor
    };
    providers_d::write_descriptor(&dir, &updated).map(|_| ())
}
