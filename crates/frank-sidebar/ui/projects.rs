//! The project registry the panel feed sets: each project's canonical folder, the member folders it covers, its display
//! name, its colour index and its owning chat. Every tab reads a project's name and colour from here, so one project
//! draws one name and one colour everywhere. An empty registry names and colours nothing, and each caller keeps its own
//! fallback.

use std::path::Path;
use std::sync::{OnceLock, RwLock};

/// One project as the panel feed resolved it. `colour` is the xterm-256 index of the shared project palette.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectEntry {
    pub folder: String,
    pub folders: Vec<String>,
    pub name: String,
    pub colour: u8,
    pub chat: Option<String>,
}

static PROJECTS: OnceLock<RwLock<Vec<ProjectEntry>>> = OnceLock::new();

/// Replaces the registry with `entries`. The Agents tree keeps its names in a cache, so a changed registry rebuilds it.
pub fn set_projects(entries: Vec<ProjectEntry>) {
    let changed = {
        let mut current = PROJECTS
            .get_or_init(|| RwLock::new(Vec::new()))
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let changed = *current != entries;
        *current = entries;
        changed
    };
    if changed {
        crate::ui::tabs::agent_subscribe::rebuild_cache();
    }
}

/// Reads the entry `folder` belongs to. An entry whose own folder is `folder` wins; else the entry whose member folder
/// holds `folder` with the most path components, the portal's rule.
fn with_entry<R>(folder: &str, read: impl FnOnce(&ProjectEntry) -> R) -> Option<R> {
    let entries = PROJECTS.get()?.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = Path::new(folder);
    let mut best: Option<(usize, &ProjectEntry)> = None;
    for entry in entries.iter() {
        if entry.folder == folder {
            return Some(read(entry));
        }
        let depth = std::iter::once(&entry.folder)
            .chain(&entry.folders)
            .filter(|member| path.starts_with(member.as_str()))
            .map(|member| Path::new(member.as_str()).components().count())
            .max();
        if let Some(depth) = depth {
            match best {
                Some((best_depth, _)) if best_depth >= depth => {}
                _ => best = Some((depth, entry)),
            }
        }
    }
    best.map(|(_, entry)| read(entry))
}

/// The display name of the project `folder` belongs to; None when the registry names none.
pub(crate) fn project_label(folder: &str) -> Option<String> {
    with_entry(folder, |entry| entry.name.clone()).filter(|name| !name.trim().is_empty())
}

/// The canonical folder of the project `folder` belongs to; None when the registry names none.
pub(crate) fn project_key(folder: &str) -> Option<String> {
    with_entry(folder, |entry| entry.folder.clone())
}

/// `folder`'s canonical folder when the registry names its project, else `folder` itself.
pub(crate) fn canonical_project(folder: &str) -> String {
    project_key(folder).unwrap_or_else(|| folder.to_owned())
}

/// The colour index of the project `folder` belongs to; None when the registry names none.
pub(crate) fn project_colour_index(folder: &str) -> Option<u8> {
    with_entry(folder, |entry| entry.colour)
}
