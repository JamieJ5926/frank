//! Shared message, content, model, and stream event types (L0).
//!
//! Source: upstream TypeScript `packages/ai/src/types.ts@746d995`. Field names and tags follow the upstream TypeScript:
//! `type` tags on content and events, `role` tags on messages, camelCase fields, and the same
//! `StopReason` strings. Cut to the M1 surface: no image output, classifier or image models,
//! deferred responses, compat blocks, thinking-level maps, reasoning-token usage, and
//! mid-conversation system messages. Each cut is listed in MANIFEST.md. Usage and cost, the
//! model key and the run event are in `usage.rs`, `model_key.rs` and `event.rs`; the request
//! `Context` is in `context.rs`. The provider
//! failure codes are in `failure.rs`, and FNV-1a, the hash behind every derived name, is in
//! `hash.rs`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

mod agent_section;
mod approval;
mod ask;
mod build;
mod call;
mod clock;
mod context;
mod event;
mod failure;
pub mod handover;
mod hash;
pub mod hook;
pub mod inbox;
pub mod inflight;
mod lanes;
pub mod loader;
mod model_key;
pub mod protocol;
mod queue;
pub mod secrets;
mod templates;
mod tool_name;
mod usage;
#[doc(hidden)]
pub mod wire;

pub use agent_section::AgentSection;
pub use approval::{ApprovalMode, ApprovalPolicy};
pub use usage::MAX_USD;
pub use ask::{Answer, AskOption, Question};
pub use build::{BuildId, UNINSTALLED_SHA, build_id, install_build_id};
pub use call::*;
pub use clock::{hm_in_zone, now_iso8601, now_ms, since_epoch};
pub use context::Context;
pub use event::{AgentEvent, BriefEdit, PrefixSlot};
pub use failure::{
    FailureCode, classify_status, is_context_overflow, length_fills_window, quota_exceeded,
    transient_code, transient_wording, zero_output_length,
};
pub use hash::{Fnv1a32, Fnv1a64, fnv1a_32, fnv1a_64, fnv1a_64_seeded, prompt_cache_key};
pub use hook::{
    HookEvent, HookInput, HookOutcome, HookOutput, PostToolUseInput, PreToolUseInput, PromptSource, ResultEdit,
    SessionBeforeTreeInput, SessionStartInput, SessionStartReason, StopInput, TreeAnswer, TreePreparation,
    TreeSummary, UserBashInput, UserBashResult, UserPromptSubmitInput,
};
pub use lanes::{
    Delegation, JudgeTally, LANES_ARCHIVE_FILE, LaneLive, LaneState, LaneTool, LaneTrigger, LiveBlock,
    RunningCall, WorkflowVerdict, yield_hand_in_text, yield_payload_text, yield_report,
};
pub use model_key::{ModelKey, ParseModelKeyError};
pub use queue::QueueMode;
pub use templates::PromptTemplate;
pub use tool_name::ToolName;
pub use usage::{Cost, CostTier, ModelCost, Price, QuotaWindow, Rates, Usage, UsageCost};

/// A JSON object: tool-call arguments and the like.
pub type JsonObject = Map<String, Value>;

/// Text in a message, a reply, or a tool result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextContent {
    pub text: String,
}

/// Reasoning text. M1.1 never produces it, but a session may carry it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingContent {
    pub thinking: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted: Option<bool>,
}

/// Base64 image data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageContent {
    pub data: String,
    pub mime_type: String,
}

/// A tool call the model made. The arguments are JSON, validated against the tool's schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: JsonObject,
    /// Set when a provider could not parse the call's arguments. `arguments` is then empty, and the
    /// loop answers the call with an error result instead of failing the whole stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

/// Content a user message or a tool result carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum UserContent {
    Text(TextContent),
    Image(ImageContent),
}

/// Content an assistant message carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AssistantContent {
    Text(TextContent),
    Thinking(ThinkingContent),
    /// Boxed so the inline `ToolCall` does not size every text and thinking block.
    ToolCall(Box<ToolCall>),
}

/// Why a response ended. `Error` and `Aborted` carry `error_message` on the message. `Refusal` is a
/// completed policy stop, not an error: the turn is kept, the session takes another prompt, and
/// `error_message` carries the explanation (see `refusal_line`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopReason {
    Pending,
    Stop,
    Length,
    ToolUse,
    Error,
    Aborted,
    /// A provider policy stop. The wire strings `content_filter`, `contentFilter` and `sensitive`
    /// read as this variant.
    #[serde(alias = "content_filter", alias = "contentFilter", alias = "sensitive")]
    Refusal,
    /// The provider paused a long turn: the request goes back with this reply at its end to go on.
    Pause,
}

