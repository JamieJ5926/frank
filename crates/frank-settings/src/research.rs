use super::*;

/// The `[research]` table: research behaviour in playbooks.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResearchSettings {
    pub online: bool,
    pub prior_art: bool,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "research.online",
        category: Category::Skills,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the hillclimb and perf-issue playbooks render their online-research instructions (the `researchOnline` template flag). `false` leaves those blocks out. A `Research: on` or `Research: off` line in a job's brief overrides this setting for that job.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "research.priorArt",
        category: Category::Skills,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the bug-fixer and feature-builder briefs render their bounded external prior-art instructions (the `priorArtOnline` template flag). `false` leaves that bullet out. A `Prior art: on` or `Prior art: off` line in a job's brief overrides this setting for that job.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

impl Group for ResearchSettings {
    type Doc = Settings;
    const KEY: &'static str = "research";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = "online = true\npriorArt = true\n";
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    match id {
        "research.online" => Some(settings.get::<ResearchSettings>().online.to_string()),
        "research.priorArt" => Some(settings.get::<ResearchSettings>().prior_art.to_string()),
        _ => None,
    }
}
