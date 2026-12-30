//! Request body and per-row compat for the openai-completions provider.

use anyhow::{Context as _, Result, bail};
use frank_types::Model;
use serde::Serialize;
use serde_json::Value;
use std::time::Duration;

use crate::cache::CacheControl;
use crate::catalog::ModelRow;

#[derive(Serialize)]
pub(super) struct Request<'a> {
    pub(super) model: &'a str,
    pub(super) messages: Vec<WireMessage>,
    pub(super) stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) stream_options: Option<WireStreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) max_completion_tokens: Option<u32>,
    /// Only ever `Some(false)`: the request sends `store: false` or omits it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) store: Option<bool>,
    /// `None` omits the field. `Some(vec![])` sends `tools: []` for tool history without declared tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tools: Option<Vec<WireTool<'a>>>,
    /// Sent only for a reasoning row whose thinking level is not `off`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reasoning_effort: Option<&'a str>,
    /// Sent only when the caller asked for a JSON object reply.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) response_format: Option<WireResponseFormat>,
    /// The row's `providerOptions` table, sent as-is. `None` omits the field.
    #[serde(rename = "providerOptions", skip_serializing_if = "Option::is_none")]
    pub(super) provider_options: Option<Value>,
    /// An openrouter gateway's routing table, sent as the body's `provider` field. `None` omits it.
    #[serde(rename = "provider", skip_serializing_if = "Option::is_none")]
    pub(super) provider: Option<Value>,
    /// The row's `fastServiceTier`, sent while fast mode is on. `None` omits the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) service_tier: Option<&'a str>,
    /// The cache key derived for this prefix, sent only when the row sets `supportsPromptCacheKey`. `None` omits the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) prompt_cache_key: Option<String>,
    /// The row's `promptCacheRetention`, sent as `prompt_cache_retention`. `None` omits the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) prompt_cache_retention: Option<&'a str>,
}

#[derive(Serialize)]
pub(super) struct WireResponseFormat {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
}

#[derive(Serialize)]
pub(super) struct WireStreamOptions {
    pub(super) include_usage: bool,
}

#[derive(Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub(super) enum WireMessage {
    System {
        content: WireContent,
    },
    User {
        content: WireContent,
    },
    Assistant(WireAssistant),
    Tool {
        tool_call_id: String,
        content: WireContent,
    },
}

