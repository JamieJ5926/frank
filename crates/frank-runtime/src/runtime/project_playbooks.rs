//! The playbooks of one project folder, read for a run that starts in it: a task item's or
//! `frank lane spawn`'s `cwd` or `repo` names another project, whose own `.frank/playbooks` the run
//! reads only when that project is trusted by the rules a run there with no flag meets.

use std::path::Path;

use anyhow::Result;
use frank_loader::playbook;
use frank_loader::skills::SkillSource;
use frank_tools_lanes::spawn_host::ProjectPlaybooks;

use super::setup::Setup;

/// The project at `dir`: its playbooks folder, and its playbooks when `dir` is trusted. Only that folder
/// is read, not the sender's list or the settings' extra paths, so a name the project holds is its own
/// copy. An untrusted project's folder is named but not read.
pub fn lookup(dir: &Path) -> Result<ProjectPlaybooks> {
    let setup = Setup::read_in(dir.to_path_buf(), None)?;
    let relative = Path::new(&setup.app.project_config_dir).join(&setup.app.playbooks_dir_name);
    let folder = dir.join(&relative);
    if !setup.trusted {
        return Ok(ProjectPlaybooks {
            folder,
            trusted: false,
            playbooks: Vec::new(),
        });
    }
    let (playbooks, diagnostics) = playbook::load(&[SkillSource::Dir(folder.clone())]);
    for diagnostic in diagnostics {
        eprintln!(
            "warning: {}: {}",
            diagnostic.path.display(),
            diagnostic.message
        );
    }
    Ok(ProjectPlaybooks {
        folder,
        trusted: true,
        playbooks,
    })
}
