use super::*;

/// The `[media]` table: the time budgets of the `generate_image` and `tts` tools.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MediaSettings {
    /// Seconds one `generate_image` call may run.
    pub image_timeout_secs: u64,
    /// Seconds one `tts` call may run.
    pub speech_timeout_secs: u64,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "media.imageTimeoutSecs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "180",
        doc: "Seconds one `generate_image` call may run. A value of 0 counts as 1. A non-zero `loop.toolTimeoutSecs` replaces it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "media.speechTimeoutSecs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "60",
        doc: "Seconds one `tts` call may run. A value of 0 counts as 1. A non-zero `loop.toolTimeoutSecs` replaces it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let media = settings.get::<MediaSettings>();
    Some(match id {
        "media.imageTimeoutSecs" => media.image_timeout_secs.to_string(),
        "media.speechTimeoutSecs" => media.speech_timeout_secs.to_string(),
        _ => return None,
    })
}

impl Group for MediaSettings {
    type Doc = Settings;
    const KEY: &'static str = "media";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"imageTimeoutSecs = 180
speechTimeoutSecs = 60
"#;
}
