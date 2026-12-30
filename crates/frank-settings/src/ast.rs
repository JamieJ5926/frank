use super::*;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AstSettings {
    /// File extension without the dot, mapped to the grammar that parses it.
    pub languages: BTreeMap<String, String>,
}

pub const ROWS: &[SettingMeta] = &[SettingMeta {
    id: "ast.languages",
    category: Category::Tools,
    ty: SettingTy::Table("str"),
    default: r#"{bash = "bash", bats = "bash", cjs = "javascript", js = "javascript", json = "json", jsx = "javascript", ksh = "bash", mjs = "javascript", py = "python", pyi = "python", rs = "rust", sh = "bash", toml = "toml", ts = "typescript", tsx = "tsx", yaml = "yaml", yml = "yaml", zsh = "bash"}"#,
    doc: "Languages the `ast_grep` tool parses, keyed by lowercase file extension without the dot. Each value must name a grammar the tool builds in. A key also works as the tool's `lang`. A layer can add or remap an extension but cannot remove one.",
    project_settable: true,
    apply: Apply::NewAgent,
    scope: Scope::Agent,
}];

/// A table key as JSON, `{"a":"b"}`, with keys in sorted order. Copied from the old settings
/// registry's `json_map`; the other groups that read tables share it.
fn json_map(map: &BTreeMap<String, String>) -> String {
    serde_json::to_string(map).unwrap_or_else(|_| "{}".to_owned())
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "ast.languages" => json_map(&settings.get::<AstSettings>().languages),
        _ => return None,
    })
}

impl Group for AstSettings {
    type Doc = Settings;
    const KEY: &'static str = "ast";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# File extension without the dot, mapped to the grammar that parses it. A key also works as `lang`.
[languages]
bash = "bash"
bats = "bash"
cjs = "javascript"
js = "javascript"
json = "json"
jsx = "javascript"
ksh = "bash"
mjs = "javascript"
py = "python"
pyi = "python"
rs = "rust"
sh = "bash"
toml = "toml"
ts = "typescript"
tsx = "tsx"
yaml = "yaml"
yml = "yaml"
zsh = "bash"
"#;
}
