use super::*;

use std::time::Duration;

use frank_decision::{
    DecisionConfig, DecisionJudge, DecisionSettings, HttpTransport, KeySource, Mask,
};

/// The `[judge]` table: where the decision judge is called, which key it signs with, and its limits.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JudgeSettings {
    pub endpoint: String,
    pub model: String,
    pub keychain_service: String,
    pub keychain_account: String,
    pub api_key_env: String,
    pub max_state_chars: usize,
    pub excerpt_chars: usize,
    pub timeout_secs: u64,
    pub threshold: f32,
    pub lexical_coverage: f32,
    pub at_settle: bool,
    pub check_model: String,
    pub check_retries: u32,
}

impl Group for JudgeSettings {
    type Doc = Settings;
    const KEY: &'static str = "judge";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# The judge endpoint `frank judge` posts to: the Vercel gateway's /decisions route. A path ending in /decisions takes that shape; any other endpoint takes the TypeSafe shape.
endpoint = "https://ai-gateway.vercel.sh/v1/decisions"
# The model id the judge requests.
model = "liquid/d1.3-ultra"
# The keychain service that holds the judge's API key (the vercel-gateway provider's item).
keychainService = "dev.omp.provider.vercel-gateway"
# The keychain account that holds the judge's API key.
keychainAccount = "vercel-gateway"
# The environment variable named here is read first. The keychain entry is the fallback when it is unset or empty. Empty by default: the keychain item is the key source.
apiKeyEnv = ""
# Most characters of session state the judge is sent. The judge gets the last characters of the report, and the settle judge marks its flag rows `cut`.
maxStateChars = 24000
# Characters of the report kept around a line's command for the Decision question and the window the output marker is searched in (default 800).
excerptChars = 800
# Seconds one judge request may take.
timeoutSecs = 10
# The p_yes a line must reach to PASS (default 0.5).
threshold = 0.5
# The share of a command's non-flag tokens a report span must show for the lexical check to match; every flag token must also appear (default 0.7).
lexicalCoverage = 0.7
# Scores each settled lane's report against its brief's `# Acceptance` bullets and appends the verdicts to `data/judge-flags.tsv`. Flags only: a settle is never held or changed.
atSettle = false
# The catalog row the yield report check asks, one question per `# Acceptance` line. Empty turns the check off. The row needs its own credentialCommand.
checkModel = ""
# How many times a yield whose report fails the check is refused before it is accepted.
checkRetries = 1
"#;
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "judge.endpoint",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "https://ai-gateway.vercel.sh/v1/decisions",
        doc: "Endpoint `frank judge` posts to. A path ending in /decisions takes the Vercel gateway shape; any other endpoint takes the TypeSafe shape.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "judge.model",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "liquid/d1.3-ultra",
        doc: "Model id the judge requests.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "judge.keychainService",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "dev.omp.provider.vercel-gateway",
        doc: "Keychain service that holds the judge's API key.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "judge.keychainAccount",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "vercel-gateway",
        doc: "Keychain account that holds the judge's API key.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "judge.apiKeyEnv",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "",
        doc: "The environment variable named here is read first. The keychain entry is the fallback when it is unset or empty.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "judge.maxStateChars",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "24000",
        doc: "Most characters of session state the judge is sent. The judge gets the last characters of the report, and the settle judge marks its flag rows `cut`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "judge.excerptChars",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "800",
        doc: "Characters of the report kept around a line's command for the Decision question and the window the output marker is searched in (default 800).",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "judge.timeoutSecs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "10",
        doc: "Seconds one judge request may take before it fails with a timeout.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "judge.threshold",
        category: Category::Tools,
        ty: SettingTy::Float,
        default: "0.5",
        doc: "The p_yes a line must reach to PASS (default 0.5).",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "judge.lexicalCoverage",
        category: Category::Tools,
        ty: SettingTy::Float,
        default: "0.7",
        doc: "The share of a command's non-flag tokens a report span must show for the lexical check to match; every flag token must also appear (default 0.7).",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "judge.atSettle",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Scores each settled lane's report against its brief's `# Acceptance` bullets and appends the verdicts to `data/judge-flags.tsv`. Flags only: a settle is never held or changed.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "judge.checkModel",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "",
        doc: "Catalog row the yield report check asks, one question per `# Acceptance` line of the brief. Empty turns the check off. The row needs its own credentialCommand.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "judge.checkRetries",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "1",
        doc: "How many times a yield whose report fails the check is refused before it is accepted (default 1).",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

/// The decision judge both `frank judge` and `find` build: `judge` supplies the model and limits,
/// `credentials` the endpoint and key location. Fails before any request when no key is present.
pub fn decision_judge(
    judge: &JudgeSettings,
    credentials: &JudgeSettings,
    http_timeout: Duration,
    mask: Option<Mask>,
) -> anyhow::Result<DecisionJudge<HttpTransport>> {
    let key = match std::env::var(&credentials.api_key_env)
        .ok()
        .filter(|key| !key.trim().is_empty())
    {
        Some(key) => key,
        None => match frank_config::keychain::read(
            &credentials.keychain_service,
            &credentials.keychain_account,
        ) {
            Ok(key) => key,
            Err(error) => anyhow::bail!(
                "no judge key: set the {} environment variable or add the keychain item {} / {}: {}",
                credentials.api_key_env,
                credentials.keychain_service,
                credentials.keychain_account,
                error
            ),
        },
    };
    let settings = DecisionSettings {
        endpoint: credentials.endpoint.clone(),
        model: judge.model.clone(),
        max_state: judge.max_state_chars,
        http_timeout,
    };
    let transport = HttpTransport::with_config(DecisionConfig {
        base_url: credentials.endpoint.clone(),
        key_source: KeySource::Explicit(key),
        settings: settings.clone(),
    })?;
    Ok(DecisionJudge::new(transport, settings).with_mask(mask))
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let judge = settings.get::<JudgeSettings>();
    Some(match id {
        "judge.endpoint" => judge.endpoint.clone(),
        "judge.model" => judge.model.clone(),
        "judge.keychainService" => judge.keychain_service.clone(),
        "judge.keychainAccount" => judge.keychain_account.clone(),
        "judge.apiKeyEnv" => judge.api_key_env.clone(),
        "judge.maxStateChars" => judge.max_state_chars.to_string(),
        "judge.excerptChars" => judge.excerpt_chars.to_string(),
        "judge.timeoutSecs" => judge.timeout_secs.to_string(),
        "judge.threshold" => judge.threshold.to_string(),
        "judge.lexicalCoverage" => judge.lexical_coverage.to_string(),
        "judge.atSettle" => judge.at_settle.to_string(),
        "judge.checkModel" => judge.check_model.clone(),
        "judge.checkRetries" => judge.check_retries.to_string(),
        _ => return None,
    })
}
