//! Model catalog: the `[[models]]` rows in `assets/config/models.toml`.
//!
//! Each row is a `Model` cut to M1 in frank-types, plus
//! `credentialCommand` or `accounts`. The file is compiled in with `include_str!`, so a row
//! changes by editing the file and rebuilding.
//!
//! The user's `models.toml` in the agent dir overlays these rows at run time (`load_merged`,
//! which refuses the file on one bad row, or `load_lenient`, which skips that row and says so).
//!
//! A user row whose `(provider, id)` names a shipped row sets only the fields it writes; the rest
//! of that row stays as shipped.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};

use frank_types::{Model, ThinkingLevel};
use serde::{Deserialize, Serialize};

use crate::accounts::{AccountCredential, AccountRow};
use crate::balance::BalanceSpec;
use crate::cache::{CacheControl, CacheRetention, cache_control, retention};
pub(crate) use crate::credential_env::{credential_env_name, env_credential};
pub use crate::credential_env::providers_with_env_credential;
use crate::loop_guard::LoopGuardLevel;
use crate::registry;

mod relay_fallback;
use crate::catalog_user::overlay;
pub use crate::catalog_user::{providers, shipped_provider_kinds};
pub use relay_fallback::{RELAY_ROWS_FILE, providers_with_relay_row};

pub const MODELS_TOML: &str = include_str!("../../../assets/config/models.toml");

/// The file in the agent dir that overlays the shipped rows.
pub const USER_MODELS_FILE: &str = "models.toml";

/// How the row's `credential_command` stdout is read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CredentialFormat {
    /// The stdout trimmed is the API key.
    #[default]
    Key,
    /// The stdout is a JSON object `{"accessToken": "...", "expiresAt": <Unix ms>}`.
    ClaudeCodeOauth,
}

/// Which prompt-cache markers a row's request carries. `anthropic` writes `cache_control` on the
/// system block, the last tool and the last user, assistant or tool message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheMarkers {
    Off,
    Anthropic,
    #[serde(rename = "openai-compat")]
    OpenAiCompat,
}

/// Which API a `[gateways]` entry speaks. `vercel` writes `providerOptions.gateway`; `openrouter`
/// writes the body's `provider` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GatewayKind {
    Vercel,
    Openrouter,
}

/// A `[gateways.<name>]` table: one routing service that rows name with `gateway = "<name>"`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Gateway {
    pub kind: GatewayKind,
    pub base_url: String,
    /// Replaces the row's `credentialCommand` when non-empty.
    #[serde(default)]
    pub credential_command: Vec<String>,
    /// Provider ids in the order the gateway tries them. Must not be empty.
    pub providers: Vec<String>,
    /// `true` allows only `providers`; `false` orders them and allows fallbacks.
    #[serde(default)]
    pub only: bool,
}

/// pi `EXTENDED_THINKING_LEVELS`, the ladder `clamp_level` searches. `frank_types` keeps its
/// own ladder private, so the order is written out here.
const EXTENDED_LEVELS: [ThinkingLevel; 7] = [
    ThinkingLevel::Off,
    ThinkingLevel::Minimal,
    ThinkingLevel::Low,
    ThinkingLevel::Medium,
    ThinkingLevel::High,
    ThinkingLevel::Xhigh,
    ThinkingLevel::Max,
];

/// Levels available on the model row, in ladder order. A lane request and the outage probe both
/// clamp their level to this list, so a row that requires reasoning is never sent `off`.
pub fn supported_levels(row: &ModelRow) -> Vec<ThinkingLevel> {
    if !row.model.reasoning {
        return vec![ThinkingLevel::Off];
    }
    EXTENDED_LEVELS
        .iter()
        .copied()
        .filter(|level| match &row.model.thinking_level_map {
            Some(map) => map.contains_key(level.name()),
            None => {
                row.model.adaptive_thinking == Some(true)
                    || !matches!(level, ThinkingLevel::Xhigh | ThinkingLevel::Max)
            }
        })
        .collect()
}

/// pi `clampThinkingLevel`: the level when supported, else the nearest supported level above it on
/// the ladder, else the nearest below, else `off`.
pub fn clamp_level(level: ThinkingLevel, supported: &[ThinkingLevel]) -> ThinkingLevel {
    if supported.contains(&level) {
        return level;
    }
    let Some(requested) = EXTENDED_LEVELS
        .iter()
        .position(|candidate| *candidate == level)
    else {
        return ThinkingLevel::Off;
    };
    EXTENDED_LEVELS[requested..]
        .iter()
        .chain(EXTENDED_LEVELS[..requested].iter().rev())
        .copied()
        .find(|candidate| supported.contains(candidate))
        .unwrap_or(ThinkingLevel::Off)
}

