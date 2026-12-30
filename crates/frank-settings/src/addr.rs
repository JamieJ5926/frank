use super::*;

/// The `[addr]` table: the transcript limit and the rules directory the internal address schemes read from.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AddrSettings {
    pub history_messages: usize,
    pub rules_dir: String,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "addr.historyMessages",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "50",
        doc: "Most transcript messages one `history://<child id>` read prints, newest last. Must be at least 1; `0` fails the settings load.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "addr.rulesDir",
        category: Category::Tools,
        ty: SettingTy::Path,
        default: "",
        doc: "Directory of rule files `rule://<name>` reads: one `*.md` per rule, named by its frontmatter `name:` or its file stem. Empty means `rules/` in the agent directory.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "addr.historyMessages" => settings.get::<AddrSettings>().history_messages.to_string(),
        "addr.rulesDir" => settings.get::<AddrSettings>().rules_dir.clone(),
        _ => return None,
    })
}

impl Group for AddrSettings {
    type Doc = Settings;
    const KEY: &'static str = "addr";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"historyMessages = 50
rulesDir = ""
"#;
}
