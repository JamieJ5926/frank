//! Shared candidate checks for login and model edits. `frank config models show`: one catalog row as the loader merged it, as TOML, or as one JSON object with
//! `json`. The row's `credentialCommand` and `accounts` ride along with the model's own fields.

use anyhow::{Context, Result};
use frank_ai::catalog::ModelRow;
use frank_runtime::runtime::setup::Setup;

/// Check a proposed models.toml in the real catalog context, including gateways and relay rows.
pub fn candidate(setup: &Setup, text: &str) -> Result<Vec<ModelRow>> {
    let rows = frank_ai::catalog::rows_with_models(&setup.agent_dir, Some(text))
        .context("candidate models.toml does not load, so nothing was written")?;
    let catalog = frank_ai::catalog::Loaded { rows, skipped: Vec::new() };
    frank_settings::model_sets::check_catalog(&setup.loaded.settings, &catalog, &setup.role_roots())?;
    Ok(catalog.rows)
}

pub fn show(row: &ModelRow, json: bool) -> Result<String> {
    if json {
        let mut value = serde_json::to_value(&row.model)?;
        if let Some(object) = value.as_object_mut() {
            if !row.credential_command.is_empty() {
                object.insert(
                    "credentialCommand".to_owned(),
                    serde_json::to_value(&row.credential_command)?,
                );
            }
            if !row.accounts.is_empty() {
                object.insert("accounts".to_owned(), serde_json::to_value(&row.accounts)?);
            }
        }
        return Ok(format!("{}\n", serde_json::to_string_pretty(&value)?));
    }
    let mut table = toml::Table::try_from(&row.model)?;
    if !row.credential_command.is_empty() {
        table.insert(
            "credentialCommand".to_owned(),
            toml::Value::try_from(&row.credential_command)?,
        );
    }
    if !row.accounts.is_empty() {
        table.insert("accounts".to_owned(), toml::Value::try_from(&row.accounts)?);
    }
    Ok(toml::to_string(&table)?)
}
