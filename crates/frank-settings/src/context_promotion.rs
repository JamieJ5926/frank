use super::*;

/// The context-promotion settings, from the `[contextPromotion]` settings table.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextPromotionSettings {
    pub enabled: bool,
}

pub const ROWS: &[SettingMeta] = &[SettingMeta {
    id: "contextPromotion.enabled",
    category: Category::Context,
    ty: SettingTy::Bool,
    default: "false",
    doc: "On a context overflow, switch to the active model's contextPromotionTarget (a model row key) and retry once before compaction. A target must have a larger contextWindow and a usable credential; the switch is for this session and is not saved to modelRoles. Needs compaction.enabled, since an overflow is recovered only then.",
    project_settable: true,
    apply: Apply::NextTurn,
    scope: Scope::Agent,
}];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "contextPromotion.enabled" => settings
            .get::<ContextPromotionSettings>()
            .enabled
            .to_string(),
        _ => return None,
    })
}

impl Group for ContextPromotionSettings {
    type Doc = Settings;
    const KEY: &'static str = "contextPromotion";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"enabled = false
"#;
}