/// One model Frank can call: the `Model`, and the argv whose stdout is the API key.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelRow {
    #[serde(flatten)]
    pub model: Model,
    /// argv of the row's own credential command, whose stdout is the API key. It runs at request
    /// time. Empty when the row takes its key from `accounts`; a row with neither is refused at
    /// load.
    #[serde(default)]
    pub credential_command: Vec<String>,
    /// How the stdout of `credential_command` is read. Defaults to `key`.
    #[serde(default)]
    pub credential_format: CredentialFormat,
    /// Printed to stderr once per run when this row is chosen. Unset: nothing is printed.
    #[serde(default)]
    pub warning: Option<String>,
    /// Seconds a `key` row's command output is reused before the command runs again. `0` runs it on
    /// every call. A `claudeCodeOauth` row is never cached.
    #[serde(default = "default_credential_ttl_secs")]
    pub credential_ttl_secs: u32,
    /// Labels of the accounts this row draws its key from. Empty: the row's own credential command
    /// is the key.
    #[serde(default)]
    pub accounts: Vec<String>,
    /// The provider id a model-list fetch wrote this row for; frank provider rm removes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_from: Option<String>,
    /// Which cache markers the request carries. Unset: `anthropic` on `anthropic-messages` rows,
    /// `off` on `openai-completions` rows.
    #[serde(default)]
    pub cache_markers: Option<CacheMarkers>,
    /// Whether `cacheRetention` `long` sets a 1h ttl on this row. Unset: `true` on
    /// `anthropic-messages` rows, `false` otherwise.
    #[serde(default)]
    pub supports_long_cache_retention: Option<bool>,
    /// This row's prompt-cache window. Unset: the credential decides, one hour on a Claude
    /// subscription login and five minutes on an API key.
    #[serde(default)]
    pub cache_retention: Option<CacheRetention>,
    /// How much of the stream loop guard this row runs. Unset: `off` on Claude, `exact` on every
    /// other row.
    #[serde(default)]
    pub loop_guard: Option<LoopGuardLevel>,
    /// When set and positive, this token count is another compaction cap, min'd with a named
    /// `compaction.thresholdPercent` and `compaction.thresholdTokens`. It does not replace them.
    /// `reserveTokens` still bounds the result. Unset or 0: the global settings apply alone.
    #[serde(default)]
    pub compaction_threshold_tokens: Option<u64>,
    /// The explicit model an overflow promotes this row to when contextPromotion.enabled is on: a model selector like defaultModel (provider/id, or a bare id that matches one row). Unset: no promotion.
    #[serde(default)]
    pub context_promotion_target: Option<String>,
    /// A raw table merged into the JSON request body an `openai-completions` row sends, under the
    /// body key `providerOptions`. Keys inside it pass through untouched: Frank does not know the
    /// gateway vocabulary. Other apis ignore it. Unset: no field is sent.
    #[serde(default)]
    pub provider_options: Option<toml::Value>,
    /// The tier an `openai-completions` request sends as `service_tier` while `/fast` is on. Unset:
    /// no `service_tier` is sent.
    #[serde(default)]
    pub fast_service_tier: Option<String>,
    /// The `[gateways]` entry this row routes through. Unset: the row goes to its own base URL.
    #[serde(default)]
    pub gateway: Option<String>,
    /// The routing table an openrouter gateway sends as the body's `provider` field. Set only by
    /// [`apply_gateways`].
    #[serde(skip)]
    pub provider_routing: Option<toml::Value>,
    /// Substrings identifying an HTTP 200 error body; matching replies fail as retryable Server errors.
    #[serde(default)]
    pub error_reply_patterns: Vec<String>,
    /// The key holder's unix socket for a relayed row, set from `relay.toml`; never read from `models.toml`.
    #[serde(skip)]
    pub relay: Option<std::path::PathBuf>,
    /// The machine's own row this relayed row replaced in `load_merged`, the peer-local fallback for the same model key.
    #[serde(skip)]
    pub fallback: Option<Box<ModelRow>>,
}

impl ModelRow {
    /// The row's `cacheMarkers`, or the api's default (`anthropic` on `anthropic-messages`, else `off`).
    pub fn effective_cache_markers(&self) -> CacheMarkers {
        self.cache_markers
            .unwrap_or(if self.model.api == "anthropic-messages" {
                CacheMarkers::Anthropic
            } else {
                CacheMarkers::Off
            })
    }

    /// The row's `supportsLongCacheRetention`, or `true` on `anthropic-messages` rows only.
    pub fn effective_supports_long_cache_retention(&self) -> bool {
        self.supports_long_cache_retention
            .unwrap_or(self.model.api == "anthropic-messages")
    }

    /// Whether the row reads its own credential command for its provider's own account: the shipped
    /// Claude rows, which read the Claude keychain login through `accounts = [provider]`.
    pub fn reads_own_login(&self) -> bool {
        !self.credential_command.is_empty() && self.accounts.contains(&self.model.provider)
    }

