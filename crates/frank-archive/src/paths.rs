//! The run's path inputs, passed explicitly: the agent and project folders, the session-dir
//! env var and folder name, the settings the run reads, and the judge opener. These explicit
//! inputs replace the old `Setup`, so each function here names what it reads.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The values a run's archive and session functions read, borrowed from the caller.
pub struct RunEnv<'a> {
    pub agent_dir: &'a Path,
    pub cwd: &'a Path,
    pub session_dir_env: &'a str,
    pub sessions_dir_name: &'a str,
    pub settings: &'a frank_settings::Settings,
    pub global: &'a frank_settings::Settings,
    /// The index file the caller resolved, which the run uses in place of `metrics.dbPath` when set.
    pub index_path: Option<&'a Path>,
    /// The archive file the caller resolved, which the run writes in place of `sessionSearch.archivePath` when set.
    pub archive_path: Option<&'a Path>,
    /// The sessions root the caller resolved, which the run uses directly as its scan root in place of resolving one when set.
    pub session_root: Option<&'a Path>,
    /// The `metrics.enabled` the caller resolved at its start, which the catch-up reads in place of the settings when set.
    pub metrics_enabled: Option<bool>,
    pub playbook_of: fn(&str) -> Option<String>,
    pub open_judge: &'a dyn Fn() -> anyhow::Result<Box<dyn frank_judge::Judge>>,
}

/// The directory the session walk covers: `flag`, else the session-dir env var (set but empty
/// is an error naming it), else the `sessionDir` setting (empty counts unset), else the
/// sessions directory under the agent dir. Explicit values resolve against the cwd.
pub fn sessions_root(env: &RunEnv<'_>, flag: Option<&Path>) -> Result<PathBuf> {
    let flag_text = flag
        .map(|dir| {
            dir.to_str()
                .with_context(|| format!("session directory {} is not UTF-8", dir.display()))
        })
        .transpose()?;
    let env_value = std::env::var(env.session_dir_env).ok();
    let env_value =
        frank_config::app::env_path_override(env.session_dir_env, env_value.as_deref())?;
    let explicit = flag_text.or(env_value).or(env
        .settings
        .session_dir
        .as_deref()
        .filter(|value| !value.is_empty()));
    match explicit {
        Some(text) => frank_fs::path_utils::resolve_to_cwd(text, env.cwd),
        None => Ok(env.agent_dir.join(env.sessions_dir_name)),
    }
}
