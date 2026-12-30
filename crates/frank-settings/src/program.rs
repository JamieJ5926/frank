use super::*;

/// The orchestration store the program tables are imported from. See `frank usage --units`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct ProgramSettings {
    pub store: Option<String>,
    pub repo: Option<String>,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "program.store",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "unset",
        doc: "The orchestration store the session archive imports for `frank usage --units`: the directory holding the program's `units.tsv` and `ledger.tsv`. A relative path resolves against the directory the command runs in. Empty imports no unit or verdict row, and the `--landings` rows, which come from `program.repo`'s tags, are imported only when this is set. The build log is not read from here: it is `builds.tsv` in the agent data dir.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "program.repo",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "unset",
        doc: "The checkout whose `land/*` tags name the landings the program tables record. A relative path resolves against the directory the command runs in. Empty reads the tags of the directory the command runs in.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

impl Group for ProgramSettings {
    type Doc = Settings;
    const KEY: &'static str = "program";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = "";
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let program = settings.get::<ProgramSettings>();
    Some(match id {
        "program.store" => text_or_unset(&program.store),
        "program.repo" => text_or_unset(&program.repo),
        _ => return None,
    })
}
