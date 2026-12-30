use super::*;

/// The handoff-note settings, from the `[handoff]` settings table.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HandoffSettings {
    /// Largest handoff note, in o200k tokens, that `/handoff` writes and a new session loads. `0` sets no limit.
    pub max_tokens: u64,
    /// The directory handoff notes are written to and loaded from. Empty is the working directory's session
    /// directory; a relative path resolves against the working directory, and `~` expands.
    pub dir: String,
    /// Whether a new root session's system prompt carries the newest note in `handoff.dir`.
    pub load_on_start: bool,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "handoff.maxTokens",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "50000",
        doc: "Largest handoff note, in o200k tokens, that `/handoff` writes and a new session loads. `0` sets no limit.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "handoff.dir",
        category: Category::Context,
        ty: SettingTy::Path,
        default: "",
        doc: "The directory of handoff notes. Empty is the working directory's session directory; a relative path resolves against the working directory, and `~` expands.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "handoff.loadOnStart",
        category: Category::Context,
        ty: SettingTy::Bool,
        default: "true",
        doc: "A new root session's system prompt carries the newest note in `handoff.dir`. Applies at a new process.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "handoff.maxTokens" => settings.get::<HandoffSettings>().max_tokens.to_string(),
        "handoff.dir" => settings.get::<HandoffSettings>().dir.clone(),
        "handoff.loadOnStart" => settings.get::<HandoffSettings>().load_on_start.to_string(),
        _ => return None,
    })
}

impl Group for HandoffSettings {
    type Doc = Settings;
    const KEY: &'static str = "handoff";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Handoff notes. `/handoff` writes a note of at most `maxTokens` o200k tokens (0 sets no limit) into `dir`;
# a new root session loads the newest note there when `loadOnStart` is true. An empty `dir` is the
# working directory's session directory.
maxTokens = 50000
dir = ""
loadOnStart = true
"#;
}
