use super::*;

/// The landing scripts, read where a landing runs: `landScript` lands one branch, `landBatchScript`
/// lands several heads as one batch. Both are global-only keys, so a project layer never sets them.
/// Empty means not configured.
pub struct LandingScripts {
    pub lander: String,
    pub batch: String,
    /// `task.carGated` from the merged settings.
    pub car_gated: bool,
    /// The `frank land` a project with no `lander` lands its heads by. `None` when the project does not land here.
    pub project: Option<ProjectLander>,
}

/// The `frank` binary and the project's main checkout a `frank land <branch>` runs in.
pub struct ProjectLander {
    pub frank: PathBuf,
    pub checkout: PathBuf,
}

impl LandingScripts {
    pub fn of(task: &TaskSettings) -> Self {
        Self {
            lander: task.land_script.clone(),
            batch: task.land_batch_script.clone(),
            car_gated: task.car_gated,
            project: None,
        }
    }
}

/// The landing scripts the global settings file names, for a caller with no loaded settings.
pub fn landing_scripts() -> anyhow::Result<LandingScripts> {
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?;
    let agent_dir = frank_config::app::process_agent_dir(&app)?;
    let global = agent_dir.join(FILE);
    let loaded = load(&global, &global, false)?;
    Ok(LandingScripts::of(loaded.settings.get::<TaskSettings>()))
}
