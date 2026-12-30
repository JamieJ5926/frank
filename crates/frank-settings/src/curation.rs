use super::*;

/// The `[curation]` table: where a source keeps its layered profiles, the order the toolchain probe
/// reports, and the bounds one `frank curation find` scan runs under.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CurationSettings {
    pub profiles_dir: String,
    pub toolchain_order: Vec<String>,
    pub find_cap: usize,
    pub skip_dirs: Vec<String>,
    pub ledgers: Vec<String>,
    pub harness_roots: Vec<String>,
    pub harness_skip: Vec<String>,
    pub tool_roots: Vec<String>,
    pub foreign_roots: Vec<String>,
    pub max_line_bytes: usize,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "curation.profilesDir",
        category: Category::Skills,
        ty: SettingTy::Str,
        default: "profiles",
        doc: "Directory under the curated source that holds the layered profiles: `system/instructions/*.md`, `roles/<name>/instructions/<name>.md` and `subroles/<name>/instructions/<name>.md`. Shared entries resolve under its `shared/` directory.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "curation.toolchainOrder",
        category: Category::Skills,
        ty: SettingTy::List("str"),
        default: r#"["rust", "node", "python", "go", "make"]"#,
        doc: "Order the toolchain probe reports a source's toolchains in. A name outside rust, node, python, go and make is a refusal, and the probe then runs in that default order.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "curation.findCap",
        category: Category::Skills,
        ty: SettingTy::Int,
        default: "200",
        doc: "Most citations one stage of a `frank curation find` scan records before that stage stops; every stage gets its own cap. Must be at least 1; `0` fails the settings load.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "curation.skipDirs",
        category: Category::Skills,
        ty: SettingTy::List("str"),
        default: r#"["target", ".git", "node_modules"]"#,
        doc: "Directory names a curation scan never descends into.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "curation.ledgers",
        category: Category::Skills,
        ty: SettingTy::List("str"),
        default: r#"[]"#,
        doc: "Files and directories a `frank curation find` scan reads for the instruction and research stages (stage 2): review ledgers, retro inboxes, recall stores. Each entry is absolute, `~/`-relative or relative to the scanned source.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "curation.harnessRoots",
        category: Category::Skills,
        ty: SettingTy::List("str"),
        default: r#"[]"#,
        doc: "Directories the harness stage (stage 3) scans besides the agent directory, which is always scanned. Each entry is absolute, `~/`-relative or relative to the scanned source.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "curation.harnessSkip",
        category: Category::Skills,
        ty: SettingTy::List("str"),
        default: r#"["lanes", "scratch", "update", "sessions"]"#,
        doc: "Directories under the agent directory the harness stage (stage 3) never reads: lane worktrees and the update worktree are copies of the repository, which stages 1 and 6 already read, `scratch` holds tool-output caches, and `sessions` holds transcripts, which `frank sessions search --transcripts` searches. Each entry is relative to the agent directory.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "curation.toolRoots",
        category: Category::Skills,
        ty: SettingTy::List("str"),
        default: r#"["~/.local/bin"]"#,
        doc: "Directories the tool stage (stage 4) scans for installed tools. Each entry is absolute, `~/`-relative or relative to the scanned source.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "curation.foreignRoots",
        category: Category::Skills,
        ty: SettingTy::List("str"),
        default: r#"[]"#,
        doc: "Directories of other harnesses or projects the stage 5 scan reads for prior art, besides `<agent dir>/skills` and `<agent dir>/hooks`, which are always read. Each entry is absolute, `~/`-relative or relative to the scanned source.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "curation.maxLineBytes",
        category: Category::Skills,
        ty: SettingTy::Int,
        default: "1048576",
        doc: "Bytes one line of a file a `frank curation find` scan reads may hold. A longer line stops the scan of that file; the lines before it still count.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "curation.profilesDir" => settings.get::<CurationSettings>().profiles_dir.clone(),
        "curation.toolchainOrder" => settings.get::<CurationSettings>().toolchain_order.join(","),
        "curation.findCap" => settings.get::<CurationSettings>().find_cap.to_string(),
        "curation.skipDirs" => settings.get::<CurationSettings>().skip_dirs.join(","),
        "curation.ledgers" => settings.get::<CurationSettings>().ledgers.join(","),
        "curation.harnessRoots" => settings.get::<CurationSettings>().harness_roots.join(","),
        "curation.harnessSkip" => settings.get::<CurationSettings>().harness_skip.join(","),
        "curation.toolRoots" => settings.get::<CurationSettings>().tool_roots.join(","),
        "curation.foreignRoots" => settings.get::<CurationSettings>().foreign_roots.join(","),
        "curation.maxLineBytes" => settings
            .get::<CurationSettings>()
            .max_line_bytes
            .to_string(),
        _ => return None,
    })
}

impl Group for CurationSettings {
    type Doc = Settings;
    const KEY: &'static str = "curation";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# `frank curation`: where a source keeps its layered profiles, the order the toolchain probe
# reports, and the bounds one `frank curation find` scan runs under.
profilesDir = "profiles"
toolchainOrder = ["rust", "node", "python", "go", "make"]
# Citations per stage. Must be at least 1; zero fails the settings load.
findCap = 200
skipDirs = ["target", ".git", "node_modules"]
# Roots one `frank curation find` scan reads. `<agent dir>` is always a harness root, and
# `<agent dir>/skills` and `<agent dir>/hooks` are always foreign roots; these lists add to them.
ledgers = []
harnessRoots = []
# Agent-dir folders stage 3 skips: repository copies, tool-output caches and transcripts.
harnessSkip = ["lanes", "scratch", "update", "sessions"]
toolRoots = ["~/.local/bin"]
foreignRoots = []
maxLineBytes = 1048576
"#;
}