impl StopReason {
    /// Whether a reply with this stop reason ends its turn: every reason except handing back to the model for a
    /// tool call. The live path and the replay close a turn on the same reasons, so both agree.
    pub fn ends_turn(self) -> bool {
        !matches!(
            self,
            StopReason::ToolUse | StopReason::Pending | StopReason::Pause
        )
    }
}

/// The line a refused turn shows. `detail` is the provider's explanation; a `detail` that already
/// starts with `Refusal` is shown as it is.
pub fn refusal_line(model: &str, detail: &str) -> String {
    const WAY_OUT: &str = "Send another message, or `/rewind 1` to take the last message out of the chat.";
    let detail = detail.trim();
    if detail.is_empty() {
        format!("Refusal ({model}): the provider stopped this turn. {WAY_OUT}")
    } else {
        let stop = if detail.ends_with(['.', '!', '?']) { "" } else { "." };
        let line = if detail.starts_with("Refusal") {
            detail.to_owned()
        } else {
            format!("Refusal ({model}): {detail}")
        };
        format!("{line}{stop} {WAY_OUT}")
    }
}

/// Instructions for the model. The leading system message carries the system prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemMessage {
    pub content: String,
    pub timestamp: u64,
}

/// What the user wrote: plain text, or text and images.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum UserMessageContent {
    Text(String),
    Blocks(Vec<UserContent>),
}

/// A user message. Timestamps are Unix milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessage {
    pub content: UserMessageContent,
    pub timestamp: u64,
}

/// The custom type of a stream-rule interrupt (the model receives its text as a user message; the chat draws it as a rule notice).
pub const RULE_INTERRUPT_TYPE: &str = "rule-interrupt";

/// The custom-message type of the advisor's note on a reviewed turn. The note keeps its
/// `<advisory>` envelope as its content, which is the text the archive stores and its
/// `text NOT GLOB '<advisory*'` filters exclude, and the chat strips the envelope to draw it.
pub const ADVISOR_TYPE: &str = "advisor";

/// The start of the tool result the output gate puts in place of one it drops because the context
/// window is full. A rebuild after a compaction finds those results by it, so it must also start
/// the message older sessions stored (`… REACHED: cannot return this tool output`).
pub const CONTEXT_LIMIT_PREFIX: &str = "⚠️ CONTEXT LIMIT REACHED: ";

/// How a call ended, for a message that replaces its output: the exit status when `details`
/// carries one, else whether it errored.
pub fn status_phrase(details: Option<&Value>, is_error: bool) -> String {
    match details.and_then(|details| details["exitCode"].as_i64()) {
        Some(code) => format!(" (exit status {code})"),
        None if is_error => " (with an error)".to_owned(),
        None => String::new(),
    }
}

/// The `custom_type` of a round Frank starts on its own for an open ask or the finish plan. The model
/// reads its content; the chat shows the `line` of its details as one dim line.
pub const ASK_ROUND_TYPE: &str = "ask-round";

/// A message an extension injected with `sendMessage` (the upstream `CustomMessage`). Serialized with
/// role `custom`. It is sent to the model as a user message and never as its own role; `display`
/// says whether the chat draws it as a `[customType] text` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessage {
    pub custom_type: String,
    pub content: UserMessageContent,
    pub display: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    pub timestamp: u64,
}

impl CustomMessage {
    /// Whether the harness wrote this, a reminder, notice or interrupt of its own (`details.origin` is
    /// `frank-harness`). Such a message does not start a turn.
    pub fn is_loop_reminder(&self) -> bool {
        self.details.as_ref().and_then(|details| details.get("origin")).and_then(Value::as_str) == Some("frank-harness")
    }

    /// The note's text without the `<advisory>` envelope the advisor wraps it in, or `None` when this
    /// is not an advisor note whose content is text. The envelope stays in `content` because the
    /// archive stores it and its `text NOT GLOB '<advisory*'` filters exclude the note by it.
    pub fn advisor_body(&self) -> Option<&str> {
        if self.custom_type != ADVISOR_TYPE {
            return None;
        }
        let UserMessageContent::Text(text) = &self.content else {
            return None;
        };
        text.trim()
            .strip_prefix("<advisory>")
            .and_then(|rest| rest.strip_suffix("</advisory>"))
            .map(str::trim)
    }
}

