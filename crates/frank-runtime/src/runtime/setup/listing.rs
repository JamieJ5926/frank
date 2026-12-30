//! The settings keys as one row each: the value the setup resolves, the registry default and the
//! layer that set it. `frank config show` prints these rows and the panel's Settings tab draws
//! them, so both read the same registry and the same resolution.

use anyhow::Result;
use frank_panel_wire::{SettingSource, SettingView};
use serde::Serialize;
use std::collections::HashMap;

use crate::runtime::setup::Setup;
use frank_settings::{Loaded, Origin, is_layer_of, registry, value_of};
use frank_config::meta::{Apply, Category, SettingMeta, SettingTy};
use frank_loader::profile::{PROFILE_FILE, PROFILES_DIR};

/// One row per registry entry, in registry order.
pub fn rows(setup: &Setup) -> Result<Vec<SettingView>> {
    registry().iter().map(|meta| row(setup, meta)).collect()
}

/// The rows grouped by category, in `Category::ALL` order, registry order within each group.
pub fn sections(setup: &Setup) -> Result<Vec<(Category, Vec<SettingView>)>> {
    Category::ALL
        .iter()
        .map(|&category| {
            let rows = registry()
                .iter()
                .filter(|meta| meta.category == category)
                .map(|meta| row(setup, meta))
                .collect::<Result<Vec<_>>>()?;
            Ok((category, rows))
        })
        .collect()
}

/// One `SettingView` joined with its registry `project_settable` flag: the structured form of a
/// row, for `frank config show --json`, which prints the flag beside the masked value and source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectedSetting {
    #[serde(flatten)]
    pub view: SettingView,
    pub project_settable: bool,
}

/// [`sections`] with each row joined to its `SettingMeta.project_settable`, in the same order.
pub fn projected_sections(setup: &Setup) -> Result<Vec<(Category, Vec<ProjectedSetting>)>> {
    let project_settable: HashMap<&str, bool> = registry()
        .iter()
        .map(|meta| (meta.id, meta.project_settable))
        .collect();
    sections(setup)?
        .into_iter()
        .map(|(category, rows)| {
            Ok((
                category,
                rows.into_iter()
                    .map(|view| ProjectedSetting {
                        project_settable: project_settable
                            .get(view.id.as_str())
                            .copied()
                            .unwrap_or(false),
                        view,
                    })
                    .collect(),
            ))
        })
        .collect()
}

/// The line `frank config show` prints for `row`: `id = value (source)`.
pub fn line(row: &SettingView) -> String {
    format!("{} = {} ({})", row.id, row.value, row.source.label())
}

fn row(setup: &Setup, meta: &SettingMeta) -> Result<SettingView> {
    let shown = shown(setup, meta);
    let raw = value_of(&shown.settings, &setup.app, meta.id)?;
    let credential = credential(meta.id);
    Ok(SettingView {
        id: meta.id.to_owned(),
        table: meta
            .id
            .split_once('.')
            .map_or("general", |(table, _)| table)
            .to_owned(),
        category: meta.category.label().to_owned(),
        write_to: write_to(setup, meta),
        value: if credential { mask(&raw) } else { raw },
        default: meta.default.to_owned(),
        source: source(setup, shown, meta.id),
        credential,
        doc: (!meta.doc.is_empty()).then(|| meta.doc.to_owned()),
        applies: applies(meta.apply),
    })
}

/// Where a write to `meta` lands. Only the toggle rows have a write target: every `bool` key, which
/// Space flips, and `fx.startup.preset`, which Space cycles. A value the project layer set writes
/// that layer, because a global or profile write would not change the row. A `settings.d` fragment
/// that sets the key writes that fragment. Otherwise the active profile's `profile.toml` when
/// that file is on disk, else global. A shipped profile with no file of its own writes global.
fn write_to(setup: &Setup, meta: &SettingMeta) -> String {
    if !(meta.ty == SettingTy::Bool || meta.id == "fx.startup.preset") {
        return String::new();
    }
    let shown = shown(setup, meta);
    if let Some(Origin::File(path)) = shown.origin(meta.id)
        && let Ok(rel) = path.strip_prefix(setup.agent_dir.join("settings.d"))
        && let Some(name) = rel.to_str()
    {
        return format!("fragment:{name}");
    }
    if matches!(source(setup, shown, meta.id), SettingSource::Project) {
        return "project".to_owned();
    }
    let name = &setup.loaded.settings.active_profile;
    if !name.is_empty()
        && setup
            .agent_dir
            .join(PROFILES_DIR)
            .join(name)
            .join(PROFILE_FILE)
            .is_file()
    {
        format!("profile:{name}")
    } else {
        "global".to_owned()
    }
}

/// The layer a key's displayed value and source come from. `defaultProjectTrust` is read from the
/// global layer alone, so only the global load shows it.
fn shown<'a>(setup: &'a Setup, meta: &SettingMeta) -> &'a Loaded {
    if meta.project_settable {
        &setup.loaded
    } else {
        &setup.global_only
    }
}

/// The layer whose value won, as the document's word for it. `defaultModel` with no origin is the
/// app config's own value, which `settings::load` records no origin for.
fn source(setup: &Setup, shown: &Loaded, id: &str) -> SettingSource {
    match shown.origin(id) {
        None if id == "defaultModel" => SettingSource::App,
        None => SettingSource::Builtin,
        Some(Origin::Profile(name)) => SettingSource::Profile(name.clone()),
        Some(Origin::Overlay) => SettingSource::Overlay,
        Some(Origin::File(path))
            if is_layer_of(path, &setup.global_file)
                || path.strip_prefix(setup.agent_dir.join("settings.d")).is_ok() =>
        {
            SettingSource::Global
        }
        Some(Origin::File(_)) => SettingSource::Project,
    }
}

/// The `settings.d/<file>` label of a key whose winning origin is a settings.d file. `SettingSource`
/// has no per-file variant (it is the panel's wire enum), so `frank config show` substitutes this
/// label over `source`.
pub fn settings_d_label(setup: &Setup, id: &str) -> Option<String> {
    let meta = frank_settings::lookup(id)?;
    match shown(setup, meta).origin(id)? {
        Origin::File(path) if path.strip_prefix(setup.agent_dir.join("settings.d")).is_ok() => {
            Some(frank_settings::settings_d::display_path(&setup.agent_dir, path))
        }
        _ => None,
    }
}

/// Whether the key holds a secret, by its own name. Only the last dot-segment counts, so
/// `login.anthropic.tokenUrl` is a URL and stays out.
fn credential(id: &str) -> bool {
    let name = id.rsplit('.').next().unwrap_or(id);
    matches!(
        name,
        "apiKey" | "apiKeyCommand" | "token" | "secret" | "password"
    )
}

/// When a changed value takes effect, as the row words it. `None` for a live key, which applies at once.
fn applies(apply: Apply) -> Option<String> {
    match apply {
        Apply::Live => None,
        Apply::NextTurn => Some("next turn".to_owned()),
        Apply::NewAgent => Some("new agent".to_owned()),
        Apply::NewProcess => Some("next start".to_owned()),
    }
}

/// What a credential row shows in place of its value: whether one is set, never the value.
fn mask(raw: &str) -> String {
    if raw.is_empty() || raw == "unset" {
        "unset".to_owned()
    } else {
        "set".to_owned()
    }
}
