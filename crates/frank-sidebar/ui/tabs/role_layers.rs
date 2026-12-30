//! The Roles view's layer row: which source a role's spec came from.

use frank_loader::RoleSpec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerSource {
    RoleFile,
    RoleAndSubrole,
    ModelsToml,
    Embedded,
    Unresolved,
}
impl LayerSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RoleFile => "layer:role",
            Self::RoleAndSubrole => "layer:role__sub",
            Self::ModelsToml => "models.toml",
            Self::Embedded => "embedded",
            Self::Unresolved => "none",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedLayer {
    pub role: String,
    pub subrole: Option<String>,
    pub spec: RoleSpec,
    pub source: LayerSource,
    pub error: Option<String>,
}

pub fn model_known(known: &[String], id: &str) -> bool {
    let id = id.trim();
    !id.is_empty() && known.iter().any(|item| item == id)
}