    /// Whether this request uses a Claude subscription login rather than an API key.
    pub fn subscription_login(&self, account: Option<&AccountRow>) -> bool {
        match account {
            Some(AccountRow { credential, .. }) => {
                matches!(credential, AccountCredential::Oauth { .. })
            }
            None => self.credential_format == CredentialFormat::ClaudeCodeOauth,
        }
    }

    /// The `cache_control` this row carries, or `None` when resolved retention is `none` (`setting` wins over the row).
    pub fn cache_control(
        &self,
        setting: Option<CacheRetention>,
        subscription_login: bool,
    ) -> Option<CacheControl> {
        let supports_long = self.effective_supports_long_cache_retention();
        cache_control(
            retention(
                setting,
                self.cache_retention,
                subscription_login,
                supports_long,
            ),
            supports_long,
        )
    }
}

pub(crate) fn default_credential_ttl_secs() -> u32 {
    300
}

/// Routes every row with `gateway = "<name>"` through the named gateway: the row takes the
/// gateway's base URL, and its routing table. A row that names no gateway is left as it is, but its
/// peer-local fallback (relayed rows) is still routed through the gateway the fallback names.
fn apply_gateways(rows: &mut [ModelRow], gateways: &BTreeMap<String, Gateway>) -> Result<()> {
    for row in rows {
        relay_fallback::apply_to_fallback(row, gateways)?;
        let Some(name) = row.gateway.clone() else {
            continue;
        };
        let label = format!("{}/{}", row.model.provider, row.model.id);
        let Some(gateway) = gateways.get(&name) else {
            bail!("row {label} names gateway {name}, which is not in [gateways]");
        };
        if gateway.providers.is_empty() {
            bail!("gateway {name} lists no providers");
        }
        if row.provider_options.is_some() {
            bail!("row {label} sets providerOptions and gateway; keep one");
        }
        if row.model.api != "openai-completions" {
            bail!(
                "row {label} routes through gateway {name}, which needs an openai-completions row"
            );
        }
        row.model.base_url = gateway.base_url.clone();
        if !gateway.credential_command.is_empty() {
            row.credential_command = gateway.credential_command.clone();
            row.accounts.clear();
            row.credential_format = CredentialFormat::default();
        }
        relay_fallback::require_credential(row)?;
        let providers = toml::Value::Array(
            gateway
                .providers
                .iter()
                .map(|provider| toml::Value::String(provider.clone()))
                .collect(),
        );
        let only = gateway.only.then(|| providers.clone());
        match gateway.kind {
            GatewayKind::Vercel => {
                let mut inner = toml::Table::new();
                inner.insert("order".into(), providers);
                if let Some(only) = only {
                    inner.insert("only".into(), only);
                }
                let mut options = toml::Table::new();
                options.insert("gateway".into(), toml::Value::Table(inner));
                row.provider_options = Some(toml::Value::Table(options));
            }
            GatewayKind::Openrouter => {
                let mut routing = toml::Table::new();
                routing.insert("order".into(), providers);
                if let Some(only) = only {
                    routing.insert("only".into(), only);
                }
                routing.insert(
                    "allow_fallbacks".into(),
                    toml::Value::Boolean(!gateway.only),
                );
                row.provider_routing = Some(toml::Value::Table(routing));
            }
        }
    }
    Ok(())
}

/// How a provider takes its credential: none, an API key, an OAuth login or a device login.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AuthKind {
    None,
    ApiKey,
    #[serde(rename = "oauth")]
    OAuth,
    Device,
}

/// How a provider bills the user: `account` is a plan with a usage limit, `paid` is charged per use,
/// `local` has no bill and no plan. `unknown` is a provider the shipped table does not name; it is
/// in neither the paid nor the account totals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Account,
    Paid,
    Local,
    #[default]
    Unknown,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Paid => "paid",
            Self::Local => "local",
            Self::Unknown => "unknown",
        }
    }
}

/// One `[[providers]]` row of `assets/config/models.toml`: a provider's id, how it authenticates,
/// and the base URL, wire protocol and account label its model rows share. An unset `baseUrl` is
/// not known to the catalog, so `frank provider add` then needs `--base-url`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRow {
    pub id: String,
    pub auth: AuthKind,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api: Option<String>,
    /// The `accounts.toml` label that holds this provider's key. Unset: the provider id.
    #[serde(default)]
    pub key_account: Option<String>,
    /// The model id a first start, and a run with no model named, starts on. Unset: the provider
    /// has no default and is skipped there.
    #[serde(default)]
    pub default_model: Option<String>,
    /// How the provider reports its remaining balance. Unset: the provider has no balance reading.
    #[serde(default)]
    pub balance: Option<BalanceSpec>,
    /// The environment variable that holds this provider's key when a model row names neither
    /// `credentialCommand` nor `accounts`. Unset: no environment lookup.
    #[serde(default)]
    pub credential_env: Option<String>,
    /// The name a person knows this provider by. Set: the first-start screen lists the provider.
    #[serde(default)]
    pub title: Option<String>,
    /// The web page where a person gets a key for this provider.
    #[serde(default)]
    pub key_page: Option<String>,
    /// How this provider bills: see [`ProviderKind`]. Unset: `unknown`.
    #[serde(default)]
    pub kind: ProviderKind,
}

