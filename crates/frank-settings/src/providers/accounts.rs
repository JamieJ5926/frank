use super::*;
use frank_ai::accounts::CooldownPolicy;

/// The `[accounts]` table: how long a failed account cools before a route tries it again.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountsSettings {
    pub cooldown_base_ms: u64,
    pub cooldown_max_ms: u64,
    pub quota_cooldown_max_ms: u64,
    pub transient_cooldown_ms: u64,
    pub retry_primary_each_request: bool,
    pub fallback_after: u32,
    pub usage_base_url: String,
    pub chatgpt_usage_url: String,
    pub opencode_usage_url: String,
    pub usage_poll_secs: std::num::NonZeroU64,
    pub usage_max_age_secs: std::num::NonZeroU64,
    pub usage_timeout_secs: std::num::NonZeroU64,
    pub balance_refresh_secs: std::num::NonZeroU64,
    pub balance_timeout_secs: std::num::NonZeroU64,
    pub model_fetch_timeout_secs: std::num::NonZeroU64,
    pub usage_beta: String,
    pub xai_usage_credits_url: String,
    pub xai_usage_monthly_url: String,
    pub xai_usage_token_auth: String,
    /// Seconds a catalog or account `credentialCommand` may run before it is killed.
    pub credential_timeout_secs: std::num::NonZeroU64,
    /// USD balance under which `frank accounts` warns. `0` is off.
    pub low_balance_usd: f64,
    /// Usage percent left under which `frank accounts` warns. `0` is off.
    pub low_usage_percent: f64,
    /// Minutes of stored history the `frank usage` runs-out forecast reads for its rate.
    pub forecast_lookback_mins: u32,
    /// Which accounts the Home tab's ACCOUNTS block lists: provider ids or account names.
    pub home_accounts: Vec<String>,
}

impl AccountsSettings {
    /// The cooldown policy every route of a run is built with.
    pub fn cooldown_policy(&self) -> CooldownPolicy {
        CooldownPolicy {
            base_ms: self.cooldown_base_ms,
            max_ms: self.cooldown_max_ms,
            quota_max_ms: self.quota_cooldown_max_ms,
            transient_ms: self.transient_cooldown_ms,
            retry_primary_each_request: self.retry_primary_each_request,
            fallback_after: self.fallback_after,
        }
    }
}

impl Group for AccountsSettings {
    type Doc = Settings;
    const KEY: &'static str = "accounts";
    const ROWS: &'static [SettingMeta] = ACCOUNTS_ROWS;
    const DEFAULTS: &'static str = r#"# Account cooldowns after a failed call, lifted from CLIProxyAPI's quotaBackoffBase,
# quotaBackoffMax and transientErrorCooldown (sdk/cliproxy/auth/conductor_refresh.go:37-39).
cooldownBaseMs = 1000
cooldownMaxMs = 1800000
quotaCooldownMaxMs = 21600000
transientCooldownMs = 60000
# A route that fell back to a later chain step returns to step 0 at every request, not only after
# step 0's cooldown ends. A live Retry-After hold on step 0 still blocks the return.
retryPrimaryEachRequest = false
fallbackAfter = 2
usageBaseUrl = "https://api.anthropic.com/api/oauth"
usagePollSecs = 300
usageMaxAgeSecs = 900
usageTimeoutSecs = 20
balanceRefreshSecs = 900
balanceTimeoutSecs = 20
modelFetchTimeoutSecs = 15
usageBeta = "oauth-2025-04-20"
chatgptUsageUrl = "https://chatgpt.com/backend-api/wham/usage"
opencodeUsageUrl = "https://opencode.ai/inference/go/v1/usage"
xaiUsageCreditsUrl = "https://cli-chat-proxy.grok.com/v1/billing?format=credits"
xaiUsageMonthlyUrl = "https://cli-chat-proxy.grok.com/v1/billing"
xaiUsageTokenAuth = "xai-grok-cli"
credentialTimeoutSecs = 30
lowBalanceUsd = 5
lowUsagePercent = 15
forecastLookbackMins = 360
homeAccounts = ["anthropic", "chatgpt"]
"#;
}
