//! The rule files a run loads, moved out of `setup.rs` unchanged; `setup` re-exports them.

use super::*;

/// The rule files under the trusted project's config directory (when trusted) and the agent
/// directory, project first. Each warning is pushed to `warnings`.
pub fn load_rules(
    agent_dir: &Path,
    project_config: Option<&Path>,
    warnings: &mut Vec<String>,
) -> Vec<rules::RuleFile> {
    if safe::active() {
        return Vec::new();
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(dir) = project_config {
        roots.push(dir.to_path_buf());
    }
    roots.push(agent_dir.to_path_buf());
    rules::load(&roots, warnings)
}

/// One `load_rules` read, its warnings and the run's context files, for the builds that share them.
pub(crate) struct LoadedRules {
    pub(crate) rules: Vec<rules::RuleFile>,
    pub(crate) warnings: Vec<String>,
    /// The context files the run's prompt embeds: the seat's when a seat runs, else the root's.
    pub(crate) context: Vec<context::ContextFile>,
}

/// `load_rules` and the run's context files on the blocking pool, off the daemon's one runtime thread.
/// `seat` is the lane's seat name (`None` for the root), resolved in `generation`, the generation the
/// run builds its prompt from, so the context files and that prompt name the same seat.
pub(crate) async fn read_rules(generation: &Generation, seat: Option<&str>) -> Result<LoadedRules> {
    let setup = Arc::clone(&generation.setup);
    let seat = named_seat(generation, seat)?.cloned();
    let project_config = setup.project_config();
    Ok(tokio::task::spawn_blocking(move || {
        let mut warnings = Vec::new();
        let rules = load_rules(&setup.agent_dir, project_config.as_deref(), &mut warnings);
        let context = match &seat {
            Some(seat) => crate::context_sections::context_files_for_seat(&setup, seat),
            None => crate::context_sections::root_context_files(&setup),
        };
        LoadedRules { rules, warnings, context }
    })
    .await?)
}
