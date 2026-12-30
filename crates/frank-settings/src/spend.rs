use super::*;

/// The `[spend]` table: the day-wide model spend cap every request is checked against.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpendSettings {
    pub enabled: bool,
    pub daily_max_usd: f64,
    #[serde(default = "default_refresh_secs")]
    pub refresh_secs: u64,
}

fn default_refresh_secs() -> u64 {
    60
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "spend.enabled",
        category: Category::Spend,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the day-wide model spend cap is checked. `false` removes the cap: requests are never refused for spend.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "spend.dailyMaxUsd",
        category: Category::Spend,
        ty: SettingTy::Float,
        default: "100",
        doc: "USD of cash/per-use billed model spend one UTC day may reach before a model request is refused. The window starts at UTC midnight and rolls at the next one. Spend sums the priced cost of completed calls in that window whose resolved credential is cash/per-use billed; plan, subscription and local calls are excluded whether or not a quota snapshot exists, so Anthropic API-key calls count while Anthropic plan logins do not. Calls with a legacy or unknown (NULL) billing basis keep the previous provider rule: ChatGPT is excluded and other providers count. A call still in flight is not counted, and where the rollup has no price only unpriced spend accrues, which never reaches the cap. A request is refused when the day's spend is at or over this value, so `0` refuses every request. With `metrics.enabled` false and the cap checked, every request is refused with a message naming `metrics.enabled`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "spend.refreshSecs",
        category: Category::Spend,
        ty: SettingTy::Int,
        default: "60",
        doc: "How old, in seconds, the gate's cached reading of the day's spend may be before the next request queues a background refresh on the index writer. Until the refresh lands the cap compares on the cached value, so enforcement may act on a reading this many seconds old; the refresh is also where calls another process wrote enter the count. Below 1 is treated as 1.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
];

impl Group for SpendSettings {
    type Doc = Settings;
    const KEY: &'static str = "spend";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# The day-wide model spend cap.
enabled = true
dailyMaxUsd = 100
refreshSecs = 60
"#;
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let spend = settings.get::<SpendSettings>();
    Some(match id {
        "spend.enabled" => spend.enabled.to_string(),
        "spend.dailyMaxUsd" => spend.daily_max_usd.to_string(),
        "spend.refreshSecs" => spend.refresh_secs.to_string(),
        _ => return None,
    })
}
