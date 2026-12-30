use super::*;

/// The `[hooks]` table of the settings layers: the command hook limits and the stop checks.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HooksSettings {
    /// Most bytes of stdout one command hook may print.
    #[serde(rename = "outputMaxBytes")]
    pub max_output_bytes: usize,
    /// Milliseconds between checks while a command hook waits for its child.
    pub poll_ms: u64,
    /// Whether a turn that ends normally gets one finish-check message asking the model to compare
    /// its work against the task's literal requirements.
    pub finish_check: bool,
    /// The per-prompt cap of finish-check messages. 0 sends none.
    pub finish_check_max: usize,
    /// Whether a turn that edited code with no passing check since gets one verify-check message.
    pub verify_check: bool,
    /// The per-prompt cap of verify-check messages. 0 sends none.
    pub verify_check_max: usize,
    /// Regexes a bash command must match to count as a check.
    pub verify_check_commands: Vec<String>,
    /// File extensions whose edits are not code.
    pub verify_check_skip_extensions: Vec<String>,
    /// Whether a finished job that changed something gets a second agent's look before Frank says
    /// it is done.
    pub result_check: bool,
    /// The most times failed work goes back to be fixed. 0 sends none back.
    pub result_check_max: usize,
    /// The most characters of the person's own messages the checker is given. The newest message is
    /// always given whole.
    pub result_check_ask_chars: usize,
    /// The most megabytes a check's copy may hold. The project's own files come first: past this bound they get no
    /// check. Dependency folders (`node_modules`, `.venv`, `vendor` and the like) are copied last, only while it lasts.
    pub result_check_copy_max_mb: u64,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "hooks.outputMaxBytes",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "50000",
        doc: "Most bytes of stdout one command hook may print. More is an error naming this key.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "hooks.pollMs",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "10",
        doc: "Milliseconds between checks while a command hook waits for its child to exit or its output pipes to close. A value of 0 counts as 1.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "hooks.finishCheck",
        category: Category::Extensions,
        ty: SettingTy::Bool,
        default: "false",
        doc: "When on, a turn that ends normally gets one message asking the model to compare its work against the task's literal requirements and fix any miss. Off by default.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "hooks.finishCheckMax",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "1",
        doc: "The most finish-check messages one prompt gets while hooks.finishCheck is on. Default 1; 0 sends none.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "hooks.verifyCheck",
        category: Category::Extensions,
        ty: SettingTy::Bool,
        default: "false",
        doc: "When on, a turn that ends normally after editing a code file, with no passing check command since the last edit, gets one message asking the model to run one. Off by default.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "hooks.verifyCheckMax",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "2",
        doc: "The most verify-check messages one prompt gets while hooks.verifyCheck is on. Default 2; 0 sends none.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "hooks.verifyCheckCommands",
        category: Category::Extensions,
        ty: SettingTy::List("str"),
        default: r#"["\\bcargo\\s+(\\+\\S+\\s+)?(build|check|test|clippy|nextest)\\b", "\\b(pytest|mypy|ruff|tsc|eslint|vitest|jest)\\b", "\\b(go|npm|pnpm|yarn|bun)\\s+(run\\s+)?(test|build|lint|check|vet|typecheck)\\b", "\\b(make|just)\\s+(test|check|lint|build)\\b"]"#,
        doc: "Rust regexes. A bash command that matches one and exits 0 counts as a passing check for hooks.verifyCheck. An invalid regex turns the verify check off with a warning.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "hooks.verifyCheckSkipExtensions",
        category: Category::Extensions,
        ty: SettingTy::List("str"),
        default: r#"["md", "mdx", "txt", "rst"]"#,
        doc: "File extensions, without the dot, whose edits hooks.verifyCheck does not count as code edits.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "hooks.resultCheck",
        category: Category::Extensions,
        ty: SettingTy::Bool,
        default: "true",
        doc: "When a job in your chat changed something and is finished, a second agent tries the result before Frank calls it done. A plain question starts none. On by default.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "hooks.resultCheckMax",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "2",
        doc: "How many times failed work goes back to be fixed before Frank says it is not done. Default 2; 0 sends none back.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "hooks.resultCheckAskChars",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "20000",
        doc: "The most characters of your own messages the second agent is given. Your newest message is always given whole. Default 20000.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "hooks.resultCheckCopyMaxMb",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "512",
        doc: "The most megabytes of project files the second agent's copy of the project may hold. A bigger project gets no second look, and the reason says so. Default 512.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "hooks.outputMaxBytes" => settings.get::<HooksSettings>().max_output_bytes.to_string(),
        "hooks.pollMs" => settings.get::<HooksSettings>().poll_ms.to_string(),
        "hooks.finishCheck" => settings.get::<HooksSettings>().finish_check.to_string(),
        "hooks.finishCheckMax" => settings.get::<HooksSettings>().finish_check_max.to_string(),
        "hooks.verifyCheck" => settings.get::<HooksSettings>().verify_check.to_string(),
        "hooks.verifyCheckMax" => settings.get::<HooksSettings>().verify_check_max.to_string(),
        "hooks.verifyCheckCommands" => settings
            .get::<HooksSettings>()
            .verify_check_commands
            .join(", "),
        "hooks.verifyCheckSkipExtensions" => settings
            .get::<HooksSettings>()
            .verify_check_skip_extensions
            .join(", "),
        "hooks.resultCheck" => settings.get::<HooksSettings>().result_check.to_string(),
        "hooks.resultCheckMax" => settings.get::<HooksSettings>().result_check_max.to_string(),
        "hooks.resultCheckAskChars" => {
            settings.get::<HooksSettings>().result_check_ask_chars.to_string()
        }
        "hooks.resultCheckCopyMaxMb" => settings.get::<HooksSettings>().result_check_copy_max_mb.to_string(),
        _ => return None,
    })
}

impl Group for HooksSettings {
    type Doc = Settings;
    const KEY: &'static str = "hooks";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"outputMaxBytes = 50000
pollMs = 10
finishCheck = false
finishCheckMax = 1
verifyCheck = false
verifyCheckMax = 2
verifyCheckCommands = [
    '\bcargo\s+(\+\S+\s+)?(build|check|test|clippy|nextest)\b',
    '\b(pytest|mypy|ruff|tsc|eslint|vitest|jest)\b',
    '\b(go|npm|pnpm|yarn|bun)\s+(run\s+)?(test|build|lint|check|vet|typecheck)\b',
    '\b(make|just)\s+(test|check|lint|build)\b',
]
verifyCheckSkipExtensions = ["md", "mdx", "txt", "rst"]
resultCheck = true
resultCheckMax = 2
resultCheckAskChars = 20000
resultCheckCopyMaxMb = 512
"#;
}