impl ProviderRow {
    /// Whether this provider has a credential now: its `credentialEnv` variable holds a value, or an
    /// account in `accounts` is for it. The key is read but never returned.
    pub fn has_credential(&self, accounts: &[crate::accounts::AccountRow]) -> bool {
        self.credential_env
            .as_deref()
            .and_then(crate::credential_env::env_credential)
            .is_some()
            || accounts.iter().any(|account| account.provider == self.id)
    }

    /// The `accounts.toml` label of this provider's key account.
    pub fn account_label(&self) -> &str {
        self.key_account.as_deref().unwrap_or(&self.id)
    }
}

/// A `models.toml` file. Rows stay raw so a bad row is reported by its index, and so a user row
/// can be overlaid onto the table of the shipped row it names.
#[derive(Deserialize)]
struct Catalog {
    #[serde(default)]
    models: Vec<toml::Value>,
    #[serde(default)]
    gateways: BTreeMap<String, Gateway>,
}

/// A row with the raw table it was read from. The table is the base a user row overlays, and it
/// comes from the same parse as the row, so the two cannot drift apart.
#[derive(Clone)]
struct Entry {
    table: toml::Value,
    row: ModelRow,
}

/// The keys a `[[models]]` row reads: `ModelRow`'s own fields, then `Model`'s, which `ModelRow`
/// flattens. `flatten` hands every key to `Model`, so `deny_unknown_fields` on `ModelRow` never
/// sees an unknown one; [`parse_row`] checks against this list instead. Keep it in step with
/// `ModelRow` and `frank_types::Model`.
const MODEL_ROW_KEYS: &[&str] = &[
    "credentialCommand",
    "credentialFormat",
    "warning",
    "credentialTtlSecs",
    "accounts",
    "fetchedFrom",
    "cacheMarkers",
    "supportsLongCacheRetention",
    "cacheRetention",
    "loopGuard",
    "compactionThresholdTokens",
    "contextPromotionTarget",
    "providerOptions",
    "fastServiceTier",
    "gateway",
    "id",
    "name",
    "api",
    "provider",
    "baseUrl",
    "reasoning",
    "input",
    "cost",
    "contextWindow",
    "maxTokens",
    "headers",
    "sessionHeader",
    "apiKeyHeader",
    "apiKeyPrefix",
    "anthropicVersion",
    "maxTokensField",
    "supportsUsageInStreaming",
    "supportsStore", "supportsPromptCacheKey", "promptCacheRetention",
    "sendEmptyTools",
    "toolNameMaxLength",
    "adaptiveThinking",
    "progressUpdates",
    "perMessageEffort",
    "toolStreamBeta",
    "thinkingLevelMap",
    "drainIdleMs",
    "systemIdentity",
    "toolUseIdMax",
    "minOutputTokens",
    "maxCacheBreakpoints",
    "maxInputChars",
    "wireToolNames",
    "hostedTools",
];

/// Parses one `[[models]]` row. A key outside [`MODEL_ROW_KEYS`] is refused, every unknown key
/// named in one message.
fn parse_row(table: &toml::Value) -> Result<ModelRow> {
    let unknown: Vec<String> = unknown_row_keys(table)
        .into_iter()
        .map(|key| format!("`{key}`"))
        .collect();
    if !unknown.is_empty() {
        bail!("unknown field {}", unknown.join(", "));
    }
    let row = ModelRow::deserialize(table.clone())?;
    if row.model.tool_name_max_length.is_some_and(|max| max < 9) {
        bail!("toolNameMaxLength must be at least 9, the length of the hash suffix");
    }
    Ok(row)
}

