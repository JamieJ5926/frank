use std::sync::OnceLock;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::catalog::{MODELS_TOML, ProviderRow};

/// The shipped `[[providers]]` rows, parsed on first use. The text is compiled in, so every later
/// lookup searches these rows instead of parsing the file again.
#[derive(Deserialize)]
struct ProviderRows {
    #[serde(default)]
    providers: Vec<ProviderRow>,
}

static SHIPPED_PROVIDERS: OnceLock<Vec<ProviderRow>> = OnceLock::new();

fn shipped_providers() -> Result<&'static [ProviderRow]> {
    if let Some(rows) = SHIPPED_PROVIDERS.get() {
        return Ok(rows);
    }
    let file: ProviderRows = toml::from_str(MODELS_TOML)
        .context("parsing assets/config/models.toml [[providers]]")?;
    Ok(SHIPPED_PROVIDERS.get_or_init(|| file.providers))
}

/// The environment variable named by the provider row's `credentialEnv`, or `None` when the
/// provider has no row or names none.
pub(crate) fn credential_env_name(provider: &str) -> Result<Option<&'static str>> {
    Ok(shipped_providers()?
        .iter()
        .find(|row| row.id == provider)
        .and_then(|row| row.credential_env.as_deref()))
}

/// The value of an environment variable a provider row's `credentialEnv` names. `None` when the
/// variable is unset or empty. The value is a key, so never print or log it.
pub(crate) fn env_credential(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// The ids of the shipped providers whose catalog `credentialEnv` variable is set and non-empty,
/// in shipped order. The variable name comes from the catalog row through `credential_env_name`,
/// and `env_credential` only tests that it has a value; the value is never returned or logged.
pub fn providers_with_env_credential() -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for row in shipped_providers()? {
        let Some(name) = credential_env_name(&row.id)? else {
            continue;
        };
        if env_credential(name).is_some() {
            ids.push(row.id.clone());
        }
    }
    Ok(ids)
}
