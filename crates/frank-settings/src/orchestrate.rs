use super::*;

/// The `[orchestrate]` table: the orchestrate store `frank orch` reads when it is given no `--store`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct OrchestrateSettings {
    pub store: String,
}

pub const ROWS: &[SettingMeta] = &[SettingMeta {
    id: "orchestrate.store",
    category: Category::Build,
    ty: SettingTy::Path,
    default: "",
    doc: "The orchestrate store directory for `frank orch`. `ORCH_STORE` overrides it. Empty means unset, and `frank orch` then refuses unless `--store` is given. Global layer only: every request in a scope must find the same store.",
    project_settable: false,
    apply: Apply::NewProcess,
    scope: Scope::Machine,
}];

impl Group for OrchestrateSettings {
    type Doc = Settings;
    const KEY: &'static str = "orchestrate";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"store = ""
"#;
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let orchestrate = settings.get::<OrchestrateSettings>();
    Some(match id {
        "orchestrate.store" => orchestrate.store.clone(),
        _ => return None,
    })
}
