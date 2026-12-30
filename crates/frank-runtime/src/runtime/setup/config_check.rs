//! `frank config check`: every settings file and every profile, checked the way a launch reads
//! them, with each problem named by its file and key.
//!
//! The check reads files directly and never goes through [`crate::runtime::setup::Setup`], so a
//! broken `settings.toml` cannot stop it. It changes nothing, so running it twice prints the same
//! report.
//! A launch warns about an unknown settings key at most; the check always reports it.

use std::path::{Path, PathBuf};

use anyhow::Result;
use frank_ai::catalog;
use frank_loader::profile::Profiles;

use frank_settings::Layer;

/// What one run of the check read and found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The settings files that exist and were read.
    pub files: Vec<PathBuf>,
    /// The profiles that loaded, shipped and user.
    pub profiles: Vec<String>,
    /// One line per problem, each naming its file.
    pub problems: Vec<String>,
}

/// Checks the agent directory's and the project's settings and every profile, for the process
/// working directory. The profiles check against the seed `init.seedDir` names. A settings file that
/// does not load is named by `check`, so its profiles check against the default seed instead.
pub fn run() -> Result<Report> {
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?;
    let agent_dir = frank_config::app::process_agent_dir(&app)?;
    let cwd = std::env::current_dir()?;
    let project_config = cwd.join(&app.project_config_dir);
    let global = agent_dir.join(frank_settings::FILE);
    let project = project_config.join(frank_settings::FILE);
    let seed = match frank_settings::load(&global, &project, false) {
        Ok(loaded) => frank_settings::assets::seed_dir(&loaded.settings),
        Err(_) => frank_settings::defaults().and_then(|table| {
            let defaults = frank_settings::Settings::from_table(table)?;
            frank_settings::assets::seed_dir(&defaults)
        }),
    };
    let mut report = check(&agent_dir, &project_config, seed.as_deref().ok());
    if let Err(error) = seed {
        report
            .problems
            .push(one_line(&format!("seed directory: {error:#}")));
    }
    Ok(report)
}

/// The check over `agent_dir` and the project config directory `project_config`. `seed` is the seed
/// directory; `None` skips the profile load.
pub fn check(agent_dir: &Path, project_config: &Path, seed: Option<&Path>) -> Report {
    let mut report = Report::default();
    let global = agent_dir.join(frank_settings::FILE);
    let project = project_config.join(frank_settings::FILE);
    for (path, layer) in [(&global, Layer::Global), (&project, Layer::Project)] {
        match frank_settings::check_file(path, layer) {
            Ok(Some(file)) => report.files.push(file),
            Ok(None) => {}
            Err(error) => report.problems.push(one_line(&format!("{error:#}"))),
        }
    }
    match frank_settings::settings_d::settings_d_files(&global) {
        Ok(files) => {
            for path in files {
                match frank_settings::check_file(&path, Layer::Global) {
                    Ok(Some(file)) => report.files.push(file),
                    Ok(None) => {}
                    Err(error) => report.problems.push(one_line(&format!("{error:#}"))),
                }
            }
        }
        Err(error) => report.problems.push(one_line(&format!("{error:#}"))),
    }
    let models = agent_dir.join(catalog::USER_MODELS_FILE);
    report.problems.extend(catalog::load_problems(agent_dir));
    if let Some(parent) = agent_dir.parent() {
        let parent_models = parent.join(catalog::USER_MODELS_FILE);
        if parent_models != models {
            report
                .problems
                .extend(catalog::file_problems(&parent_models));
        }
    }
    let profiles = seed.map(|seed| Profiles::load(agent_dir, seed));
    if let Some(profiles) = &profiles {
        report
            .problems
            .extend(profiles.problems().iter().map(|line| one_line(line)));
        for profile in profiles.all() {
            if let Some(patch) = profile
                .settings
                .iter()
                .find(|patch| patch.profile == profile.name)
            {
                report
                    .problems
                    .extend(frank_settings::validate_patch(patch).1);
            }
        }
        report.profiles = profiles.names().map(str::to_owned).collect();
    }
    if report.problems.is_empty() {
        // The check inspects both layers by name, so it reads the trusted view.
        match frank_settings::load(&global, &project, true) {
            Ok(loaded) => {
                if let Some(profiles) = &profiles {
                    report
                        .problems
                        .extend(profiles.select(&loaded.settings.active_profile).diagnostics);
                }
                // The chat draws with this theme and falls back when it fails; the check says so.
                let theme = loaded.settings.theme_name();
                if let Err(error) = frank_theme::chat_theme::resolve_chat(theme, agent_dir) {
                    report.problems.push(one_line(&format!("{error:#}")));
                }
            }
            // A load that fails at runtime is a problem here too, so `config check` reports what
            // a run would refuse (an fx preset that names no built-in or `fxPresets` row, for one).
            Err(error) => report.problems.push(one_line(&format!("{error:#}"))),
        }
    }
    report
}

/// A parser message spans several lines; a report line is one.
fn one_line(message: &str) -> String {
    message.split_whitespace().collect::<Vec<_>>().join(" ")
}