/// The top-level keys of a user `models.toml` that no loader reads. `load_merged` reads `models`
/// only as an array and `gateways` only as a table; [`providers`] reads `providers` only as an
/// array. Every other key, and a known name of the wrong shape, is unread.
fn unread_tables(value: &toml::Value) -> Vec<String> {
    let Some(top) = value.as_table() else {
        return Vec::new();
    };
    top.iter()
        .filter(|(key, value)| match key.as_str() {
            "models" => !value.is_array(),
            "gateways" => !value.is_table(),
            "providers" => !value.is_array(),
            _ => true,
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// Keys on one raw `[[models]]` table that no row field reads. A user row may name only the fields
/// it overlays, so a missing field is not an error here; `merge_user` fills those from the shipped
/// row before [`parse_row`].
fn unknown_row_keys(table: &toml::Value) -> Vec<String> {
    table
        .as_table()
        .into_iter()
        .flat_map(|table| table.keys())
        .filter(|key| !MODEL_ROW_KEYS.contains(&key.as_str()))
        .cloned()
        .collect()
}

/// Collapses a message to one line.
fn one_line(message: &str) -> String {
    message.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Entry {
    fn new(table: toml::Value) -> Result<Self> {
        let row = parse_row(&table)?;
        if row.gateway.is_none() {
            relay_fallback::require_credential(&row)?;
        }
        Ok(Self { table, row })
    }
}

fn rows(entries: Vec<Entry>) -> Vec<ModelRow> {
    entries.into_iter().map(|entry| entry.row).collect()
}

/// Every shipped row, in file order.
pub fn load() -> Result<Vec<ModelRow>> {
    Ok(rows(shipped()?))
}

/// The shipped rows with `agent_dir/models.toml` merged over them. A missing file leaves them
/// as they are. A user row whose `(provider, id)` matches a shipped row overlays the fields it
/// names, in place, so shipped order holds; any other row is appended. One bad row refuses the
/// file: this is the load for a reload and for every check made before Frank writes it.
pub fn load_merged(agent_dir: &Path) -> Result<Vec<ModelRow>> {
    load_merged_with(agent_dir, &[])
}

/// [`load_merged`] as it would read with `added` appended to `models.toml` as `[[models]]` rows,
/// without writing anything.
pub fn load_merged_with(agent_dir: &Path, added: &[toml::Table]) -> Result<Vec<ModelRow>> {
    load_rows(agent_dir, added, None)
}

/// [`load_merged`], except that a bad `[[models]]` row is left out and returned with its reason,
/// and the other rows load. A bad overlay of a row also leaves that row out, since the unchanged
/// row could have another address, key or price. TOML syntax errors, shipped rows, relay rows and
/// gateway errors stay fatal.
pub fn load_lenient(agent_dir: &Path) -> Result<Loaded> {
    let mut skipped = Vec::new();
    let rows = load_rows(agent_dir, &[], Some(&mut skipped))?;
    Ok(Loaded { rows, skipped })
}

/// What [`load_lenient`] read.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub rows: Vec<ModelRow>,
    pub skipped: Vec<SkippedRow>,
}

impl Loaded {
    /// One stderr warning per skipped row.
    pub fn warn(&self) {
        for row in &self.skipped {
            eprintln!("warning: skipped {row}");
        }
    }

    /// [`find_or_skipped`] over these rows.
    pub fn find(&self, id: &str) -> Result<ModelRow> {
        find_or_skipped(&self.rows, &self.skipped, id)
    }

    /// The check a settings load makes on a model id it names: a skipped row passes, so that one
    /// bad row does not fail the settings load, and an id that no row has still fails.
    pub fn check_reference(&self, id: &str) -> Result<()> {
        match self.find(id) {
            Err(error) if !error.is::<SkippedModel>() => Err(error),
            _ => Ok(()),
        }
    }
}

/// One user `[[models]]` row that [`load_lenient`] left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedRow {
    /// The `models.toml` that holds the row.
    pub path: PathBuf,
    /// The row's place in the file's `models` array.
    pub index: usize,
    pub provider: Option<String>,
    pub id: Option<String>,
    pub reason: String,
}

impl SkippedRow {
    /// Whether `selector` is the row's `provider/id` or its bare id. A row with no provider may
    /// mean any one, so `<any provider>/<id>` names it.
    fn names(&self, selector: &str) -> bool {
        let Some(id) = self.id.as_deref() else {
            return false;
        };
        selector == id
            || match self.provider.as_deref() {
                Some(provider) => {
                    selector
                        .strip_prefix(provider)
                        .and_then(|rest| rest.strip_prefix('/'))
                        == Some(id)
                }
                None => selector.split_once('/').is_some_and(|(_, rest)| rest == id),
            }
    }
}

impl fmt::Display for SkippedRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: models[{}]", self.path.display(), self.index)?;
        match (&self.provider, &self.id) {
            (Some(provider), Some(id)) => write!(f, " ({provider}/{id})")?,
            (None, Some(id)) => write!(f, " ({id})")?,
            _ => {}
        }
        write!(f, ": {}", self.reason)
    }
}

/// The error for asking for a model whose row was skipped.
#[derive(Debug)]
pub struct SkippedModel {
    selector: String,
    row: SkippedRow,
}

impl SkippedModel {
    /// The id that was asked for.
    pub fn selector(&self) -> &str {
        &self.selector
    }
}

impl fmt::Display for SkippedModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "model '{}' was skipped: {}", self.selector, self.row)
    }
}

impl std::error::Error for SkippedModel {}

