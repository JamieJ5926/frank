//! The web portal's plan facts of a project: its notes folder and whether its plan file is parked. A project's name and
//! colour come from `frank_panel_wire::project`, the rule the daemon feed resolves for every surface.

use std::path::{Path, PathBuf};

use frank_panel_wire::project::{plan_in, plan_is_parked};
use frank_settings::update::UpdateSettings;

/// The configured update remote and branch. If an unrelated settings error stops the full load,
/// the portal can still report landed work using the registered defaults.
pub fn update_ref_parts(agent_dir: &Path) -> Option<(String, String)> {
    let file = agent_dir.join(frank_settings::FILE);
    if let Ok(loaded) = frank_settings::load(&file, &file, false) {
        let update = loaded.settings.get::<UpdateSettings>();
        return Some((update.remote.clone(), update.branch.clone()));
    }
    Some((
        frank_settings::lookup("update.remote")?.default.to_owned(),
        frank_settings::lookup("update.branch")?.default.to_owned(),
    ))
}

/// The notes facts of one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectNotes {
    /// The project's notes folder, as the caller gave it; `None` when the project has none.
    pub notes: Option<PathBuf>,
    /// The plan file's parked line is present.
    pub parked: bool,
}

/// The notes facts of a project whose notes folder is `notes`. `plan_files` are the plan file names to look for under
/// the notes folder, in order; the first of them there gives the parked mark, else the first plan or index by name. A
/// missing plan file is not an error.
pub fn notes_of(notes: Option<PathBuf>, plan_files: &[String]) -> ProjectNotes {
    let parked = notes
        .as_deref()
        .and_then(|dir| plan_in(dir, plan_files))
        .is_some_and(|plan| plan_is_parked(&plan));
    ProjectNotes { parked, notes }
}