#[derive(Serialize)]
pub(super) struct WireAssistant {
    pub(super) content: Option<WireContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reasoning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reasoning_text: Option<String>,
    /// The proxy's reasoning array, sent back as it came. `None` omits the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reasoning_details: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) tool_calls: Vec<WireToolCall>,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum WireContent {
    Text(String),
    Parts(Vec<WirePart>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum WirePart {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ImageUrl {
        image_url: WireImageUrl,
    },
}

#[derive(Serialize)]
pub(super) struct WireImageUrl {
    pub(super) url: String,
}

#[derive(Serialize)]
pub(super) struct WireToolCall {
    pub(super) id: String,
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    pub(super) function: WireFunctionCall,
    /// The provider's extra fields for this call. `None` omits the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) extra_content: Option<WireExtraContent>,
}

#[derive(Serialize)]
pub(super) struct WireFunctionCall {
    pub(super) name: String,
    pub(super) arguments: String,
}

#[derive(Serialize)]
pub(super) struct WireExtraContent {
    pub(super) google: WireGoogleExtra,
}

#[derive(Serialize)]
pub(super) struct WireGoogleExtra {
    pub(super) thought_signature: String,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum WireTool<'a> {
    Function(WireFunctionTool),
    Hosted(WireHostedTool<'a>),
}

#[derive(Serialize)]
pub(super) struct WireFunctionTool {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    pub(super) function: WireFunction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cache_control: Option<CacheControl>,
}

#[derive(Serialize)]
pub(super) struct WireHostedTool<'a> {
    #[serde(rename = "type")]
    pub(super) kind: &'a str,
}

#[derive(Serialize)]
pub(super) struct WireFunction {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) parameters: Value,
}

/// The max-tokens field a request names.
#[derive(Clone, Copy, Debug)]
pub(super) enum MaxTokensField {
    MaxTokens,
    MaxCompletionTokens,
}

/// A row's request shape, resolved once before any request. A field the row sets wins. An unset
/// field takes the protocol's default.
#[derive(Debug)]
pub(super) struct Compat {
    pub(super) max_tokens_field: MaxTokensField,
    pub(super) usage_in_streaming: bool,
    pub(super) store: bool,
    pub(super) send_empty_tools: bool,
    pub(super) drain_idle: Duration,
    pub(super) json_object: bool,
    pub(super) provider_options: Option<Value>,
    pub(super) provider_routing: Option<Value>,
    pub(super) fast_service_tier: Option<String>,
    pub(super) prompt_cache_key: bool,
    pub(super) prompt_cache_retention: Option<String>,
}

/// The row's `drainIdleMs`, or 500 ms: above the gap a keep-alive server leaves before its
/// terminator, far below the time a held-open body would cost.
pub(super) fn default_drain_idle_ms() -> u32 {
    500
}

impl Compat {
    pub(super) fn resolve(model: &Model) -> Result<Self> {
        let max_tokens_field = match model.max_tokens_field.as_deref() {
            None => MaxTokensField::MaxCompletionTokens,
            Some("max_tokens") => MaxTokensField::MaxTokens,
            Some("max_completion_tokens") => MaxTokensField::MaxCompletionTokens,
            Some(other) => bail!(
                "model '{}/{}' has maxTokensField '{other}'; use max_tokens or max_completion_tokens",
                model.provider,
                model.id
            ),
        };
        Ok(Self {
            max_tokens_field,
            usage_in_streaming: model.supports_usage_in_streaming.unwrap_or(true),
            store: model.supports_store.unwrap_or(true),
            send_empty_tools: model.send_empty_tools.unwrap_or(true),
            drain_idle: Duration::from_millis(u64::from(
                model.drain_idle_ms.unwrap_or_else(default_drain_idle_ms),
            )),
            json_object: false,
            provider_options: None,
            provider_routing: None,
            fast_service_tier: None,
            prompt_cache_key: model.supports_prompt_cache_key.unwrap_or(false),
            prompt_cache_retention: model.prompt_cache_retention.clone(),
        })
    }
}

/// The `prompt_cache_key` for one prefix: an FNV-1a hash of the model id, the system prompt and
/// the offered tools (hosted kinds and capped function names included), so every turn with the
/// same prefix sends the same key and the cache routes it to one backend. It is not derived from
/// any user message or lane, so equal prefixes share a key; lanes whose assembled prompts differ
/// get different keys.
pub(super) fn prompt_cache_key(model: &Model, system_prompt: &str, tools_json: &str) -> String {
    use std::io::Write as _;
    let mut hash = frank_types::Fnv1a32::new();
    let _ = hash.write_all(model.id.as_bytes());
    let _ = hash.write_all(b"\0");
    let _ = hash.write_all(system_prompt.as_bytes());
    let _ = hash.write_all(b"\0");
    let _ = hash.write_all(tools_json.as_bytes());
    format!("{:08x}", hash.finish())
}

/// The row's `providerOptions` as the JSON value the request body carries. The table is user
/// config, so a value TOML cannot express as JSON is a config error that names the row.
pub(super) fn provider_options(row: &ModelRow) -> Result<Option<Value>> {
    json_table(row, row.provider_options.as_ref(), "providerOptions")
}

/// The row's gateway routing table as the JSON value the request body's `provider` field carries.
pub(super) fn provider_routing(row: &ModelRow) -> Result<Option<Value>> {
    json_table(row, row.provider_routing.as_ref(), "provider")
}

pub(super) fn json_table(
    row: &ModelRow,
    table: Option<&toml::Value>,
    key: &str,
) -> Result<Option<Value>> {
    table
        .map(|value| {
            serde_json::to_value(value).with_context(|| {
                format!(
                    "model '{}/{}' has a {key} table that is not valid JSON",
                    row.model.provider, row.model.id
                )
            })
        })
        .transpose()
}
