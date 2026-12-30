//! v2's extensions view as old Frank's Extensions tab and its Skills section: the connected
//! extensions and the skills the run loaded, in the row shape the tab's painters already take.

use std::path::{Path, PathBuf};

use frank_archive::session_archive::FRANK_SOURCE;
use frank_loader::plugins;
use frank_runtime::runtime::setup::Setup;
use frank_sidebar::extensions::{self, Entry};
use frank_sidebar::skills::{self, SkillEntry, SkillInventory};
use frank_panel_wire::{ExtensionsView, LoadedExtensionView, SkillView};

use super::super::Ui;

pub(super) fn publish(ui: &Ui<'_>) {
    let Some(document) = ui.document.as_ref() else {
        extensions::publish_snapshot(false, Vec::new(), Vec::new(), Vec::new());
        return;
    };
    publish_view(document.extensions.as_ref());
}

/// Publishes the Extensions tab and the Skills inventory from one extensions view, a feed's or the
/// one a standalone host read from disk. The chat, `frank panel` and `frank --tab` all call it, so
/// the skills list leaves its loading state in each.
pub(crate) fn publish_view(view: Option<&ExtensionsView>) {
    let plugins = view.map(extension_rows).unwrap_or_default();
    let mut entries = plugins.clone();
    entries.extend(view.map(skill_rows).unwrap_or_default());
    extensions::publish_snapshot(true, entries, plugins, Vec::new());
    let cwd = std::env::current_dir().ok();
    skills::publish_inventory(inventory(view, cwd.as_deref()));
}

/// The extensions section a standalone host reads from disk: the skills the chat's own loader
/// finds, the configured plugins' skills among them. No chat runs here, so no extension is loaded
/// and which would be is unknown. `None` when the skills cannot be loaded.
pub(crate) fn standalone_view(setup: &Setup) -> Option<ExtensionsView> {
    // Lenient, as the standalone rules read is: the loader's warnings are dropped.
    let mut warnings = Vec::new();
    // Plugin roots that cannot be resolved leave the tab drawing without them.
    let (plugins, _) = plugins::discover(&setup.plugin_roots().unwrap_or_default());
    let plugin_skills: Vec<PathBuf> = plugins
        .into_iter()
        .filter_map(|plugin| plugin.skills)
        .collect();
    let skills = setup
        .skills_collecting(&mut warnings, &plugin_skills)
        .ok()?
        .into_iter()
        .map(|skill| SkillView {
            path: skill.file_path.display().to_string(),
            name: skill.name,
            source: FRANK_SOURCE.to_owned(),
            description: skill.description,
        })
        .collect();
    Some(ExtensionsView {
        loaded: Vec::new(),
        skills,
        tabs: Vec::new(),
        loaded_unknown: true,
    })
}

fn extension_rows(view: &ExtensionsView) -> Vec<Entry> {
    view.loaded.iter().map(extension_row).collect()
}

/// Old Frank's Plugins rows: `kind` is the harness that supplied the extension, and a connected
/// extension is `loaded` there. A failure keeps its reason as the row's note, which the detail
/// pane prints as the error.
fn extension_row(row: &LoadedExtensionView) -> Entry {
    let (state, note) = match row.state.strip_prefix("failed:") {
        Some(reason) => ("failed".to_owned(), reason.trim().to_owned()),
        None => ("loaded".to_owned(), String::new()),
    };
    Entry {
        kind: row.harness.clone(),
        name: row.name.clone(),
        provides: row.provides.clone(),
        path: String::new(),
        note,
        state,
        identity: String::new(),
    }
}

/// The skills list under the tab's counts: `kind` `skill` and the loaded source as the note, which
/// is the label old Frank's own Frank-sourced scan wrote.
fn skill_rows(view: &ExtensionsView) -> Vec<Entry> {
    view.skills
        .iter()
        .map(|skill| Entry {
            kind: "skill".to_owned(),
            name: skill.name.clone(),
            provides: skill.description.clone(),
            path: skill.path.clone(),
            note: skill.source.clone(),
            state: "loaded".to_owned(),
            identity: String::new(),
        })
        .collect()
}

/// The Skills section's inventory. Every entry is one the run loaded, so each is `installed`; the
/// source tag is the one old Frank's scan used, decided by whether the skill sits under the cwd.
fn inventory(view: Option<&ExtensionsView>, cwd: Option<&Path>) -> SkillInventory {
    let entries: Vec<SkillEntry> = view
        .map(|view| {
            view.skills
                .iter()
                .map(|skill| skill_entry(skill, cwd))
                .collect()
        })
        .unwrap_or_default();
    let project = entries
        .iter()
        .filter(|entry| entry.source == "project")
        .count();
    SkillInventory {
        project_missing: project == 0,
        home_missing: project == entries.len(),
        installed: true,
        entries,
    }
}

fn skill_entry(skill: &SkillView, cwd: Option<&Path>) -> SkillEntry {
    SkillEntry {
        name: skill.name.clone(),
        description: skill.description.clone(),
        source: skill_source(&skill.path, cwd),
        installed: true,
    }
}

fn skill_source(path: &str, cwd: Option<&Path>) -> &'static str {
    let Some(cwd) = cwd else {
        return "home";
    };
    let expanded = path
        .strip_prefix("~/")
        .and_then(|rest| std::env::var_os("HOME").map(|home| Path::new(&home).join(rest)));
    let path = expanded.unwrap_or_else(|| PathBuf::from(path));
    if path.starts_with(cwd) {
        "project"
    } else {
        "home"
    }
}
