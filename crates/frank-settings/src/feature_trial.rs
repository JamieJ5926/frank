use super::*;

/// The usage trial `tools/feature-trial.py` gives each landed feature.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FeatureTrialSettings {
    /// Length in days of the trial. Unset: the script exits non-zero and says so.
    pub days: Option<u32>,
}

pub const ROWS: &[SettingMeta] = &[SettingMeta {
    id: "featureTrial.days",
    category: Category::Build,
    ty: SettingTy::Int,
    default: "unset (required)",
    doc: "Length in days of the usage trial that each landed feature gets. The script reads it from the `[featureTrial]` table of `$FRANK_CODING_AGENT_DIR/settings.toml`; when the key is missing the script exits non-zero and says it is unset.",
    project_settable: false,
    apply: Apply::NewProcess,
    scope: Scope::Machine,
}];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "featureTrial.days" => settings
            .get::<FeatureTrialSettings>()
            .days
            .map_or_else(|| "unset".to_owned(), |days| days.to_string()),
        _ => return None,
    })
}

impl Group for FeatureTrialSettings {
    type Doc = Settings;
    const KEY: &'static str = "featureTrial";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = "";
}