/// One source a hosted search returned: the page title and its URL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebSource {
    pub title: String,
    pub url: String,
}

/// An assistant reply: content blocks plus the provider and stop facts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessage {
    pub content: Vec<AssistantContent>,
    pub api: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    pub usage: Usage,
    pub stop_reason: StopReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub timestamp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The thinking level the run that produced this reply ran at, as Frank's level name. Unset: unknown (replies recorded before the field existed, synthetic error and aborted replies).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    /// The sources a hosted web search returned, listed before the reply's prose.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub web_sources: Vec<WebSource>,
    /// The wire content blocks of a paused reply, as the provider sent them, for replaying it
    /// unchanged. Empty for every other reply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paused_blocks: Vec<Value>,
    /// The hash of what this reply's thinking was bound to when it was generated: the system
    /// prompt, the tool definitions and the earlier tool results' text (`replay_key` in
    /// `frank-ai`'s `transform.rs`). A finished turn's thinking is replayed only while it still
    /// matches. Unset: unknown, so that thinking is not replayed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_key: Option<String>,
}

/// The result of one tool call, sent back to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultMessage {
    pub tool_call_id: String,
    pub tool_name: String,
    pub content: Vec<UserContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    pub is_error: bool,
    pub timestamp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// One message in a transcript.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "role", rename_all = "camelCase")]
// Allowed: one `Message` lives per transcript entry, never in a hot loop, so boxing the
// assistant variant would add an allocation per reply for no gain.
#[allow(clippy::large_enum_variant)]
pub enum Message {
    System(SystemMessage),
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolResult(ToolResultMessage),
    Custom(CustomMessage),
}

/// A tool the model may call. `parameters` is the tool's JSON Schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// An in-RAM size estimate of a JSON value in bytes. It never serializes: strings count their UTF-8
/// length, numbers a fixed 8, and each array or object entry a fixed 16 on top of its contents.
pub fn estimate_value_bytes(value: &Value) -> u64 {
    match value {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Number(_) => 8,
        Value::String(text) => str_bytes(text),
        Value::Array(items) => items
            .iter()
            .map(|item| estimate_value_bytes(item) + 16)
            .sum(),
        Value::Object(map) => object_bytes(map),
    }
}

/// The estimate of a JSON object's entries: each key, its value, and 16 per entry.
fn object_bytes(map: &JsonObject) -> u64 {
    map.iter()
        .map(|(key, value)| str_bytes(key) + estimate_value_bytes(value) + 16)
        .sum()
}

fn str_bytes(text: &str) -> u64 {
    text.len() as u64
}

fn opt_bytes(text: &Option<String>) -> u64 {
    text.as_deref().map_or(0, str_bytes)
}

fn user_content_bytes(part: &UserContent) -> u64 {
    match part {
        UserContent::Text(text) => str_bytes(&text.text),
        UserContent::Image(_) => image_block_bytes(part),
    }
}

fn image_block_bytes(part: &UserContent) -> u64 {
    match part {
        UserContent::Image(image) => str_bytes(&image.data) + str_bytes(&image.mime_type) + 16,
        UserContent::Text(_) => 0,
    }
}

fn user_message_image_bytes(content: &UserMessageContent) -> u64 {
    match content {
        UserMessageContent::Text(_) => 0,
        UserMessageContent::Blocks(parts) => parts.iter().map(image_block_bytes).sum(),
    }
}

fn assistant_content_bytes(block: &AssistantContent) -> u64 {
    match block {
        AssistantContent::Text(text) => str_bytes(&text.text),
        AssistantContent::Thinking(thinking) => {
            str_bytes(&thinking.thinking) + opt_bytes(&thinking.thinking_signature)
        }
        AssistantContent::ToolCall(call) => {
            str_bytes(&call.id)
                + str_bytes(&call.name)
                + object_bytes(&call.arguments)
                + opt_bytes(&call.arguments_error)
                + opt_bytes(&call.thought_signature)
        }
    }
}

fn user_content_message_bytes(content: &UserMessageContent) -> u64 {
    match content {
        UserMessageContent::Text(text) => str_bytes(text),
        UserMessageContent::Blocks(parts) => parts.iter().map(user_content_bytes).sum(),
    }
}

