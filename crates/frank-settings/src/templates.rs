use super::*;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TemplatesSettings {
    pub commands_dir: String,
}

pub const ROWS: &[SettingMeta] = &[SettingMeta {
    id: "templates.commandsDir",
    category: Category::Skills,
    ty: SettingTy::Str,
    default: "commands",
    doc: "The directory of command markdown files, searched recursively. A relative entry resolves against the directory of the settings file that sets it, or the agent directory when unset. `~` expands. Empty disables the command files.",
    project_settable: true,
    apply: Apply::Live,
    scope: Scope::Machine,
}];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "templates.commandsDir" => settings.get::<TemplatesSettings>().commands_dir.clone(),
        _ => return None,
    })
}

impl Group for TemplatesSettings {
    type Doc = Settings;
    const KEY: &'static str = "templates";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Command markdown files for `/name args`, searched recursively. Empty disables them.
commandsDir = "commands"
"#;
}
