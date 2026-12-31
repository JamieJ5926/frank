//! The `[[providers]]` rows: the shipped rows, then the rows of the user's `models.toml`.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::catalog::{MODELS_TOML, ProviderKind, ProviderRow, read_user_models};
use std::collections::BTreeMap;
use std::sync::OnceLock;

#[derive(Deserialize)]
struct ProviderFile {
    #[serde(default)]
    providers: Vec<ProviderRow>,
    /// The top-level `[provider_kinds]` table: a kind for a provider id with no shipped row.
    #[serde(default)]
    provider_kinds: BTreeMap<String, ProviderKind>,
}

/// The user `models.toml`'s `[[providers]]` rows, each kept raw so that one bad row is left out
/// alone, as `load_lenient` leaves out one bad `[[models]]` row.
#[derive(Deserialize)]
struct UserProviderFile {
    #[serde(default)]
    providers: Vec<toml::Value>,
}

/// The billing kind of every provider the shipped `models.toml` names: the `kind` of each shipped
/// `[[providers]]` row, then the `[provider_kinds]` table, with `unknown` left out. Parsed once from
/// the compiled-in `models.toml`, so a provider the shipped file does not name has no entry.
pub fn shipped_provider_kinds() -> Result<&'static BTreeMap<String, ProviderKind>> {
    static KINDS: OnceLock<BTreeMap<String, ProviderKind>> = OnceLock::new();
    if let Some(kinds) = KINDS.get() {
        return Ok(kinds);
    }
    let file: ProviderFile = toml::from_str(MODELS_TOML)
        .context("parsing assets/config/models.toml [[providers]] and [provider_kinds]")?;
    Ok(KINDS.get_or_init(|| {
        file.providers
            .into_iter()
            .map(|row| (row.id, row.kind))
            .chain(file.provider_kinds)
            .filter(|(_, kind)| *kind != ProviderKind::Unknown)
            .collect()
    }))
}

/// The shipped `[[providers]]` rows, parsed on first use. The text is compiled in, so every later call
/// clones the parsed rows rather than parsing `MODELS_TOML` again.
fn shipped_providers() -> Result<Vec<ProviderRow>> {
    static SHIPPED: OnceLock<Vec<ProviderRow>> = OnceLock::new();
    if let Some(rows) = SHIPPED.get() {
        return Ok(rows.clone());
    }
    let file: ProviderFile =
        toml::from_str(MODELS_TOML).context("parsing assets/config/models.toml [[providers]]")?;
    Ok(SHIPPED.get_or_init(|| file.providers).clone())
}

/// Every `[[providers]]` row: the shipped rows in file order, then the rows of
/// `agent_dir/models.toml`. A user row whose id a shipped row has is not an overlay: it is skipped
/// with a warning. Any other user row is appended.
pub fn providers(agent_dir: &Path) -> Result<Vec<ProviderRow>> {
    let mut rows = shipped_providers()?;
    let shipped_count = rows.len();
    let Some((path, src)) = read_user_models(agent_dir)? else {
        return Ok(rows);
    };
    let user: UserProviderFile =
        toml::from_str(&src).with_context(|| format!("loading {}", path.display()))?;
    for (index, raw) in user.providers.into_iter().enumerate() {
        let row: ProviderRow = match raw.try_into() {
            Ok(row) => row,
            Err(error) => {
                eprintln!(
                    "warning: {}: skipped [[providers]] row {index}: {error}",
                    path.display()
                );
                continue;
            }
        };
        if rows[..shipped_count].iter().any(|known| known.id == row.id) {
            eprintln!(
                "warning: {}: unread table `providers` row `{}` ignored: the shipped catalog has that id",
                path.display(),
                row.id
            );
        } else {
            rows.push(row);
        }
    }
    Ok(rows)
}

/// Overlays `over` onto `base`. Tables merge key by key; any other value, a scalar, an array or
/// an array of tables, replaces the base. So a user row sets only the fields it names. `cost`
/// merges per rate, and `input` and `tiers` replace whole.
pub(crate) fn overlay(base: toml::Value, over: toml::Value) -> toml::Value {
    match (base, over) {
        (toml::Value::Table(mut base), toml::Value::Table(over)) => {
            for (key, value) in over {
                let merged = match base.remove(&key) {
                    Some(prior) => overlay(prior, value),
                    None => value,
                };
                base.insert(key, merged);
            }
            toml::Value::Table(base)
        }
        (_, over) => over,
    }
}