impl Message {
    /// Whether this message is the prompt a run sent: a user message, the advisor's note, which
    /// is the prompt of the follow-up turn the review runs, or a round Frank started for an ask. A
    /// turn's boundary scans stop here.
    pub fn is_prompt(&self) -> bool {
        match self {
            Self::User(_) => true,
            Self::Custom(custom) => {
                matches!(custom.custom_type.as_str(), ADVISOR_TYPE | ASK_ROUND_TYPE)
            }
            _ => false,
        }
    }

    /// Whether this message is a round Frank started for an ask: a new prompt the user did not type.
    pub fn is_ask_round(&self) -> bool {
        matches!(self, Self::Custom(custom) if custom.custom_type == ASK_ROUND_TYPE)
    }

    /// The part of `estimate_bytes` that the inline images of the message's user content take.
    pub fn image_bytes(&self) -> u64 {
        match self {
            Message::System(_) | Message::Assistant(_) => 0,
            Message::User(message) => user_message_image_bytes(&message.content),
            Message::Custom(message) => user_message_image_bytes(&message.content),
            Message::ToolResult(result) => result.content.iter().map(image_block_bytes).sum(),
        }
    }

    /// An in-RAM size estimate in bytes: the string content the variant carries plus a fixed overhead
    /// per message and per field. Not a heap measurement.
    pub fn estimate_bytes(&self) -> u64 {
        match self {
            Message::System(message) => str_bytes(&message.content) + 64,
            Message::User(message) => user_content_message_bytes(&message.content) + 64,
            // A custom message goes to the model as a user message, so it counts like one, plus its details.
            Message::Custom(message) => {
                user_content_message_bytes(&message.content)
                    + message.details.as_ref().map_or(0, estimate_value_bytes)
                    + 64
            }
            Message::Assistant(reply) => {
                let blocks: u64 = reply.content.iter().map(assistant_content_bytes).sum();
                blocks
                    + str_bytes(&reply.api)
                    + str_bytes(&reply.provider)
                    + str_bytes(&reply.model)
                    + opt_bytes(&reply.response_model)
                    + opt_bytes(&reply.response_id)
                    + opt_bytes(&reply.error_message)
                    + 96
            }
            Message::ToolResult(result) => {
                let parts: u64 = result.content.iter().map(user_content_bytes).sum();
                str_bytes(&result.tool_call_id)
                    + str_bytes(&result.tool_name)
                    + parts
                    + result.details.as_ref().map_or(0, estimate_value_bytes)
                    + 64
            }
        }
    }
}

/// Modalities a model accepts as input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputModality {
    Text,
    Image,
}

/// The reasoning effort a turn asks for. The upstream `ThinkingLevel`, from the `defaultThinkingLevel`
/// setting: `off` sends no reasoning, the rest map to a provider's effort or budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    const LADDER: [Self; 7] = [
        Self::Off,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    /// The wire name: the setting value and the `thinkingLevel` a session entry stores.
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// The level a name stands for, or `None` for a name off the upstream ladder.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::LADDER.into_iter().find(|level| level.name() == name)
    }

    /// Where the level sits on the ladder, from 0 for `off` to 6 for `max`, so two levels compare.
    pub fn rank(self) -> usize {
        Self::LADDER
            .iter()
            .position(|level| *level == self)
            .unwrap_or(0)
    }

    /// `asked max, using high (model offers low, high, max)`: the note a role row, a seat row and
    /// a lane-start warning print when a requested level is not one the model offers. `asked` is
    /// the name that was asked (a role `reasoning`, a `--thinking` flag, a profile row), `used`
    /// the level the clamp picked, `offers` the levels the model row supports in ladder order.
    pub fn clamp_notice(asked: &str, used: Self, offers: &[Self]) -> String {
        let offered = offers
            .iter()
            .map(|level| level.name())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "asked {asked}, using {} (model offers {})",
            used.name(),
            if offers.is_empty() {
                "none"
            } else {
                offered.as_str()
            }
        )
    }
}

/// How long a cached prefix lives, from the `cacheRetention` setting, a model row's
/// `cacheRetention` or a seat's `cacheRetention`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheRetention {
    #[default]
    Short,
    Long,
    None,
}

impl CacheRetention {
    /// The wire name: the setting value and the `cacheRetention` a role file stores.
    pub fn name(self) -> &'static str {
        match self {
            Self::Short => "short",
            Self::Long => "long",
            Self::None => "none",
        }
    }

    /// The lifetime a name stands for, or `None` for any other word.
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Short, Self::Long, Self::None]
            .into_iter()
            .find(|retention| retention.name() == name)
    }
}

