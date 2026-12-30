//! Seams the diagnostics reports need from the CLI, injected so this crate does not depend on the CLI.
//! The CLI implements each trait; no implementation lives here.

/// The update target the CLI resolves from settings and the agent directory. The CLI implements it (the old update engine is not on main yet).
pub trait UpdateTarget: Sized {
    fn resolve(settings: &frank_settings::Settings, agent_dir: &std::path::Path) -> anyhow::Result<Self>;
    fn repo(&self) -> &std::path::Path;
    fn worktree(&self) -> &std::path::Path;
    fn bin_dir(&self) -> &std::path::Path;
    fn install_script(&self) -> &str;
    fn build_inputs_changed(&self, from: &str, to: &str) -> anyhow::Result<bool>;
}

/// The failure text of an assistant reply. The CLI implements it (`run::failure_text` is not on main yet).
pub trait ReplyFailure {
    fn failure_text(reply: &frank_types::AssistantMessage) -> Option<String>;
}