/// [`find_in_rows`], except that an id naming a skipped row fails with that row's reason. A row
/// whose `provider/id` equals `id` wins; a bare id does not fall through to another provider's row
/// while a skipped row has it.
pub fn find_or_skipped(rows: &[ModelRow], skipped: &[SkippedRow], id: &str) -> Result<ModelRow> {
    let keys = rows.iter().map(|row| (row.model.provider.as_str(), row.model.id.as_str()));
    if let Some(error) = skipped_model(keys, skipped, id) {
        return Err(error.into());
    }
    find_in_rows(rows, id)
}

/// The error of [`find_or_skipped`] for a caller that holds only the `(provider, id)` of each row.
pub fn skipped_model<'a>(
    keys: impl IntoIterator<Item = (&'a str, &'a str)>,
    skipped: &[SkippedRow],
    selector: &str,
) -> Option<SkippedModel> {
    let canonical = keys.into_iter().any(|(provider, id)| {
        selector.strip_prefix(provider).and_then(|rest| rest.strip_prefix('/')) == Some(id)
    });
    if canonical {
        return None;
    }
    let row = skipped.iter().find(|row| row.names(selector))?;
    Some(SkippedModel { selector: selector.to_owned(), row: row.clone() })
}

fn load_rows(
    agent_dir: &Path,
    added: &[toml::Table],
    skipped: Option<&mut Vec<SkippedRow>>,
) -> Result<Vec<ModelRow>> {
    let user = read_user_models(agent_dir)?;
    load_rows_with(agent_dir, user, added, skipped)
}

/// The rows the daemon loads from `agent_dir` when its `models.toml` holds `models` (`None`: no user
/// file): the shipped rows with that text merged over them, the agent dir's `relay.toml` rows and the
/// installed providers' rows, with gateways applied. What a `defaultModel` is resolved against at start.
pub fn rows_with_models(agent_dir: &Path, models: Option<&str>) -> Result<Vec<ModelRow>> {
    let user = models.map(|text| (agent_dir.join(USER_MODELS_FILE), text.to_owned()));
    load_rows_with(agent_dir, user, &[], None)
}

/// The error the daemon's default-model lookup gives for `model` under `provider` in `rows`, `None`
/// when it resolves. With `provider` set, a bare id (no `/`) is looked up as `provider/id`, and an id
/// with a `/` as given; otherwise the id is looked up as given: the runtime's `find_model` rule over
/// [`find_in_rows`].
pub fn default_model_error(rows: &[ModelRow], provider: Option<&str>, model: &str) -> Option<String> {
    let selector = match provider {
        Some(provider) if !model.contains('/') => format!("{provider}/{model}"),
        _ => model.to_owned(),
    };
    find_in_rows(rows, &selector).err().map(|error| format!("{error:#}"))
}

fn load_rows_with(
    agent_dir: &Path,
    user: Option<(PathBuf, String)>,
    added: &[toml::Table],
    mut skipped: Option<&mut Vec<SkippedRow>>,
) -> Result<Vec<ModelRow>> {
    let mut entries = shipped()?;
    let file = match user {
        Some((path, src)) => {
            if let Ok(value) = src.parse::<toml::Value>() {
                for key in unread_tables(&value) {
                    eprintln!("warning: {}: unread table `{key}` ignored", path.display());
                }
            }
            Some((path, src))
        }
        None if added.is_empty() => None,
        None => Some((agent_dir.join(USER_MODELS_FILE), String::new())),
    };
    let gateways = match file {
        Some((path, src)) => {
            merge_user(&mut entries, &path, &src, added, skipped.as_deref_mut())
                .with_context(|| format!("loading {}", path.display()))?
        }
        None => BTreeMap::new(),
    };
    relay_fallback::merge_relay_rows(&mut entries, agent_dir)?;
    add_provider_rows(&mut entries, skipped.as_deref().map_or(&[][..], Vec::as_slice))?;
    let mut rows = rows(entries);
    apply_gateways(&mut rows, &gateways)?;
    Ok(rows)
}

/// The problems `frank config check` reports for one `models.toml`, one line each: an unread
/// top-level table, and an unknown field on a `[[models]]` row. A partial overlay is not a
/// problem: missing fields are filled from the shipped row at load. A missing file has none.
pub fn file_problems(path: &Path) -> Vec<String> {
    let src = match std::fs::read_to_string(path) {
        Ok(src) => src,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => return vec![one_line(&format!("{}: {err}", path.display()))],
    };
    let value: toml::Value = match src.parse() {
        Ok(value) => value,
        Err(err) => return vec![one_line(&format!("{}: {err}", path.display()))],
    };
    let mut problems: Vec<String> = unread_tables(&value)
        .into_iter()
        .map(|key| format!("{}: unread table `{key}`", path.display()))
        .collect();
    if let Some(models) = value.get("models").and_then(toml::Value::as_array) {
        for (index, row) in models.iter().enumerate() {
            let unknown = unknown_row_keys(row);
            if !unknown.is_empty() {
                let named: Vec<String> = unknown.iter().map(|key| format!("`{key}`")).collect();
                problems.push(format!(
                    "{}: models[{index}]: unknown field {}",
                    path.display(),
                    named.join(", ")
                ));
            }
        }
    }
    problems
}

