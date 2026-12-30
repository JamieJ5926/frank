use super::*;

/// Secret obfuscation, from `[secrets]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SecretsSettings {
    pub enabled: bool,
    /// Case-insensitive fragments of environment variable names whose values are secrets.
    pub env_names: Vec<String>,
    /// Extra credential regexes, masking laid on top of `assets/config/secrets-patterns.toml`.
    pub patterns: Vec<String>,
    /// The shortest value a rule masks.
    pub min_length: usize,
    /// The file holding the per-install placeholder key, in the agent directory.
    pub key_file: String,
}

impl Default for SecretsSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            env_names: vec![
                "KEY".to_owned(),
                "SECRET".to_owned(),
                "TOKEN".to_owned(),
                "PASSWORD".to_owned(),
                "PASS".to_owned(),
                "AUTH".to_owned(),
                "CREDENTIAL".to_owned(),
                "PRIVATE".to_owned(),
                "OAUTH".to_owned(),
            ],
            patterns: Vec::new(),
            min_length: frank_types::secrets::DEFAULT_MIN_LENGTH,
            key_file: "secret-placeholder.key".to_owned(),
        }
    }
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "secrets.enabled",
        category: Category::Keys,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Mask the values of configured secrets and credential-shaped tokens in what reaches a provider, the transcript and the session file. A tool call that passes a masked token back restores the real value before the tool runs.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "secrets.envNames",
        category: Category::Keys,
        ty: SettingTy::List("str"),
        default: r#"["KEY","SECRET","TOKEN","PASSWORD","PASS","AUTH","CREDENTIAL","PRIVATE","OAUTH"]"#,
        doc: "Case-insensitive fragments of environment variable names, in the process environment and in the working directory's `.env` files, whose values are masked. A value shorter than `secrets.minLength` is left alone.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "secrets.patterns",
        category: Category::Keys,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Extra credential regexes to mask, on top of the built-in shapes in `assets/config/secrets-patterns.toml`. Each scans the whole text with no label. A pattern that does not compile fails the run that reads it.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "secrets.minLength",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "8",
        doc: "The shortest value a rule masks. A shorter value would redact ordinary words.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "secrets.keyFile",
        category: Category::Keys,
        ty: SettingTy::Path,
        default: "secret-placeholder.key",
        doc: "File in the agent directory holding the per-install key the placeholder base is derived from. It is written on first use, readable by its owner only, and never sent to a provider. With the same key the same secret keeps the same placeholder across restarts.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "secrets.enabled" => settings.get::<SecretsSettings>().enabled.to_string(),
        "secrets.envNames" => settings.get::<SecretsSettings>().env_names.join(","),
        "secrets.patterns" => settings.get::<SecretsSettings>().patterns.join(","),
        "secrets.minLength" => settings.get::<SecretsSettings>().min_length.to_string(),
        "secrets.keyFile" => settings.get::<SecretsSettings>().key_file.clone(),
        _ => return None,
    })
}

impl Group for SecretsSettings {
    type Doc = Settings;
    const KEY: &'static str = "secrets";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Replace secret values and credential-shaped tokens with a reversible placeholder before a
# message reaches a provider, the transcript or the session file. The built-in credential shapes
# are in assets/config/secrets-patterns.toml.
enabled = true
envNames = ["KEY", "SECRET", "TOKEN", "PASSWORD", "PASS", "AUTH", "CREDENTIAL", "PRIVATE", "OAUTH"]
patterns = []
minLength = 8
keyFile = "secret-placeholder.key"
"#;
}