/// A chat model: the fields a request and a cost calculation read. The upstream `Model`, cut to M1.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    /// The id the provider expects on the wire.
    pub id: String,
    pub name: String,
    pub api: String,
    pub provider: String,
    pub base_url: String,
    /// Whether the model reasons. Unset in a row: false.
    #[serde(default)]
    pub reasoning: bool,
    pub input: Vec<InputModality>,
    pub cost: ModelCost,
    /// The input window in tokens. Unset: unknown, and nothing is budgeted from a window the row does not state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// Output tokens requested per reply. Unset: unknown; openai-completions sends no max-tokens field and anthropic-messages refuses the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Extra headers sent with every request, from the row's `headers` table.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Header carrying the conversation's session digest; absent means no session header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_header: Option<String>,
    /// The header that carries the API key. Unset: the protocol's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_header: Option<String>,
    /// Text placed before the key in `api_key_header`, e.g. `Bearer `. Unset: no prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_prefix: Option<String>,
    /// Value of the `anthropic-version` header on anthropic-messages. Unset: no code default; rows in models.toml set it explicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_version: Option<String>,
    /// Which max-tokens field openai-completions sends: `max_tokens` or `max_completion_tokens`. Unset: max_completion_tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens_field: Option<String>,
    /// Whether openai-completions asks for usage in streaming responses (`stream_options`). Unset: true (upstream compat default). False omits `stream_options`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_usage_in_streaming: Option<bool>,
    /// Whether openai-completions sends `store`. Unset: true, so the request sends `store: false`. True sends `store: false`; false omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_store: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_prompt_cache_key: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_retention: Option<String>,
    /// Whether openai-completions sends `tools: []` when the context declares no tools but the transcript has tool history. Unset: true (upstream buildParams, openai-completions.ts@746d995:853-862).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_empty_tools: Option<bool>,
    /// Longest tool name, in bytes, the endpoint accepts on openai-completions (the Vercel AI Gateway: 128). A longer name goes out clipped: its first bytes, "_", and 8 hex digits of FNV-1a over the whole name; the reply maps it back. Unset: no limit. At least 9.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name_max_length: Option<usize>,
    /// Whether an anthropic-messages row thinks through `thinking: {type: "adaptive"}` with `output_config.effort` instead of a token budget. Claude 5.x and Opus 4.7 and 4.8 return an empty thinking block for a budget request and refuse `disabled`. Unset: false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adaptive_thinking: Option<bool>,
    /// Whether an anthropic-messages row's model writes progress updates, so `thinkingProgressUpdates` asks it for `display: "updates"`. https://platform.claude.com/docs/en/build-with-claude/thinking/progress-updates/reference.md Unset: false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_updates: Option<bool>,
    /// The Anthropic per-message effort beta token, for an anthropic-messages row. On an adaptive row, a level change mid-chat rides as a role-system message carrying output_config.effort, and the provider adds this token to `anthropic-beta`. Blank or unset: off, and a changed top-level effort restarts the cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_message_effort: Option<String>,
    /// The fine-grained tool streaming beta token, for an anthropic-messages row. Anthropic buffers a tool call's argument JSON until the block ends unless this token is in anthropic-beta, so the arguments stream as they are written. Blank or unset: no token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_stream_beta: Option<String>,
    /// Requested levels mapped to provider effort values. Missing levels are unsupported. Unset uses protocol defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level_map: Option<BTreeMap<String, String>>,
    /// How long openai-completions waits, in milliseconds, for more body after `[DONE]` before it gives up on returning the socket to the pool. `0` gives up at once. Unset: 500.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_idle_ms: Option<u32>,
    /// The system block sent before Frank's system text, e.g. the provider's identity sentence. Unset: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_identity: Option<String>,
    /// Longest `tool_use` id an anthropic-messages row sends, in characters; longer ids are cut. Unset: 64, the provider limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id_max: Option<u32>,
    /// The room an anthropic-messages row keeps for the answer under a thinking budget, in tokens: the budget is cut to `maxTokens` minus this, and a budget cut to nothing becomes this. Unset: 1024 (upstream `adjustMaxTokensForThinking`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_output_tokens: Option<u32>,
    /// How many `cache_control` markers an anthropic-messages row spends per request. Unset: 4, the provider limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cache_breakpoints: Option<u32>,
    /// Longest `input` text, in UTF-16 code units, the `tts` tool sends to an openai-speech row. Unset: 15000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_chars: Option<u32>,
    /// Tool names the provider expects on the wire. A request tool whose name matches one of these, ignoring ASCII case, is sent under that name. Empty: no renaming.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wire_tool_names: Vec<String>,
    /// Tool types the provider runs itself. openai-completions sends each entry as `{"type": <name>}` ahead of the function tools, on every request. anthropic-messages sends each entry as a server tool with `type` set to the entry and `name` set to the entry without its `_YYYYMMDD` suffix, ahead of the function tools. Other apis do not read it. Empty means none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosted_tools: Vec<String>,
}