/// [`file_problems`] of `agent_dir/models.toml`, then every row a cold start skips that they do not
/// already name, and the error that fails the whole load.
pub fn load_problems(agent_dir: &Path) -> Vec<String> {
    let path = agent_dir.join(USER_MODELS_FILE);
    let mut problems = file_problems(&path);
    match load_lenient(agent_dir) {
        Ok(loaded) => {
            for row in loaded.skipped {
                let named = format!(": models[{}]: ", row.index);
                if !problems.iter().any(|line| line.contains(&named)) {
                    problems.push(row.to_string());
                }
            }
        }
        // A file that cannot be read or parsed is already a problem above.
        Err(error) => {
            let reported = match std::fs::read_to_string(&path) {
                Ok(src) => src.parse::<toml::Value>().is_err(),
                Err(err) => err.kind() != std::io::ErrorKind::NotFound,
            };
            if !reported {
                problems.push(one_line(&format!("{error:#}")));
            }
        }
    }
    problems
}

/// The `[gateways]` tables of `agent_dir/models.toml`, empty when the file is absent.
pub fn gateways(agent_dir: &Path) -> Result<BTreeMap<String, Gateway>> {
    let Some((path, src)) = read_user_models(agent_dir)? else {
        return Ok(BTreeMap::new());
    };
    let file: Catalog =
        toml::from_str(&src).with_context(|| format!("loading {}", path.display()))?;
    Ok(file.gateways)
}

