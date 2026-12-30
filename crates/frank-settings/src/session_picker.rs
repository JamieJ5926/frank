use super::*;

/// The `[sessionPicker]` table: the `/resume` picker's search and preview.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionPickerSettings {
    pub search_roles: Vec<String>,
    pub preview_messages: usize,
    pub preview_chars: usize,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "sessionPicker.searchRoles",
        category: Category::Sessions,
        ty: SettingTy::List("role"),
        default: "[\"user\", \"assistant\"]",
        doc: "The transcript roles the session picker's text search reads, as a list of role names. A session matches a query when its text in these roles holds every query term. An empty list leaves the text out of the match, so the picker matches on session metadata only.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionPicker.previewMessages",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "2",
        doc: "Most transcript lines the session picker's preview shows for the selected session, the last ones in the session. `0` shows none. The preview is shown only when toggled on in the picker.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionPicker.previewChars",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "240",
        doc: "Most characters each preview line of the session picker keeps. A longer message is cut to this length.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
];

impl Group for SessionPickerSettings {
    type Doc = Settings;
    const KEY: &'static str = "sessionPicker";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# The `/resume` picker's search and preview. `searchRoles` names the transcript roles the text
# search reads; `previewMessages` and `previewChars` bound the preview lines.
searchRoles = ["user", "assistant"]
previewMessages = 2
previewChars = 240
"#;
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let picker = settings.get::<SessionPickerSettings>();
    Some(match id {
        "sessionPicker.searchRoles" => picker.search_roles.join(","),
        "sessionPicker.previewMessages" => picker.preview_messages.to_string(),
        "sessionPicker.previewChars" => picker.preview_chars.to_string(),
        _ => return None,
    })
}
