use super::*;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReviewSettings {
    pub wait_timeout_secs: u64,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "review.waitTimeoutSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "1800",
        doc: "Seconds `/review` waits for its reviewer lanes before it posts the ones still running and frees the chat's report slot. 0 waits with no deadline.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "review.waitTimeoutSecs" => settings.get::<ReviewSettings>().wait_timeout_secs.to_string(),
        _ => return None,
    })
}

impl Group for ReviewSettings {
    type Doc = Settings;
    const KEY: &'static str = "review";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Seconds `/review` waits for those lanes before it reports the ones still running. 0 waits with no deadline.
waitTimeoutSecs = 1800
"#;
}
