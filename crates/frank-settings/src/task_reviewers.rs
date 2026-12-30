//! Per-entry thinking levels for review panel entries (`task.panels`, preset `panel`).
//! An entry may carry `id@level`; a plain id keeps the reviewer seat's own level.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

static DEFERRED: AtomicBool = AtomicBool::new(false);

/// `frank config set` calls this before it loads: the file it is about to repair must load, and it
/// runs the same checks on the files it would write, with [`check_written`].
pub fn defer_model_checks() {
    DEFERRED.store(true, Ordering::Relaxed);
}

/// The load's catalog checks, unless this process deferred them.
pub(crate) fn check_on_load(settings: &Settings, agent_dir: &Path) -> Result<()> {
    if DEFERRED.load(Ordering::Relaxed) {
        return Ok(());
    }
    check_models(settings, agent_dir)
}

fn check_models(settings: &Settings, agent_dir: &Path) -> Result<()> {
    check_panels(settings, agent_dir)?;
    super::task::check_cheap_reviewers(settings, agent_dir)
}

/// Runs the load's catalog checks on the settings as they would be once each `(file, text)` of
/// `written` is on disk: over the global file alone, as the preflight reads it, and over every layer.
/// Only the `task` table of a written text is read, since the checks read nothing else. `catalog_dir`
/// holds the catalog files as they will be: it differs from the agent directory when the same call adds
/// rows. A global file this write leaves alone and that fails by itself gets the command that repairs it.
pub fn check_written(
    loaded: &Loaded,
    global_file: &Path,
    catalog_dir: &Path,
    written: &[(PathBuf, String)],
) -> Result<()> {
    let mut layers: Vec<(PathBuf, toml::Table)> = loaded
        .files
        .iter()
        .filter_map(|(origin, layer)| match origin {
            Origin::File(file) => Some((file.clone(), layer.clone())),
            _ => None,
        })
        .collect();
    let task_key = <super::task::TaskSettings as Group>::KEY;
    for (file, text) in written {
        let mut new = parse_table(file, text)?;
        new.retain(|key, _| key == task_key);
        drop_unknown_keys(file, &mut new);
        let global = is_layer_of(file, global_file);
        let at = match layers.iter().position(|(path, _)| path == file) {
            Some(at) => at,
            None => {
                // A file the load did not read yet: the global one lies under every other layer.
                let at = if global { 0 } else { layers.len() };
                layers.insert(at, (file.clone(), toml::Table::new()));
                at
            }
        };
        let layer = &mut layers[at].1;
        layer.remove(task_key);
        layer.extend(new);
        if !global {
            drop_global_only(layer, "");
        }
    }
    for global_alone in [true, false] {
        let mut merged = defaults()?;
        for (file, layer) in &layers {
            if !global_alone || is_layer_of(file, global_file) {
                let origin = Origin::File(file.clone());
                merge_into(
                    &mut merged,
                    layer.clone(),
                    &origin,
                    "",
                    &mut BTreeMap::new(),
                );
            }
        }
        let settings = Settings::from_table(merged).context("merging settings layers")?;
        if let Err(error) = check_models(&settings, catalog_dir) {
            if global_alone && !written.iter().any(|(file, _)| is_layer_of(file, global_file)) {
                bail!(
                    "{error:#}; the fault is in {}, which this write does not change: `frank --no-approve config set <key>=<value>` writes that file, so repair the key named there",
                    global_file.display()
                );
            }
            return Err(error);
        }
    }
    Ok(())
}

/// One model entry split into its catalog id and optional thinking level: `id@level`, the one
/// spelling every model-id surface accepts (`frank role set`, `modelRoles.*`, the task tool's
/// `model`). Catalog ids hold no `@`, so the last one separates them — except a leading `@`,
/// which names a `modelRoles` alias, never a level.
pub fn split_model_level(entry: &str) -> (&str, Option<ThinkingLevel>) {
    match entry.rsplit_once('@') {
        Some((id, level)) if !id.is_empty() && !id.starts_with('@') && !level.is_empty() => {
            (id, ThinkingLevel::from_name(level))
        }
        _ => (entry, None),
    }
}

/// One reviewer entry split into its catalog id and optional thinking level.
pub fn split_reviewer(entry: &str) -> (&str, Option<ThinkingLevel>) {
    split_model_level(entry)
}

/// The refusal for a model entry whose `@level` names no thinking level, or `None` when clean.
pub fn model_level_error(entry: &str) -> Option<String> {
    match entry.rsplit_once('@') {
        Some((id, level))
            if !id.is_empty() && !id.starts_with('@') && !level.is_empty() =>
        {
            (ThinkingLevel::from_name(level).is_none()).then(|| {
                format!(
                    "unknown thinking level \"{level}\" in \"{entry}\"; valid levels: off, minimal, low, medium, high, xhigh, max"
                )
            })
        }
        _ => None,
    }
}

/// The refusal for an entry whose `@level` names no thinking level, or `None` when clean.
pub fn reviewer_level_error(entry: &str) -> Option<String> {
    match entry.rsplit_once('@') {
        Some((id, level)) if !id.is_empty() && !level.is_empty() => {
            (ThinkingLevel::from_name(level).is_none()).then(|| {
                format!(
                    "unknown thinking level \"{level}\" in reviewer entry \"{entry}\"; valid levels: off, minimal, low, medium, high, xhigh, max"
                )
            })
        }
        _ => None,
    }
}

/// Every `task.panels` id must name a catalog row and every `@level` must be a known level, in every
/// seat's list, so a typo fails settings load, not a review.
pub fn check_panels(settings: &Settings, agent_dir: &Path) -> Result<()> {
    let panels = &settings.get::<super::task::TaskSettings>().panels;
    if panels.values().all(Vec::is_empty) {
        return Ok(());
    }
    let catalog = frank_ai::catalog::load_lenient(agent_dir)?;
    for (seat, entries) in panels {
        let mut bare_ids: Vec<&str> = Vec::new();
        for entry in entries {
            let (id, _) = split_reviewer(entry);
            if bare_ids.contains(&id) {
                bail!("task.panels.{seat}: duplicate reviewer id \"{id}\"; one entry per model");
            }
            bare_ids.push(id);
            if let Some(error) = reviewer_level_error(entry) {
                bail!("task.panels.{seat}: {error}");
            }
            if let Err(error) = catalog.check_reference(id) {
                bail!("task.panels.{seat}: {error:#}");
            }
        }
    }
    Ok(())
}
