//! Validation of config set values before any write (moved from config.rs).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use frank_ai::catalog::{self, ModelRow as CatalogModel, RELAY_ROWS_FILE, USER_MODELS_FILE};
use frank_config::model_row::{self, ModelRow};
use frank_config::seat_file;
use frank_runtime::runtime::setup::Setup;
use frank_settings as settings;
use frank_settings::config_api::SetResult;
use frank_types::ThinkingLevel;
use serde::Deserialize;

use super::config::{comma_list, layer_file, panel_edit, panel_seat};
use super::config_seat::resolve_entry;
use super::role_write;

/// Checks one pair exactly as its write would, without writing: a registry value type-checks, a
/// model id resolves in the catalog (and its `@level`, when it carries one, is a level the model
/// supports).
/// `pairs` is the whole batch: a panel may name a model a catalog row of the same call adds.
pub(crate) fn validate_write(setup: &Setup, pairs: &[(&str, &str)], key: &str, value: &str) -> Result<(), String> {
    if panel_seat(key).is_some() {
        let ids = comma_list(value);
        if ids.is_empty() {
            return Err(format!("{key} needs one or more model ids, comma separated"));
        }
        let rows = load_with_rows(&setup.agent_dir, &added_rows(pairs))??;
        let mut bare_ids: Vec<&str> = Vec::new();
        for entry in &ids {
            let (id, _) = frank_settings::task_reviewers::split_model_level(entry);
            if bare_ids.contains(&id) {
                return Err(format!("{key}: duplicate reviewer id \"{id}\"; one entry per model"));
            }
            bare_ids.push(id);
            check_entry(&rows, entry).map_err(|error| format!("{key}: {error}"))?;
        }
        return Ok(());
    }
    if key.starts_with("modelRoles.") {
        // A refusal of the row's shape names the key itself.
        model_row::parse(key, value)?;
        let rows = load_with_rows(&setup.agent_dir, &added_rows(pairs))??;
        return check_entry(&rows, value).map_err(|error| format!("{key}: {error}"));
    }
    if let Some(rest) = key.strip_prefix("seat.") {
        let (seat, field) = rest
            .rsplit_once('.')
            .filter(|(seat, _)| !seat.is_empty())
            .ok_or_else(|| {
                format!("`{key}` names one seat field: seat.<name>.thinking or seat.<name>.chain")
            })?;
        let path = setup.agent_dir.join("roles").join(seat).join("agent.md");
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        match field {
            "thinking" => {
                if value != "inherit" && ThinkingLevel::from_name(value).is_none() {
                    return Err(format!(
                        "seat.{seat}.thinking: unknown thinking level `{value}`"
                    ));
                }
                let first = seat_file::read_models(&text)?
                    .into_iter()
                    .next()
                    .ok_or_else(|| format!("seat {seat} names no model, so it has no thinking levels"))?;
                let rows = catalog::load_merged(&setup.agent_dir).map_err(|error| format!("{error:#}"))?;
                let row = resolve_entry(&first, &rows, &setup.loaded.settings.model_roles)
                    .map_err(|error| format!("seat.{seat}.thinking: {error}"))?;
                if value != "inherit" {
                    let level = ThinkingLevel::from_name(value).expect("checked above");
                    if !catalog::supported_levels(&row).contains(&level) {
                        let names: Vec<&str> = catalog::supported_levels(&row).iter().map(|l| l.name()).collect();
                        return Err(format!("seat.{seat}.thinking: {value} is not a level {first} allows; allowed: inherit, {}", names.join(", ")));
                    }
                }
                Ok(())
            }
            "chain" => {
                let entries = comma_list(value);
                if entries.is_empty() {
                    return Err(format!(
                        "seat.{seat}.chain needs one or more entries, comma separated"
                    ));
                }
                let rows =
                    catalog::load_merged(&setup.agent_dir).map_err(|error| format!("{error:#}"))?;
                for entry in &entries {
                    resolve_entry(entry, &rows, &setup.loaded.settings.model_roles)
                        .map_err(|error| format!("seat.{seat}.chain: {error}"))?;
                }
                Ok(())
            }
            _ => Err(format!(
                "unknown seat key `seat.{seat}.{field}`; use seat.<name>.thinking or seat.<name>.chain"
            )),
        }
    } else if settings::lookup(key).is_some() {
        frank_commands::config_show::check_theme_value(&setup.agent_dir, key, value)
            .map_err(|error| format!("{error:#}"))?;
        Ok(())
    } else if key == "models" || key == "catalog" {
        if let ModelRow::Catalog { row } = model_row::parse(key, value)? {
            validate_catalog_row(setup, &row)?;
        }
        Ok(())
    } else {
        // Registry values and preset/modelSet rows (including nested field keys)
        // are type-checked and planned by `frank_settings::config_api::set`, which this command
        // runs dry-run before any special row writes.
        Ok(())
    }
}