/// The path and text of `agent_dir/models.toml`, or `None` when the file is absent.
pub(crate) fn read_user_models(agent_dir: &Path) -> Result<Option<(std::path::PathBuf, String)>> {
    let path = std::path::absolute(agent_dir.join(USER_MODELS_FILE))
        .context("resolving the user models file")?;
    match std::fs::read_to_string(&path) {
        Ok(src) => Ok(Some((path, src))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

/// Appends the rows the installed providers add, skipping a row whose `(provider, id)` the catalog
/// already has or a lenient load skipped. A skipped row with no provider skips every row of its id.
fn add_provider_rows(entries: &mut Vec<Entry>, skipped: &[SkippedRow]) -> Result<()> {
    for src in registry::catalog_rows() {
        for added in parse_entries(src).context("parsing a provider's catalog rows")? {
            let key = (&added.row.model.provider, &added.row.model.id);
            let taken = entries
                .iter()
                .any(|entry| (&entry.row.model.provider, &entry.row.model.id) == key)
                || skipped.iter().any(|row| {
                    row.id.as_ref() == Some(key.1)
                        && row.provider.as_ref().is_none_or(|provider| provider == key.0)
                });
            if !taken {
                entries.push(added);
            }
        }
    }
    Ok(())
}

/// The rows of `MODELS_TOML`, parsed on first use. The text is compiled in, so every later load
/// clones these rows instead of parsing the file again.
static SHIPPED: OnceLock<Vec<Entry>> = OnceLock::new();

fn shipped() -> Result<Vec<Entry>> {
    if let Some(entries) = SHIPPED.get() {
        return Ok(entries.clone());
    }
    let parsed = parse_entries(MODELS_TOML).context("parsing assets/config/models.toml")?;
    Ok(SHIPPED.get_or_init(|| parsed).clone())
}

fn parse_entries(src: &str) -> Result<Vec<Entry>> {
    let file: Catalog = toml::from_str(src)?;
    file.models
        .into_iter()
        .enumerate()
        .map(|(index, table)| Entry::new(table).with_context(|| format!("models[{index}]")))
        .collect()
}

/// Overlays or appends the user's rows, `added` after those of `src`, and returns the user's
/// `[gateways]` tables. With `skipped`, a bad row is recorded there and the row it overlays is removed;
/// without it, a bad row is the error.
/// A bad row with an `id` and no `provider` may overlay any shipped row of that id, so all are removed
/// but those a valid user row names by provider and id.
fn merge_user(
    entries: &mut Vec<Entry>,
    path: &Path,
    src: &str,
    added: &[toml::Table],
    mut skipped: Option<&mut Vec<SkippedRow>>,
) -> Result<BTreeMap<String, Gateway>> {
    let mut user: Catalog = toml::from_str(src)?;
    user.models
        .extend(added.iter().cloned().map(toml::Value::Table));
    let gateways = user.gateways;
    let mut any_provider = Vec::new();
    let mut named = Vec::new();
    for (index, over) in user.models.into_iter().enumerate() {
        let key = user_row_key(&over).map(|(provider, id)| (provider.to_owned(), id.to_owned()));
        let id = over.get("id").and_then(toml::Value::as_str).map(str::to_owned);
        let shipped = key.as_ref().and_then(|(provider, id)| {
            entries.iter().position(|entry| {
                &entry.row.model.provider == provider && &entry.row.model.id == id
            })
        });
        let table = match shipped {
            Some(at) => overlay(entries[at].table.clone(), over),
            None => over,
        };
        match Entry::new(table) {
            Ok(entry) => {
                named.extend(key);
                match shipped {
                    Some(at) => entries[at] = entry,
                    None => entries.push(entry),
                }
            }
            Err(error) => {
                let Some(skipped) = skipped.as_deref_mut() else {
                    return Err(error.context(format!("models[{index}]")));
                };
                if let Some(at) = shipped {
                    entries.remove(at);
                }
                let provider = key.map(|(provider, _)| provider).filter(|provider| !provider.is_empty());
                if provider.is_none() {
                    any_provider.extend(id.clone());
                }
                skipped.push(SkippedRow {
                    path: path.to_owned(),
                    index,
                    provider,
                    id,
                    reason: one_line(&format!("{error:#}")),
                });
            }
        }
    }
    // After the loop, so a good overlay later in the file still finds the row it names.
    if !any_provider.is_empty() {
        let shipped = shipped()?;
        entries.retain(|entry| {
            !any_provider.contains(&entry.row.model.id)
                || named.iter().any(|(provider, id)| {
                    (provider, id) == (&entry.row.model.provider, &entry.row.model.id)
                })
                || !shipped.iter().any(|row| {
                    (&row.row.model.provider, &row.row.model.id)
                        == (&entry.row.model.provider, &entry.row.model.id)
                })
        });
    }
    Ok(gateways)
}

/// The `(provider, id)` a raw user row names, when it names both as strings.
fn user_row_key(value: &toml::Value) -> Option<(&str, &str)> {
    let table = value.as_table()?;
    Some((table.get("provider")?.as_str()?, table.get("id")?.as_str()?))
}

/// The row selected by `id` among `rows`: first the row whose canonical
/// `provider/id` equals it. Otherwise the
/// bare `model.id` must name exactly one row: two or more rows sharing it is an error that lists
/// them as `provider/id`, so the caller can pick one. The error for no match lists the named
/// provider's ids (eight at most) and says how to list every model.
pub fn find_in_rows(rows: &[ModelRow], id: &str) -> Result<ModelRow> {
    if let Some(row) = rows.iter().find(|row| row.model.key().to_string() == id) {
        return Ok(row.clone());
    }
    let matches: Vec<&ModelRow> = rows.iter().filter(|row| row.model.id == id).collect();
    if let [row] = matches.as_slice() {
        return Ok((*row).clone());
    }
    if matches.len() > 1 {
        let mut selectors: Vec<String> = matches
            .iter()
            .map(|row| row.model.key().to_string())
            .collect();
        selectors.sort();
        bail!(
            "model '{id}' is ambiguous across providers: {}; use provider/id",
            selectors.join(", ")
        )
    }
    // The closest ids are the named provider's: a bare id has no provider to show.
    let provider = id.split_once('/').map(|(provider, _)| provider);
    let same: Vec<String> = rows
        .iter()
        .filter(|row| Some(row.model.provider.as_str()) == provider)
        .take(8)
        .map(|row| row.model.key().to_string())
        .collect();
    let list = format!("`frank model list` lists all {} models", rows.len());
    if same.is_empty() {
        bail!("unknown model '{id}'; {list}")
    }
    bail!(
        "unknown model '{id}'; {} models: {}; {list}",
        provider.unwrap_or_default(),
        same.join(", ")
    )
}

/// Whether `other` is the same model as `row` under another provider. The catalog links no rows, so two
/// rows match when their ids agree after the last `/` (lower case, `.` read as `-`), or when their names
/// agree once any trailing bracketed part is dropped (lower case, `-` read as a space).
pub fn same_model(row: &ModelRow, other: &ModelRow) -> bool {
    id_key(&row.model.id) == id_key(&other.model.id)
        || name_key(&row.model.name) == name_key(&other.model.name)
}

fn id_key(id: &str) -> String {
    let last = id.rsplit('/').next().unwrap_or(id);
    last.to_lowercase().replace('.', "-")
}

fn name_key(name: &str) -> String {
    let mut base = name.trim_end();
    loop {
        let open = match base.chars().last() {
            Some(')') => '(',
            Some(']') => '[',
            _ => break,
        };
        match base.rfind(open) {
            Some(at) => base = base[..at].trim_end(),
            None => break,
        }
    }
    base.to_lowercase().replace('-', " ")
}

/// The row selected by `id` among `load_lenient(agent_dir)`, so a bad row fails only the lookups
/// that name it; see [`find_or_skipped`].
pub fn find(id: &str, agent_dir: &Path) -> Result<ModelRow> {
    load_lenient(agent_dir)?.find(id)
}
