//! `modelSets`: named maps of role -> model that `frank role use` applies. Checked at settings
//! load, so a bad set fails there and names itself, not at the switch. `frank config set` checks
//! the one entry it writes the same way, so a bad entry never reaches the file.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use frank_loader::RoleRoots;

use super::Settings;

/// Every set's model must name a catalog row, and every set's role must name a role folder. A model
/// whose `models.toml` row is bad passes here, so that row does not fail the settings load.
pub fn check(settings: &Settings, agent_dir: &Path, roots: &RoleRoots) -> Result<()> {
    if settings.model_sets.is_empty() {
        return Ok(());
    }
    let catalog = frank_ai::catalog::load_lenient(agent_dir)?;
    check_catalog(settings, &catalog, roots)
}

/// Check the same references against a candidate catalog before an editor publishes it.
pub fn check_catalog(
    settings: &Settings,
    catalog: &frank_ai::catalog::Loaded,
    roots: &RoleRoots,
) -> Result<()> {
    if settings.model_sets.is_empty() {
        return Ok(());
    }
    let folders = role_folders(roots);
    for (name, set) in &settings.model_sets {
        check_set(name, set, catalog, &folders)?;
    }
    Ok(())
}

/// One `modelSets.<name>` table as `frank config set` is about to write it: the check `check` runs
/// at load, applied to that entry alone.
pub fn check_entry(
    name: &str,
    entry: &toml::Table,
    agent_dir: &Path,
    roots: &RoleRoots,
) -> Result<()> {
    let set = entry
        .iter()
        .map(|(role, value)| {
            value
                .as_str()
                .map(|model| (role.clone(), model.to_owned()))
                .with_context(|| format!("modelSets.{name}: {role} must be a model id string"))
        })
        .collect::<Result<BTreeMap<String, String>>>()?;
    // Strict: this entry is about to be written.
    let catalog = frank_ai::catalog::Loaded {
        rows: frank_ai::catalog::load_merged(agent_dir)?,
        skipped: Vec::new(),
    };
    check_set(name, &set, &catalog, &role_folders(roots))
}

/// Checks a `defaultModel`, under `defaultProvider`, against the catalog the daemon loads from
/// `agent_dir` when its `models.toml` holds `models` (`None`: no user file): the shipped rows, that text
/// merged over them, the agent dir's `relay.toml` rows and the installed providers' rows. `Ok(())` when
/// the pair resolves the way the daemon resolves `defaultModel` at start; `Err` is the reason the
/// daemon's lookup gives, `"<model> has no row here"` when no row answers it, or the catalog's load
/// failure.
pub fn check_default_model(
    models: Option<&str>,
    agent_dir: &Path,
    provider: Option<&str>,
    model: &str,
) -> Result<(), String> {
    let rows = frank_ai::catalog::rows_with_models(agent_dir, models)
        .map_err(|error| format!("{error:#}"))?;
    match frank_ai::catalog::default_model_error(&rows, provider, model) {
        None => Ok(()),
        Some(error) if error.starts_with("unknown model ") => Err(format!("{model} has no row here")),
        Some(error) => Err(error),
    }
}

fn role_folders(roots: &RoleRoots) -> Vec<String> {
    let mut problems = Vec::new();
    frank_loader::scan(roots, &mut problems)
        .into_iter()
        .map(|folder| match folder {
            Ok(folder) => folder.name,
            Err(skipped) => skipped.name,
        })
        .collect()
}

fn check_set(
    name: &str,
    set: &BTreeMap<String, String>,
    catalog: &frank_ai::catalog::Loaded,
    folders: &[String],
) -> Result<()> {
    for (role, model) in set {
        if let Err(error) = catalog.check_reference(model) {
            bail!("modelSets.{name}: {role} = \"{model}\": {error:#}");
        }
        if !folders.contains(role) {
            bail!("modelSets.{name}: role \"{role}\" has no role folder");
        }
    }
    Ok(())
}
