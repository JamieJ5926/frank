use super::*;

/// Which lanes the Agents tab lists, from `panel.agentsScope`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PanelAgentsScope {
    Cwd,
    All,
}

impl PanelAgentsScope {
    /// The word `panel.agentsScope` takes for this scope.
    pub fn name(self) -> &'static str {
        match self {
            Self::Cwd => "cwd",
            Self::All => "all",
        }
    }
}
