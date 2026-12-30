use super::*;

/// Which chat design the transcript and composer draw, from `chat.design`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatDesign {
    #[default]
    Classic,
    Redesign,
}

impl ChatDesign {
    /// The value `chat.design` is written as.
    pub fn name(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Redesign => "redesign",
        }
    }
}

pub const ROWS: &[SettingMeta] = &[SettingMeta {
    id: "chat.design",
    category: Category::Chat,
    ty: SettingTy::Enum(&["classic", "redesign"]),
    default: "classic",
    doc: "Which chat design draws. `classic` (the default) is the old look; `redesign` is the new one. A settings-file edit is picked up by the chat's look poll.",
    project_settable: true,
    apply: Apply::Live,
    scope: Scope::Machine,
}];