impl Model {
    pub fn key(&self) -> ModelKey {
        ModelKey {
            provider: self.provider.clone(),
            model: self.id.clone(),
        }
    }
    /// The per-message effort beta token this row sends, when the row takes per-message effort.
    pub fn per_message_effort_beta(&self) -> Option<&str> {
        let token = self.per_message_effort.as_deref()?.trim();
        let adaptive = self.reasoning && self.adaptive_thinking == Some(true);
        (adaptive && !token.is_empty()).then_some(token)
    }
    /// The fine-grained tool streaming beta token this row sends, when the row sets one.
    pub fn tool_stream_beta_token(&self) -> Option<&str> {
        let token = self.tool_stream_beta.as_deref()?.trim();
        (!token.is_empty()).then_some(token)
    }
}

/// One event of an assistant stream. The upstream `AssistantMessageEvent`, with the same `type`
/// strings, minus the reply-so-far snapshot the upstream repeats on every block event: on a stream of
/// deltas that snapshot made the bytes one reply writes grow with the square of its length.
/// `Start` seeds the reply and `Done`/`Error` carry it whole; every event between them carries
/// only what it added to the reply.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AssistantMessageEvent {
    /// The reply starts. This is the snapshot a client seeds before folding deltas into it.
    Start {
        partial: AssistantMessage,
    },
    TextStart {
        content_index: usize,
    },
    TextDelta {
        content_index: usize,
        delta: String,
    },
    TextEnd {
        content_index: usize,
        content: String,
    },
    ThinkingStart {
        content_index: usize,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
        /// The delta is part of a progress update, a note the model writes for the reader before
        /// a tool call, not of its private reasoning. Stream rules check notes as they check text.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        note: bool,
    },
    ThinkingEnd {
        content_index: usize,
        content: String,
    },
    /// A tool call's arguments start. `name` is the tool's name when the provider has it at this point,
    /// empty when it does not; an older daemon leaves it out. `id` is the call's id when the provider has
    /// it at this point; an older daemon, or a provider that sends the id later, leaves it out.
    ToolcallStart {
        content_index: usize,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    ToolcallDelta {
        content_index: usize,
        delta: String,
    },
    ToolcallEnd {
        content_index: usize,
        tool_call: ToolCall,
    },
    Done {
        reason: StopReason,
        message: AssistantMessage,
    },
    Error {
        reason: StopReason,
        error: AssistantMessage,
    },
}

/// The tail of the error a lane send answers when the daemon holds no running lane by that name,
/// and the prefix for a name the daemon holds no row for. `steer_live` steers first and reads
/// these to decide steer-or-revive, so the wording lives in one place.
pub const LANE_NOT_RUNNING: &str = "is not running";
pub const LANE_UNKNOWN: &str = "unknown lane ";
/// The tail of the error for a lane the roster retired and the archive holds: `frank lane show`
/// reads it and `frank lane revive` resumes it, so the wording names both.
pub const LANE_ARCHIVED: &str = "is archived: it settled and left the roster (lanes.keepSettled); frank lane show ID reads it, frank lane revive ID TEXT resumes it";

/// The parts around the machine and the successor in the cancel reason of a moved lane.
const MOVED_TO: &str = "moved to ";
const MOVED_AS: &str = " as ";

/// The error of a lane that was stopped because it moved: `successor` continues it on `machine`.
/// A wait reads it back with [`moved_to`] and follows the successor.
pub fn moved_reason(machine: &str, successor: &str) -> String {
    format!("{MOVED_TO}{machine}{MOVED_AS}{successor}")
}

/// The successor named by an error [`moved_reason`] wrote, and `None` for any other text.
pub fn moved_to(error: &str) -> Option<&str> {
    let (machine, successor) = error.strip_prefix(MOVED_TO)?.rsplit_once(MOVED_AS)?;
    (!machine.is_empty() && !successor.is_empty() && !successor.contains(char::is_whitespace))
        .then_some(successor)
}
