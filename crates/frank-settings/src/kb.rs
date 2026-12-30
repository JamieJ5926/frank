use super::*;

/// The `[kb]` table: the knowledge base of cited findings.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KbSettings {
    pub dir: String,
    pub stale_days: u64,
    pub map: String,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "kb.dir",
        category: Category::Sessions,
        ty: SettingTy::Path,
        default: "",
        doc: "Directory of the knowledge base: one markdown file per entry, `<id>.md`, with the claim's frontmatter. Set it in the global `settings.toml` of the agent directory. A relative path resolves against each worktree, so a shared vault needs an absolute or `~` path; `~` expands to the home directory. `frank kb add` writes here and `frank kb search` and the `kb` tool read here. Empty means the `kb-received` folder under the agent folder, where a placement from another machine writes the research map; with no map there, the `kb` tool is left out of the run. For further document folders, set `sessionSearch.docRoots` (global layer only).",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "kb.map",
        category: Category::Sessions,
        ty: SettingTy::Path,
        default: "MAP.md",
        doc: "File of the research map under kb.dir, read by `frank kb map`. A relative path resolves against kb.dir; `frank kb map` reads it and builds no index.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "kb.staleDays",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "30",
        doc: "Days after an entry's earliest source retrieval past which `frank kb search` marks the entry stale. Staleness marks an entry; it never hides one.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
];

impl Group for KbSettings {
    type Doc = Settings;
    const KEY: &'static str = "kb";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"dir = ""
staleDays = 30
map = "MAP.md"
"#;
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let kb = settings.get::<KbSettings>();
    Some(match id {
        "kb.dir" => kb.dir.clone(),
        "kb.map" => kb.map.clone(),
        "kb.staleDays" => kb.stale_days.to_string(),
        _ => return None,
    })
}
