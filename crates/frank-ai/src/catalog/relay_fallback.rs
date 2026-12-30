//! Relay rows and the peer-local fallback: loading `relay.toml`, keeping the replaced row as
//! `fallback`, and applying gateways to that fallback.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::{
    Entry, Gateway, ModelRow, credential_env_name, env_credential, parse_row, user_row_key,
};

/// The file in the agent dir of relayed rows: key holder sockets this machine's calls go to.
pub const RELAY_ROWS_FILE: &str = "relay.toml";

/// A `relay.toml` file: `[[model]]` rows, each a models.toml row plus `relaySocket`.
#[derive(Deserialize)]
struct RelayCatalog {
    #[serde(default)]
    model: Vec<toml::Value>,
}

/// Refuses a row with no credential source. A row that names a gateway gets its source from
/// [`super::apply_gateways`], so it is checked there, after the gateway's credential is applied.
/// A relayed row is admitted with no credential: its calls go to the key holder's socket.
pub(super) fn require_credential(row: &ModelRow) -> Result<()> {
    if row.relay.is_some() {
        return Ok(());
    }
    if row.accounts.is_empty() && row.credential_command.is_empty() {
        if let Some(name) = credential_env_name(&row.model.provider)?
            && env_credential(name).is_some()
        {
            return Ok(());
        }
        bail!(
            "model '{}/{}' has neither credentialCommand nor accounts; add a credentialCommand, or an accounts list whose labels are in accounts.toml",
            row.model.provider,
            row.model.id
        );
    }
    Ok(())
}

/// Applies the gateways to a relayed row's peer-local fallback, when it has one.
pub(super) fn apply_to_fallback(
    row: &mut ModelRow,
    gateways: &BTreeMap<String, Gateway>,
) -> Result<()> {
    if let Some(fallback) = row.fallback.as_deref_mut() {
        super::apply_gateways(std::slice::from_mut(fallback), gateways)?;
    }
    Ok(())
}

/// The `[[model]]` rows of `agent_dir/relay.toml`, empty when the file is absent. Each row is a
/// `models.toml` row plus `relaySocket`.
fn relay_entries(agent_dir: &Path) -> Result<Vec<Entry>> {
    let path = std::path::absolute(agent_dir.join(RELAY_ROWS_FILE))
        .context("resolving the relay rows file")?;
    let src = match std::fs::read_to_string(&path) {
        Ok(src) => src,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let file: RelayCatalog =
        toml::from_str(&src).with_context(|| format!("loading {}", path.display()))?;
    let mut relayed = Vec::with_capacity(file.model.len());
    for (index, mut table) in file.model.into_iter().enumerate() {
        let socket = table
            .as_table_mut()
            .and_then(|row| row.remove("relaySocket"))
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or_else(|| {
                anyhow::anyhow!("model[{index}]: relaySocket must be a string")
            })?;
        let mut row = parse_row(&table).with_context(|| format!("model[{index}]"))?;
        row.relay = Some(std::path::PathBuf::from(socket));
        relayed.push(Entry { table, row });
    }
    Ok(relayed)
}

/// The distinct providers of the rows in `agent_dir/relay.toml`, empty when the file is absent.
pub fn providers_with_relay_row(agent_dir: &Path) -> Result<Vec<String>> {
    let providers: BTreeSet<String> = relay_entries(agent_dir)?
        .into_iter()
        .map(|entry| entry.row.model.provider)
        .collect();
    Ok(providers.into_iter().collect())
}

/// Merges [`relay_entries`] into `entries`: each replaces a row of the same `(provider, id)` or is
/// appended. A replaced row is kept as the relayed row's `fallback`, the peer's own row for the
/// same model key, so the Route can step onto it when the key holder is unreachable.
pub(super) fn merge_relay_rows(entries: &mut Vec<Entry>, agent_dir: &Path) -> Result<()> {
    for mut entry in relay_entries(agent_dir)? {
        let shipped = user_row_key(&entry.table).and_then(|(provider, id)| {
            entries
                .iter()
                .position(|entry| entry.row.model.provider == provider && entry.row.model.id == id)
        });
        match shipped {
            Some(at) => {
                if entries[at].row.relay.is_none() {
                    entry.row.fallback = Some(Box::new(entries[at].row.clone()));
                }
                entries[at] = entry;
            }
            None => entries.push(entry),
        }
    }
    Ok(())
}