/// Refuses a batch after which the next load would refuse a model id, with the load's own check and
/// error, on the files the batch would write.
pub(super) fn check_resulting_models(
    setup: &Setup,
    pairs: &[(&str, &str)],
    planned: Option<&SetResult>,
) -> Result<(), String> {
    let mut by_file: BTreeMap<PathBuf, String> = BTreeMap::new();
    for file in planned.iter().flat_map(|p| &p.files) {
        by_file.insert(PathBuf::from(&file.path), file.after.clone());
    }
    for &(key, value) in pairs {
        if panel_seat(key).is_some() {
            let file = layer_file(setup, key)?;
            let edit = panel_edit(key, value, None);
            let base = match by_file.get(&file) {
                Some(after) => Some(after.clone()),
                None if file.exists() => Some(std::fs::read_to_string(&file).map_err(|error| error.to_string())?),
                None => None,
            };
            let next = settings::edited_text(&file, base.as_deref(), &edit).map_err(|error| format!("{error:#}"))?;
            by_file.insert(file, next);
        }
    }
    let written: Vec<(PathBuf, String)> = by_file.into_iter().collect();
    with_rows(&setup.agent_dir, &added_rows(pairs), |catalog_dir| {
        frank_settings::task_reviewers::check_written(&setup.loaded, &setup.global_file, catalog_dir, &written)
            .map_err(|error| format!("{error:#}"))
    })?
}

/// The catalog rows the pairs of one call add.
pub(super) fn added_rows(pairs: &[(&str, &str)]) -> Vec<toml::Table> {
    pairs
        .iter()
        .filter_map(|&(key, value)| match model_row::parse(key, value) {
            Ok(ModelRow::Catalog { row }) => Some(row),
            _ => None,
        })
        .collect()
}

/// Runs `check` on a directory whose catalog is the one that would load with `added` appended to
/// `models.toml`: the agent directory when nothing is added, else a scratch copy of the files
/// `load_merged` reads. The error is a failed copy or append.
fn with_rows<T>(
    agent_dir: &Path,
    added: &[toml::Table],
    check: impl FnOnce(&Path) -> T,
) -> Result<T, String> {
    if added.is_empty() {
        return Ok(check(agent_dir));
    }
    let scratch = std::env::temp_dir().join(format!("frank-model-row-check-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).map_err(|error| error.to_string())?;
    for name in [USER_MODELS_FILE, RELAY_ROWS_FILE] {
        let path = agent_dir.join(name);
        if path.exists() {
            std::fs::copy(&path, scratch.join(name)).map_err(|error| error.to_string())?;
        }
    }
    model_row::append_catalog_rows(&scratch.join(USER_MODELS_FILE), added)?;
    let checked = check(&scratch);
    let _ = std::fs::remove_dir_all(&scratch);
    Ok(checked)
}

/// The catalog as it would load with `added` appended to `models.toml`, built in memory. The outer
/// error is a file the append would refuse, the inner one a catalog that will not load.
pub(super) fn load_with_rows(
    agent_dir: &Path,
    added: &[toml::Table],
) -> Result<Result<Vec<CatalogModel>, String>, String> {
    // The append's own refusals of the file (not TOML, `models` not an array of tables). It writes
    // only when it removes a row, and no row is fetched from "\0".
    model_row::remove_fetched_catalog(&agent_dir.join(USER_MODELS_FILE), "\0")?;
    Ok(catalog::load_merged_with(agent_dir, added).map_err(|error| format!("{error:#}")))
}

/// The catalog-row checks `set_row_special` runs before appending, shared with validate_write:
/// the row deserializes, carries credentials, and the merged file still loads with it appended.
fn validate_catalog_row(setup: &Setup, row: &toml::map::Map<String, toml::Value>) -> Result<(), String> {
    let parsed = CatalogModel::deserialize(toml::Value::Table(row.clone()))
        .map_err(|error| format!("catalog row will not load: {error}"))?;
    if parsed.gateway.is_none()
        && parsed.accounts.is_empty()
        && parsed.credential_command.is_empty()
    {
        return Err(format!(
            "model '{}/{}' has neither credentialCommand nor accounts",
            parsed.model.provider, parsed.model.id
        ));
    }
    load_with_rows(&setup.agent_dir, std::slice::from_ref(row))?
        .map_err(|error| format!("catalog row will not load: {error}"))?;
    Ok(())
}

/// Checks one model entry against the catalog `rows`: its id names a row, and its `@level`, when it
/// carries one, is a level that model supports.
fn check_entry(rows: &[CatalogModel], entry: &str) -> Result<(), String> {
    if let Some(error) = frank_settings::task_reviewers::model_level_error(entry) {
        return Err(error);
    }
    let (id, level) = frank_settings::task_reviewers::split_model_level(entry);
    let row = catalog::find_in_rows(rows, id).map_err(|error| format!("{error:#}"))?;
    match level {
        Some(level) => role_write::check_thinking(&row, level.name()).map_err(|error| error.to_string()),
        None => Ok(()),
    }
}

/// Checks a model id (with any `@level`) against the catalog and, for a level, against the
/// levels the model supports.
pub(crate) fn validate_model_value(
    setup: &Setup,
    model: &str,
    _strip_level: bool,
) -> Result<(), String> {
    let rows = catalog::load_merged(&setup.agent_dir).map_err(|error| format!("{error:#}"))?;
    check_entry(&rows, model)
}
