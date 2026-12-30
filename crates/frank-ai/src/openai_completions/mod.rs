//! The openai-completions provider: one OpenAI-compatible chat completions request, read as server-sent events.
//!
//! The request, the headers, the message conversion, the stream loop, the usage and the stop-reason
//! mapping live here. The message transforms are in `transform.rs`. SSE line framing buffers bytes,
//! so a character split across network chunks decodes whole.
//!
//! Deviations from the wire protocol: tool-call arguments are parsed when the call finishes, not
//! as partial JSON mid-stream, and a tool call whose name has not arrived yet is buffered without
//! a start event until a non-empty name lands (a call the stream never names emits no event and
//! leaves no block); `strict` and `tool_choice` are not sent; the instruction role is
//! always `system`; tool-result images are attached in a follow-up user message only for models
//! that accept images; a row's `hostedTools` are sent as `{"type": <name>}` entries ahead of the function tools.

use std::borrow::Cow;

use anyhow::{Context as _, Result, bail};
use frank_types::{
    AssistantContent, AssistantMessage, AssistantMessageEvent, Call, Context, FailureCode,
    InputModality, JsonObject, Ledger, Message, Model, StopReason, TextContent, ThinkingContent,
    ThinkingLevel, ToolCall, Usage, UserContent, UserMessageContent, classify_status,
    transient_code,
};
use reqwest::header::{CONTENT_TYPE, HeaderMap};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::accounts::AccountRow;
use crate::cache::{CacheControl, CacheOptions};
use crate::call;
use crate::catalog::{CacheMarkers, ModelRow};
use crate::credentials::{api_key_for, invalidate_for};
use crate::endpoint;
use crate::idle::{IdleTimeout, bounded};
use crate::output_cap;
use crate::provider::{BoxFuture, Endpoint, Provider};
use crate::retry;
use crate::sse::SseParser;
use crate::stream::StreamOptions;
use crate::transform::transform_messages;
use crate::wire::parse_arguments;
use frank_types::inflight::InflightMeter;
use frank_types::now_ms;

mod body;
use body::{
    Compat, MaxTokensField, Request, WireAssistant, WireContent, WireExtraContent, WireFunction,
    WireFunctionCall, WireFunctionTool, WireGoogleExtra, WireHostedTool, WireImageUrl, WireMessage,
    WirePart, WireResponseFormat, WireStreamOptions, WireTool, WireToolCall, prompt_cache_key,
    provider_options, provider_routing,
};

/// The reasoning fields a provider may stream, in the order they are read. A thinking block's
/// `thinking_signature` holds the name of the field it came from.
const REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_text"];

/// The `format` of each `reasoning_details` entry the frank proxy writes and reads back.
pub const PROXY_REASONING_FORMAT: &str = "frank-proxy-v1";

#[derive(Deserialize)]
struct Chunk {
    id: Option<String>,
    model: Option<String>,
    #[serde(default)]
    choices: Vec<Choice>,
    usage: Option<RawUsage>,
    error: Option<WireError>,
}

/// An in-stream error frame: `{"error":{"message":..,"code":503}}`.
#[derive(Deserialize)]
struct WireError {
    message: String,
    #[serde(default)]
    code: Value,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    delta: Delta,
    finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct Delta {
    content: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    reasoning_text: Option<String>,
    reasoning_details: Option<Value>,
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Deserialize)]
struct ToolCallDelta {
    index: Option<u64>,
    id: Option<String>,
    function: Option<FunctionDelta>,
    extra_content: Option<ExtraContent>,
}

#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

/// A tool call's provider-specific fields. Google sends its thought signature here.
#[derive(Deserialize)]
struct ExtraContent {
    google: Option<GoogleExtra>,
}

#[derive(Deserialize)]
struct GoogleExtra {
    thought_signature: Option<String>,
}

#[derive(Deserialize)]
struct RawUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    prompt_tokens_details: Option<PromptTokensDetails>,
    prompt_cache_hit_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    completion_tokens_details: Option<CompletionTokensDetails>,
}

#[derive(Deserialize)]
struct PromptTokensDetails {
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct CompletionTokensDetails {
    reasoning_tokens: Option<u64>,
}

/// Streams one reply and returns its final message. Each event goes to `on_event` as it happens:
/// `start`, the block events, then `done` or `error`.
///
/// The errors returned are a failing credential command, a row whose headers or `maxTokensField`
/// or `cacheMarkers` are invalid, and a failure before any event: a transport failure, a non-2xx
/// response, cancellation before the response arrives, or a provider error chunk before any content
/// block. They are returned as `Err` so the agent loop can classify them. Every later failure ends
/// the reply instead: a provider error chunk after content, a finish reason that is not a normal
/// stop, and cancellation once the stream has opened. Those emit an `error` event and return the
/// partial message with an `Error` or `Aborted` stop reason.
async fn stream(
    endpoint: Endpoint<'_>,
    options: StreamOptions,
    context: &Context,
    level: ThinkingLevel,
    cancel: &CancellationToken,
    ledger: &mut Ledger<'_>,
    on_event: &mut dyn FnMut(AssistantMessageEvent),
) -> Result<AssistantMessage> {
    let Endpoint { row, account } = endpoint;
    let inflight = ledger.inflight.clone();
    let StreamOptions {
        cache,
        idle,
        stream_event_max_bytes,
        json_object,
        fast_mode,
        ..
    } = options;
    let markers = Markers::resolve(row, account, cache)?;
    let key = tokio::select! {
        _ = cancel.cancelled() => bail!("request aborted"),
        key = api_key_for(row, account) => key?,
    };
    let mut compat = Compat::resolve(&row.model)?;
    compat.json_object = json_object;
    compat.provider_options = provider_options(row)?;
    compat.provider_routing = provider_routing(row)?;
    compat.fast_service_tier = row.fast_service_tier.clone().filter(|_| fast_mode);
    let mut request_headers = endpoint::headers(&row.model, &key, context.conversation_key)?;
    let mut turn = Turn::new(
        &row.model,
        idle,
        stream_event_max_bytes,
        call::begin(&row.model, account, ledger.purpose, ledger.attempt, context),
        on_event,
        inflight.clone(),
    );
    turn.call.billed = call::billed(row, account, call::subscription_login(row, account, &key))?;
    ledger.billed = turn.call.billed;
    let mut outcome = turn
        .run(request_headers, &compat, markers, context, level, cancel)
        .await;
    record_refusal(ledger, &mut turn, &outcome, cancel);
    if outcome.as_ref().is_err_and(|_| turn.unauthorized) {
        invalidate_for(row, account);
        let key = tokio::select! {
            _ = cancel.cancelled() => bail!("request aborted"),
            key = api_key_for(row, account) => key?,
        };
        request_headers = endpoint::headers(&row.model, &key, context.conversation_key)?;
        turn.call = call::begin(
            &row.model,
            account,
            ledger.purpose,
            ledger.attempt + 1,
            context,
        );
        turn.call.billed = call::billed(row, account, call::subscription_login(row, account, &key))?;
        ledger.billed = turn.call.billed;
        outcome = turn
            .run(request_headers, &compat, markers, context, level, cancel)
            .await;
        record_refusal(ledger, &mut turn, &outcome, cancel);
    }
    match outcome {
        Err(error)
            if !turn.started() || (error.is::<retry::ProviderError>() && !turn.has_content()) =>
        {
            Err(error)
        }
        outcome => {
            let (message, record) = turn.finish(outcome, cancel);
            ledger.push(record);
            Ok(message)
        }
    }
}

fn record_refusal(
    ledger: &mut Ledger<'_>,
    turn: &mut Turn<'_, '_>,
    outcome: &Result<()>,
    cancel: &CancellationToken,
) {
    if let Err(error) = outcome
        && (!turn.started() || (error.is::<retry::ProviderError>() && !turn.has_content()))
    {
        turn.record_usage();
        call::failed(&mut turn.call, cancel.is_cancelled(), error);
        ledger.push(std::mem::take(&mut turn.call));
    }
}

/// The cache markers one request carries, resolved from its row and the caller's cache options.
#[derive(Clone, Copy)]
struct Markers {
    control: CacheControl,
}

impl Markers {
    fn resolve(
        row: &ModelRow,
        account: Option<&AccountRow>,
        cache: CacheOptions,
    ) -> Result<Option<Self>> {
        match row.effective_cache_markers() {
            CacheMarkers::Off => Ok(None),
            CacheMarkers::Anthropic => Ok(row
                .cache_control(cache.retention, row.subscription_login(account))
                .map(|control| Self { control })),
            CacheMarkers::OpenAiCompat => bail!(
                "model '{}/{}' has cacheMarkers 'openai-compat', which openai-completions does not send yet",
                row.model.provider,
                row.model.id
            ),
        }
    }
}

/// Stamps the cache-control markers on a compat request: the first system
/// message, the last tool, and the last user, assistant or tool message that has text.
fn apply_markers(
    control: CacheControl,
    messages: &mut [WireMessage],
    tools: Option<&mut Vec<WireTool<'_>>>,
) {
    for message in messages.iter_mut() {
        if let WireMessage::System { content } = message {
            stamp(content, control);
            break;
        }
    }
    if let Some(WireTool::Function(tool)) = tools.and_then(|tools| tools.last_mut()) {
        tool.cache_control = Some(control);
    }
    for message in messages.iter_mut().rev() {
        let content = match message {
            WireMessage::User { content } | WireMessage::Tool { content, .. } => content,
            WireMessage::Assistant(assistant) => match assistant.content.as_mut() {
                Some(content) => content,
                None => continue,
            },
            WireMessage::System { .. } => continue,
        };
        if stamp(content, control) {
            break;
        }
    }
}

/// Puts `control` on the last text part of `content`, wrapping plain text first. Returns false when
/// there is no text part to mark.
fn stamp(content: &mut WireContent, control: CacheControl) -> bool {
    match content {
        WireContent::Text(text) => {
            if text.is_empty() {
                return false;
            }
            let text = std::mem::take(text);
            *content = WireContent::Parts(vec![WirePart::Text {
                text,
                cache_control: Some(control),
            }]);
            true
        }
        WireContent::Parts(parts) => {
            for part in parts.iter_mut().rev() {
                if let WirePart::Text { cache_control, .. } = part {
                    *cache_control = Some(control);
                    return true;
                }
            }
            false
        }
    }
}

/// True when a tool call or a tool result appears anywhere in the transcript.
fn has_tool_history(context: &Context) -> bool {
    context.messages.iter().any(|message| match message {
        Message::ToolResult(_) => true,
        Message::Assistant(assistant) => assistant
            .content
            .iter()
            .any(|block| matches!(block, AssistantContent::ToolCall(_))),
        Message::System(_) | Message::User(_) | Message::Custom(_) => false,
    })
}

/// A tool name the endpoint accepts: the name itself when it fits `max` bytes, otherwise its first
/// bytes, `_`, and 8 hex digits of FNV-1a over the whole name (9 bytes of suffix).
fn capped_name(name: &str, max: Option<usize>) -> Cow<'_, str> {
    let Some(max) = max.filter(|&max| name.len() > max) else {
        return Cow::Borrowed(name);
    };
    let hash = format!("{:08x}", frank_types::fnv1a_32(name.as_bytes()));
    let mut keep = max.saturating_sub(9).min(name.len());
    while !name.is_char_boundary(keep) {
        keep -= 1;
    }
    Cow::Owned(format!("{}_{hash}", &name[..keep]))
}

/// The request body for one turn. With `markers`, the system block, the last tool and the last
/// message each carry a `cache_control` marker.
fn request_body<'a>(
    model: &'a Model,
    context: &Context,
    compat: &'a Compat,
    markers: Option<Markers>,
    level: ThinkingLevel,
) -> Request<'a> {
    let mut declared: Vec<WireTool<'a>> = model
        .hosted_tools
        .iter()
        .map(|kind| {
            WireTool::Hosted(WireHostedTool {
                kind: kind.as_str(),
            })
        })
        .collect();
    declared.extend(context.tools.iter().flatten().map(|tool| {
        WireTool::Function(WireFunctionTool {
            kind: "function",
            function: WireFunction {
                name: capped_name(&tool.name, model.tool_name_max_length).into_owned(),
                description: tool.description.clone(),
                parameters: tool.parameters.clone(),
            },
            cache_control: None,
        })
    }));
    let offered = serde_json::to_string(&declared).unwrap_or_default();
    let tools = if !declared.is_empty() {
        Some(declared)
    } else if compat.send_empty_tools && has_tool_history(context) {
        Some(Vec::new())
    } else {
        None
    };
    let cap = output_cap::for_request(model, context);
    let (max_tokens, max_completion_tokens) = match compat.max_tokens_field {
        MaxTokensField::MaxTokens => (cap, None),
        MaxTokensField::MaxCompletionTokens => (None, cap),
    };
    let mut body = Request {
        model: &model.id,
        messages: wire_messages(model, context),
        stream: true,
        stream_options: compat.usage_in_streaming.then_some(WireStreamOptions {
            include_usage: true,
        }),
        max_tokens,
        max_completion_tokens,
        store: compat.store.then_some(false), tools,
        reasoning_effort: reasoning_effort(model, level),
        response_format: compat.json_object.then_some(WireResponseFormat {
            kind: "json_object",
        }),
        provider_options: compat.provider_options.clone(),
        provider: compat.provider_routing.clone(),
        service_tier: compat.fast_service_tier.as_deref(),
        prompt_cache_key: compat.prompt_cache_key.then(|| {
            prompt_cache_key(model, context.system_prompt.as_deref().unwrap_or_default(), &offered)
        }),
        prompt_cache_retention: compat.prompt_cache_retention.as_deref(),
    };
    if let Some(markers) = markers {
        apply_markers(markers.control, &mut body.messages, body.tools.as_mut());
    }
    body
}

fn reasoning_effort(model: &Model, level: ThinkingLevel) -> Option<&str> {
    if !model.reasoning {
        return None;
    }
    if let Some(map) = &model.thinking_level_map {
        return map.get(level.name()).map(String::as_str);
    }
    match level {
        ThinkingLevel::Off => None,
        ThinkingLevel::Minimal => Some("minimal"),
        ThinkingLevel::Low => Some("low"),
        ThinkingLevel::Medium => Some("medium"),
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => Some("high"),
    }
}

/// The `openai-completions` provider. The registry builds one for that api name.
pub struct OpenAiCompletions;

impl Provider for OpenAiCompletions {
    fn stream<'a>(
        &'a self,
        endpoint: Endpoint<'a>,
        options: StreamOptions,
        context: &'a Context,
        level: ThinkingLevel,
        cancel: &'a CancellationToken,
        ledger: &'a mut Ledger<'_>,
        on_event: &'a mut dyn FnMut(AssistantMessageEvent),
    ) -> BoxFuture<'a, Result<AssistantMessage>> {
        Box::pin(stream(
            endpoint, options, context, level, cancel, ledger, on_event,
        ))
    }
}

/// One open text or thinking block is `current`. A tool call is tracked in `tools`. Opening a
/// block closes the current one, so `current` is always the most recent block.
struct Turn<'m, 's> {
    model: &'m Model,
    idle: IdleTimeout,
    stream_event_max_bytes: usize,
    output: AssistantMessage,
    call: Call,
    sink: &'s mut dyn FnMut(AssistantMessageEvent),
    current: Option<usize>,
    tools: Vec<ToolScratch>,
    finish_reason: Option<String>,
    started: bool,
    wire_model: Option<String>,
    inflight: Option<std::sync::Arc<InflightMeter>>,
    /// (wire name, original name) for each declared tool whose name the row caps.
    tool_names: Vec<(String, String)>,
    /// The last response's status was 401: the one error `stream` sends again with a fresh key.
    unauthorized: bool,
    /// The request's cache marker asked for the one-hour lifetime. Set by `run` from its markers.
    asked_1h: bool,
}

struct ToolScratch {
    /// The index of the pushed tool-call block, assigned when a non-empty name
    /// arrives; `None` while the call is still pending (no block, no start event).
    content_index: Option<usize>,
    stream_index: Option<u64>,
    /// The id seen so far, buffered while pending and copied into the block at
    /// promotion. Empty when none has arrived.
    id: String,
    /// Argument fragments received before promotion, in arrival order. Each is
    /// flushed as its own `ToolcallDelta` after the start, so the concatenation
    /// stays in stream order; `partial_args` keeps the whole for the final parse.
    buffered_args: Vec<String>,
    partial_args: String,
    /// The thought signature streamed for the call, buffered while pending like the id.
    thought_signature: Option<String>,
}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Thinking(&'static str),
}

impl<'m, 's> Turn<'m, 's> {
    fn new(
        model: &'m Model,
        idle: IdleTimeout,
        stream_event_max_bytes: usize,
        call: Call,
        sink: &'s mut dyn FnMut(AssistantMessageEvent),
        inflight: Option<std::sync::Arc<InflightMeter>>,
    ) -> Self {
        Self {
            model,
            idle,
            stream_event_max_bytes,
            output: AssistantMessage {
                content: Vec::new(),
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                response_model: None,
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::Pending,
                error_message: None,
                timestamp: now_ms(),
                duration_ms: None,
                thinking_level: None,
                web_sources: Vec::new(),
                paused_blocks: Vec::new(),
                replay_key: None,
            },
            call,
            sink,
            current: None,
            tools: Vec::new(),
            finish_reason: None,
            started: false,
            unauthorized: false,
            wire_model: None,
            inflight,
            tool_names: Vec::new(),
            asked_1h: false,
        }
    }

    async fn run(
        &mut self,
        headers: HeaderMap,
        compat: &Compat,
        markers: Option<Markers>,
        context: &Context,
        level: ThinkingLevel,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let inflight = self.inflight.clone();
        let model = self.model;
        self.tool_names = context
            .tools
            .iter()
            .flatten()
            .filter_map(|tool| {
                let wire = capped_name(&tool.name, model.tool_name_max_length);
                (wire != tool.name).then(|| (wire.into_owned(), tool.name.clone()))
            })
            .collect();
        let clash = self.tool_names.iter().find(|(wire, _)| {
            context
                .tools
                .iter()
                .flatten()
                .filter(|tool| capped_name(&tool.name, model.tool_name_max_length) == *wire)
                .count()
                > 1
        });
        if let Some((wire, original)) = clash {
            bail!("tool {original} clips to {wire}, which another declared tool already has");
        }
        self.asked_1h = markers.is_some_and(|marker| marker.control.ttl == Some("1h"));
        let body = request_body(model, context, compat, markers, level);
        let bytes = serde_json::to_vec(&body).context("serializing request body")?;
        let url = endpoint::url(model, "chat/completions");
        self.call.timing.request_start_ms = Some(now_ms());
        if let Some(meter) = inflight.as_deref() {
            meter.begin(bytes.len() as u64);
        }
        // `.json()` set this only when the row's headers left it out; `.header()` would append a second one.
        let mut headers = headers;
        headers
            .entry(CONTENT_TYPE)
            .or_insert(reqwest::header::HeaderValue::from_static(
                "application/json",
            ));
        // Declared before `response` so the stream is counted until its body is gone.
        let client = endpoint::lease();
        let mut response = tokio::select! {
            _ = cancel.cancelled() => bail!("request aborted"),
            sent = retry::until_headers(self.idle, &model.id, client
                .post(url)
                .headers(headers)
                .body(bytes)
                .send()) => sent?.map_err(|error| -> anyhow::Error {
                    if error.is_builder() {
                        return anyhow::Error::new(error);
                    }
                    retry::transport_error(error)
                })
                .with_context(|| format!("sending request for model '{}'", model.id))?,
        };
        let status = response.status();
        self.call.http_status = Some(status.as_u16());
        self.call.rate_limit = retry::rate_limit_headers(response.headers());
        if !status.is_success() {
            // `response.text()` consumes the response, so the headers the error reads are taken first.
            let headers = response.headers().clone();
            let wait = self.idle.wait();
            let read = tokio::select! {
                _ = cancel.cancelled() => bail!("request aborted"),
                read = bounded(
                    &wait,
                    &model.id,
                    retry::error_body(&mut response, self.stream_event_max_bytes),
                ) => read,
            };
            let text = match read {
                Ok(Ok(text)) => text,
                // The status already arrived, so a body Frank could not read (including one that
                // went idle) costs only its text: the status still decides whether it retries.
                Ok(Err(error)) => format!("reading the response body failed: {error}"),
                Err(idle) => idle.to_string(),
            };
            // Set only once the 401 error is complete: a cancel during the body read must not send again.
            self.unauthorized = status == reqwest::StatusCode::UNAUTHORIZED;
            return Err(retry::status_error(&model.id, status, &headers, &text));
        }

        self.emit(AssistantMessageEvent::Start {
            partial: self.output.clone(),
        });
        let mut parser = SseParser::provider_events(self.stream_event_max_bytes);
        let mut idle = self.idle.wait();
        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => bail!("request aborted"),
                chunk = bounded(&idle, &model.id, response.chunk()) => chunk?.context(FailureCode::READING_PROVIDER_STREAM)?,
            };
            if let Some(bytes) = &chunk {
                idle.record(bytes);
                if let Some(meter) = inflight.as_deref() {
                    meter.received(bytes.len() as u64);
                }
            }
            let mut done = chunk.is_none();
            let payloads = match chunk {
                Some(bytes) => parser.push(&bytes)?,
                None => parser.finish()?,
            };
            for payload in payloads {
                if payload == "[DONE]" {
                    done = true;
                    break;
                }
                let chunk: Chunk =
                    serde_json::from_str(&payload).context("parsing provider stream chunk")?;
                self.apply_chunk(chunk)?;
            }
            if done {
                break;
            }
        }
        self.call.timing.done_ms = Some(now_ms());
        // A body read to its end is what returns the socket to the client's pool, so drain it for
        // reuse. A server that leaves the chunked body open after `[DONE]` must not hold the reply
        // or ignore a cancel, so the drain is capped in total and the cancel wins. A read error here
        // costs only the socket's reuse: the reply is already complete.
        let drain = tokio::time::sleep(compat.drain_idle);
        tokio::pin!(drain);
        loop {
            let more = tokio::select! {
                _ = cancel.cancelled() => bail!("request aborted"),
                _ = &mut drain => break,
                chunk = response.chunk() => matches!(chunk, Ok(Some(_))),
            };
            if !more {
                break;
            }
        }

        let Some(reason) = self.finish_reason.take() else {
            bail!("{}", FailureCode::STREAM_ENDED_WITHOUT_FINISH_REASON);
        };
        let (stop_reason, detail) = map_finish_reason(&reason)?;
        self.output.stop_reason = stop_reason;
        if let Some(detail) = detail {
            self.output.error_message =
                Some(frank_types::refusal_line(&self.output.model, &detail));
        }
        self.finish_blocks();
        Ok(())
    }

    fn apply_chunk(&mut self, chunk: Chunk) -> Result<()> {
        if let Some(error) = chunk.error {
            let code = frame_failure(&error.code, self.call.http_status, &error.message);
            let detail = error.message;
            // The route retires an account from the status slot in this message, not from the
            // JSON code field, which does not leave this function.
            let status = frame_status(&error.code).or(self.call.http_status);
            let message = match status {
                Some(status @ (401 | 403)) => {
                    format!("{} (HTTP {status}) {detail}", FailureCode::PROVIDER_ERROR)
                }
                _ => format!("{} {detail}", FailureCode::PROVIDER_ERROR),
            };
            // The call records the status the frame names, never the stream's 200.
            if let Some(status) = frame_status(&error.code) {
                self.call.http_status = Some(status);
            }
            return Err(retry::ProviderError {
                code,
                message,
                retry_after: None,
                no_retry: false,
            }
            .into());
        }
        if self.output.response_id.is_none() {
            self.output.response_id = chunk.id;
        }
        if self.wire_model.is_none() {
            self.wire_model = chunk.model.clone();
        }
        if let Some(model) = chunk.model.filter(|model| *model != self.model.id)
            && self.output.response_model.is_none()
        {
            self.output.response_model = Some(model);
        }
        if let Some(usage) = chunk.usage {
            self.output.usage = usage_from(&usage, self.model, self.asked_1h);
        }
        for choice in chunk.choices {
            if let Some(reason) = choice.finish_reason {
                self.finish_reason = Some(reason);
            }
            let delta = choice.delta;
            if let Some(text) = delta.content.as_deref().filter(|text| !text.is_empty()) {
                self.stream_block(Kind::Text, text);
            }
            if let Some((field, text)) = reasoning_delta(&delta) {
                self.stream_block(Kind::Thinking(field), text);
            }
            if let Some(details) = delta.reasoning_details.filter(is_proxy_reasoning) {
                self.attach_reasoning_details(details.to_string());
            }
            for call in delta.tool_calls.unwrap_or_default() {
                self.tool_call_delta(call);
            }
        }
        Ok(())
    }

    /// Appends text or reasoning to the open block of the same kind, or opens one.
    fn stream_block(&mut self, kind: Kind, delta: &str) {
        self.mark_first_output();
        if matches!(kind, Kind::Text) {
            self.mark_first_token();
        }
        let reusable = self.current.filter(|&index| {
            matches!(
                (&self.output.content[index], kind),
                (AssistantContent::Text(_), Kind::Text)
                    | (AssistantContent::Thinking(_), Kind::Thinking(_))
            )
        });
        let index = match reusable {
            Some(index) => index,
            None => {
                self.finish_current();
                let block = match kind {
                    Kind::Text => AssistantContent::Text(TextContent {
                        text: String::new(),
                    }),
                    Kind::Thinking(field) => AssistantContent::Thinking(ThinkingContent {
                        thinking: String::new(),
                        thinking_signature: Some(field.to_owned()),
                        redacted: None,
                    }),
                };
                let index = self.push_block(block);
                self.current = Some(index);
                self.emit(match kind {
                    Kind::Text => AssistantMessageEvent::TextStart {
                        content_index: index,
                    },
                    Kind::Thinking(_) => AssistantMessageEvent::ThinkingStart {
                        content_index: index,
                    },
                });
                index
            }
        };
        match &mut self.output.content[index] {
            AssistantContent::Text(text) => text.text.push_str(delta),
            AssistantContent::Thinking(thinking) => thinking.thinking.push_str(delta),
            AssistantContent::ToolCall(_) => {}
        }
        let event = match kind {
            Kind::Text => AssistantMessageEvent::TextDelta {
                content_index: index,
                delta: delta.to_owned(),
            },
            Kind::Thinking(_) => AssistantMessageEvent::ThinkingDelta {
                content_index: index,
                delta: delta.to_owned(),
                note: false,
            },
        };
        self.emit(event);
    }

    /// Stores a proxy reply's reasoning array as the signature of its first thinking block. A reply
    /// with no thinking block gets an empty one that carries it.
    fn attach_reasoning_details(&mut self, details: String) {
        match self
            .output
            .content
            .iter()
            .position(|block| matches!(block, AssistantContent::Thinking(_)))
        {
            Some(index) => {
                if let AssistantContent::Thinking(thinking) = &mut self.output.content[index] {
                    thinking.thinking_signature = Some(details);
                }
            }
            None => {
                self.finish_current();
                let index = self.push_block(AssistantContent::Thinking(ThinkingContent {
                    thinking: String::new(),
                    thinking_signature: Some(details),
                    redacted: None,
                }));
                self.emit(AssistantMessageEvent::ThinkingStart {
                    content_index: index,
                });
                self.finish_block(index);
            }
        }
    }

    /// Applies one streamed tool-call fragment. A non-empty id that matches an existing call
    /// joins that call. Otherwise the fragment continues the latest call at its stream index,
    /// when that call has no id yet or the fragment has none. Anything else opens a new call:
    /// a new id on a used index is a new call, and the latest call at the index is the one continued.
    /// The declared tool name behind a wire name the row capped; any other name is returned unchanged.
    fn original_tool_name(&self, name: String) -> String {
        match self.tool_names.iter().find(|(wire, _)| *wire == name) {
            Some((_, original)) => original.clone(),
            None => name,
        }
    }

    /// The buffered id of a scratch: the pushed block's id once promoted, else the
    /// id buffered while pending.
    fn scratch_id<'a>(&'a self, scratch: &'a ToolScratch) -> &'a str {
        match scratch.content_index {
            Some(index) => match &self.output.content[index] {
                AssistantContent::ToolCall(known) => &known.id,
                _ => &scratch.id,
            },
            None => &scratch.id,
        }
    }

    /// Pushes the named block for a pending scratch, emits its one `ToolcallStart`
    /// with the real name and buffered id, and flushes every buffered argument
    /// fragment as a `ToolcallDelta` in arrival order. `finish_current` runs first
    /// when a text or thinking block is still open (opening a block closes it).
    fn promote_tool(&mut self, index: usize, name: String) -> usize {
        self.finish_current();
        let id = self.tools[index].id.clone();
        let content_index = self.push_block(AssistantContent::ToolCall(Box::new(ToolCall {
            id: id.clone(),
            name: name.clone(),
            arguments_error: None,
            arguments: JsonObject::new(),
            thought_signature: self.tools[index].thought_signature.clone(),
        })));
        self.tools[index].content_index = Some(content_index);
        let buffered = std::mem::take(&mut self.tools[index].buffered_args);
        self.emit(AssistantMessageEvent::ToolcallStart {
            content_index,
            name,
            id: (!id.is_empty()).then_some(id),
        });
        for delta in buffered {
            self.emit(AssistantMessageEvent::ToolcallDelta {
                content_index,
                delta,
            });
        }
        content_index
    }

    fn tool_call_delta(&mut self, call: ToolCallDelta) {
        self.mark_first_output();
        let fragment_id = call.id.as_deref().filter(|id| !id.is_empty());
        let position = fragment_id
            .and_then(|id| {
                self.tools
                    .iter()
                    .position(|tool| self.scratch_id(tool) == id)
            })
            .or_else(|| {
                let latest = self
                    .tools
                    .iter()
                    .rposition(|tool| call.index.is_some() && tool.stream_index == call.index)?;
                (fragment_id.is_none() || self.scratch_id(&self.tools[latest]).is_empty())
                    .then_some(latest)
            });
        let signature = call
            .extra_content
            .and_then(|extra| extra.google)
            .and_then(|google| google.thought_signature)
            .filter(|signature| !signature.is_empty());
        let (name, arguments) = call
            .function
            .map_or((None, None), |function| (function.name, function.arguments));
        let name = name.map(|name| self.original_tool_name(name));
        let index = match position {
            Some(position) => position,
            None => {
                self.tools.push(ToolScratch {
                    content_index: None,
                    stream_index: call.index,
                    id: fragment_id.map(str::to_owned).unwrap_or_default(),
                    buffered_args: Vec::new(),
                    partial_args: String::new(),
                    thought_signature: None,
                });
                self.tools.len() - 1
            }
        };
        if self.tools[index].id.is_empty()
            && let Some(id) = fragment_id
        {
            self.tools[index].id = id.to_owned();
        }
        let pending = self.tools[index].content_index.is_none();
        if let Some(signature) = signature {
            let content_index = self.tools[index].content_index;
            match content_index {
                Some(content_index) => {
                    self.tool_call_mut(content_index).thought_signature = Some(signature);
                }
                None => self.tools[index].thought_signature = Some(signature),
            }
        }
        let known_name = if pending {
            name.clone().filter(|name| !name.is_empty())
        } else {
            None
        };
        if pending {
            if let Some(name) = known_name {
                let content_index = self.promote_tool(index, name);
                // An id arriving on the naming fragment joins the block at promotion.
                if self.tools[index].id.is_empty()
                    && let Some(id) = fragment_id
                {
                    self.tools[index].id = id.to_owned();
                }
                let scratch_id = self.tools[index].id.clone();
                let known = self.tool_call_mut(content_index);
                if known.id.is_empty() && !scratch_id.is_empty() {
                    known.id = scratch_id;
                }
            }
        } else {
            if let Some(content_index) = self.tools[index].content_index {
                let (id_empty, name_empty) = match &self.output.content[content_index] {
                    AssistantContent::ToolCall(known) => {
                        (known.id.is_empty(), known.name.is_empty())
                    }
                    _ => (false, false),
                };
                if id_empty
                    && let Some(id) = fragment_id
                {
                    self.tools[index].id = id.to_owned();
                    self.tool_call_mut(content_index).id = id.to_owned();
                }
                if name_empty
                    && let Some(name) = name.clone().filter(|name| !name.is_empty())
                {
                    self.tool_call_mut(content_index).name = name;
                }
            }
        }
        if let Some(delta) = arguments.filter(|arguments| !arguments.is_empty()) {
            self.tools[index].partial_args.push_str(&delta);
            match self.tools[index].content_index {
                Some(content_index) => {
                    self.emit(AssistantMessageEvent::ToolcallDelta {
                        content_index,
                        delta,
                    });
                }
                None => {
                    self.tools[index].buffered_args.push(delta);
                }
            }
        }
    }

    fn finish_current(&mut self) {
        if let Some(index) = self.current.take() {
            self.finish_block(index);
        }
    }

    /// Emits the end event for a text or thinking block.
    fn finish_block(&mut self, index: usize) {
        let event = match &self.output.content[index] {
            AssistantContent::Text(text) => AssistantMessageEvent::TextEnd {
                content_index: index,
                content: text.text.clone(),
            },
            AssistantContent::Thinking(thinking) => AssistantMessageEvent::ThinkingEnd {
                content_index: index,
                content: thinking.thinking.clone(),
            },
            AssistantContent::ToolCall(_) => return,
        };
        self.emit(event);
    }

    /// Closes every open block at the end of the stream. The open text or thinking block is always
    /// the last block, so the tool calls close first, in order. A pending scratch the stream never
    /// named has no block and emitted no event, so it is simply discarded; a pushed empty-name
    /// block (a defensive remnant) is likewise removed without a `ToolcallEnd`. Removals run
    /// last, in reverse, so the indices still to remove stay valid.
    fn finish_blocks(&mut self) {
        let mut nameless = Vec::new();
        for tool in std::mem::take(&mut self.tools) {
            match tool.content_index {
                None => {}
                Some(content_index) if self.tool_call_mut(content_index).name.is_empty() => {
                    nameless.push(content_index);
                }
                Some(_) => self.finish_tool(tool),
            }
        }
        self.finish_current();
        // A call the stream never named cannot run, so it is not kept. Removed last, in reverse,
        // so the indices of the calls and blocks still to remove stay valid.
        for index in nameless.into_iter().rev() {
            self.output.content.remove(index);
        }
    }

    fn finish_tool(&mut self, tool: ToolScratch) {
        let content_index = tool.content_index.unwrap_or_else(|| {
            unreachable!("a pending scratch has no block to finish")
        });
        let call = self.tool_call_mut(content_index);
        let (arguments, arguments_error) = parse_arguments(&call.name, &tool.partial_args);
        call.arguments = arguments;
        call.arguments_error = arguments_error;
        let tool_call = call.clone();
        self.emit(AssistantMessageEvent::ToolcallEnd {
            content_index,
            tool_call,
        });
    }

    fn push_block(&mut self, block: AssistantContent) -> usize {
        self.output.content.push(block);
        self.output.content.len() - 1
    }

    fn tool_call_mut(&mut self, index: usize) -> &mut ToolCall {
        match &mut self.output.content[index] {
            AssistantContent::ToolCall(call) => call,
            AssistantContent::Text(_) | AssistantContent::Thinking(_) => {
                unreachable!("a tool scratch always points at a tool call block")
            }
        }
    }

    /// Stamps the first content of the reply. Only the first call sets it.
    fn mark_first_token(&mut self) {
        self.call.timing.first_token_ms.get_or_insert_with(now_ms);
    }

    fn mark_first_output(&mut self) {
        self.call.timing.first_output_ms.get_or_insert_with(now_ms);
    }

    fn emit(&mut self, event: AssistantMessageEvent) {
        self.started = true;
        (self.sink)(event);
    }

    fn started(&self) -> bool {
        self.started
    }

    fn has_content(&self) -> bool {
        !self.output.content.is_empty()
    }

    fn finish(
        mut self,
        outcome: Result<()>,
        cancel: &CancellationToken,
    ) -> (AssistantMessage, Call) {
        self.call.timing.done_ms.get_or_insert_with(now_ms);
        match outcome {
            Ok(()) => {
                if let Some(status) = self.call.http_status {
                    call::replied(&mut self.call, self.model, &self.output, status);
                }
                let event = AssistantMessageEvent::Done {
                    reason: self.output.stop_reason,
                    message: self.output.clone(),
                };
                self.emit(event);
            }
            Err(error) => {
                let aborted = cancel.is_cancelled();
                let reason = if aborted {
                    StopReason::Aborted
                } else {
                    StopReason::Error
                };
                self.call.stop_reason = Some(reason);
                call::failed(&mut self.call, aborted, &error);
                self.record_usage();
                self.output.stop_reason = reason;
                self.output.error_message = Some(format!("{error:#}"));
                let event = AssistantMessageEvent::Error {
                    reason,
                    error: self.output.clone(),
                };
                self.emit(event);
            }
        }
        self.call.model_served = self.served_model();
        (self.output, self.call)
    }

    /// Copies the usage, cost and served model the reply holds so far onto its call record.
    fn record_usage(&mut self) {
        self.call.usage = self.output.usage.clone();
        self.call.cost = self.output.usage.cost.total();
        self.call.cost_source = call::cost_source(self.model, &self.output.usage);
        self.call.context.used = self.output.usage.total_tokens;
        self.call.model_served = self.served_model();
    }

    /// The model the provider named for this reply, from the wire when it sent one.
    fn served_model(&self) -> Option<String> {
        self.wire_model
            .clone()
            .or_else(|| self.output.response_model.clone())
    }
}

/// Reads the first non-empty reasoning field of a delta.
fn reasoning_delta(delta: &Delta) -> Option<(&'static str, &str)> {
    let fields = [
        ("reasoning_content", &delta.reasoning_content),
        ("reasoning", &delta.reasoning),
        ("reasoning_text", &delta.reasoning_text),
    ];
    fields.into_iter().find_map(|(name, text)| {
        text.as_deref()
            .filter(|text| !text.is_empty())
            .map(|text| (name, text))
    })
}

/// True for the proxy's reasoning array: non-empty, with every entry in `PROXY_REASONING_FORMAT`.
fn is_proxy_reasoning(details: &Value) -> bool {
    details.as_array().is_some_and(|items| {
        !items.is_empty()
            && items.iter().all(|item| {
                item.get("format").and_then(Value::as_str) == Some(PROXY_REASONING_FORMAT)
            })
    })
}

/// The proxy's reasoning array a reply carries, read from a thinking block's signature. The `[`
/// test runs before the parse, so the plain reasoning-field names never reach it.
fn proxy_reasoning(message: &AssistantMessage) -> Option<Value> {
    message.content.iter().find_map(|block| match block {
        AssistantContent::Thinking(thinking) => thinking
            .thinking_signature
            .as_deref()
            .filter(|signature| signature.starts_with('['))
            .and_then(|signature| serde_json::from_str::<Value>(signature).ok())
            .filter(is_proxy_reasoning),
        AssistantContent::Text(_) | AssistantContent::ToolCall(_) => None,
    })
}

/// Maps a finish reason, keeping the raw detail a policy stop carries.
/// Any reason not listed is an error.
fn map_finish_reason(reason: &str) -> Result<(StopReason, Option<String>)> {
    Ok(match reason {
        "stop" | "end" => (StopReason::Stop, None),
        "length" => (StopReason::Length, None),
        "tool_calls" | "function_call" => (StopReason::ToolUse, None),
        "content_filter" => (
            StopReason::Refusal,
            Some(
                "the provider stopped this turn (content_filter). Send another prompt, or start a fresh session."
                    .to_owned(),
            ),
        ),
        other => bail!("Provider finish_reason: {other}"),
    })
}

/// Reads a chunk's usage. Cache read is `prompt_tokens_details.cached_tokens`, else
/// `prompt_cache_hit_tokens`, else `cached_tokens`. Cache write is
/// `prompt_tokens_details.cache_write_tokens`, else `cache_creation_input_tokens`, else zero: this
/// wire reports no cache write for a reply that billed none, so its cost total is known.
/// `input` is `prompt_tokens` less the cache counts reported; a count the wire omits stays `None`.
/// The cost is `ModelCost::cost_of_request`, with `asked_1h` from the request's cache marker.
fn usage_from(raw: &RawUsage, model: &Model, asked_1h: bool) -> Usage {
    let details = raw.prompt_tokens_details.as_ref();
    let cache_read = details
        .and_then(|details| details.cached_tokens)
        .or(raw.prompt_cache_hit_tokens)
        .or(raw.cached_tokens);
    let cache_write = details
        .and_then(|details| details.cache_write_tokens)
        .or(raw.cache_creation_input_tokens)
        .or(Some(0));
    let input = raw.prompt_tokens.and_then(|prompt| {
        prompt
            .checked_sub(cache_read.unwrap_or(0))?
            .checked_sub(cache_write.unwrap_or(0))
    });
    let output = raw.completion_tokens;
    let total_tokens = raw
        .prompt_tokens
        .zip(output)
        .and_then(|(prompt, output)| prompt.checked_add(output));
    let counts = Usage {
        input,
        output,
        cache_read,
        cache_write,
        reasoning: raw
            .completion_tokens_details
            .as_ref()
            .and_then(|details| details.reasoning_tokens),
        total_tokens,
        ..Usage::default()
    };
    Usage {
        cost: model.cost.cost_of_request(&counts, asked_1h),
        ..counts
    }
}

/// The failure code of an in-stream error frame. A numeric `code` (a JSON number or a numeric
/// string such as "503") is classified by its status. Otherwise the text decides. A 200 stream
/// frame that would have been `Rejected` is a server failure, so a missing code is not a client
/// reject. Quota and overflow text still win, because `classify_status` reads them before the status.
/// The numeric status an in-stream error frame names, when its `code` is a status.
fn frame_status(code: &Value) -> Option<u16> {
    match code {
        Value::Number(number) => number.as_u64().and_then(|n| u16::try_from(n).ok()),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn frame_failure(code: &Value, http_status: Option<u16>, detail: &str) -> FailureCode {
    let numeric = frame_status(code);
    let transient = transient_code(detail);
    match numeric {
        Some(status) => match (classify_status(status, detail), transient) {
            (FailureCode::Rejected, Some(transient)) => transient,
            (classified, _) => classified,
        },
        None => match transient {
            Some(transient) => transient,
            None => {
                let classified = classify_status(http_status.unwrap_or(0), detail);
                if classified == FailureCode::Rejected && http_status == Some(200) {
                    FailureCode::Server
                } else {
                    classified
                }
            }
        },
    }
}

/// Converts the transcript to the wire, after the request transforms. The system prompt leads.
/// Consecutive tool results form one run. For a model that accepts images, their images follow in
/// one user message.
fn wire_messages(model: &Model, context: &Context) -> Vec<WireMessage> {
    let mut wire = Vec::new();
    if let Some(prompt) = context
        .system_prompt
        .as_deref()
        .filter(|prompt| !prompt.is_empty())
    {
        wire.push(WireMessage::System {
            content: WireContent::Text(prompt.to_owned()),
        });
    }
    let transcript = transform_messages(context, model);
    let accepts_images = model.input.contains(&InputModality::Image);
    let mut index = 0;
    while index < transcript.len() {
        match &transcript[index] {
            Message::System(system) => {
                if !system.content.is_empty() {
                    wire.push(WireMessage::System {
                        content: WireContent::Text(system.content.clone()),
                    });
                }
                index += 1;
            }
            Message::User(user) => {
                if let Some(content) = user_wire(&user.content) {
                    wire.push(WireMessage::User { content });
                }
                index += 1;
            }
            Message::Custom(custom) => {
                if let Some(content) = user_wire(&custom.content) {
                    wire.push(WireMessage::User { content });
                }
                index += 1;
            }
            Message::Assistant(assistant) => {
                if let Some(message) = assistant_wire(model, assistant) {
                    wire.push(message);
                }
                index += 1;
            }
            Message::ToolResult(_) => {
                let mut images = Vec::new();
                while let Some(Message::ToolResult(result)) = transcript.get(index) {
                    wire.push(WireMessage::Tool {
                        tool_call_id: result.tool_call_id.clone(),
                        content: WireContent::Text(tool_text(&result.content)),
                    });
                    if accepts_images {
                        images.extend(result.content.iter().filter_map(image_part));
                    }
                    index += 1;
                }
                if !images.is_empty() {
                    let mut parts = vec![WirePart::Text {
                        text: "Attached image(s) from tool result:".to_owned(),
                        cache_control: None,
                    }];
                    parts.extend(images);
                    wire.push(WireMessage::User {
                        content: WireContent::Parts(parts),
                    });
                }
            }
        }
    }
    wire
}

fn user_wire(content: &UserMessageContent) -> Option<WireContent> {
    match content {
        UserMessageContent::Text(text) => Some(WireContent::Text(text.clone())),
        UserMessageContent::Blocks(blocks) => {
            let parts: Vec<WirePart> = blocks
                .iter()
                .filter_map(|block| match block {
                    UserContent::Text(text) => (!text.text.is_empty()).then(|| WirePart::Text {
                        text: text.text.clone(),
                        cache_control: None,
                    }),
                    UserContent::Image(_) => image_part(block),
                })
                .collect();
            (!parts.is_empty()).then_some(WireContent::Parts(parts))
        }
    }
}

fn image_part(block: &UserContent) -> Option<WirePart> {
    match block {
        UserContent::Image(image) => Some(WirePart::ImageUrl {
            image_url: WireImageUrl {
                url: format!("data:{};base64,{}", image.mime_type, image.data),
            },
        }),
        UserContent::Text(_) => None,
    }
}

/// A tool result's text, joined with newlines. A result with no text says so.
fn tool_text(content: &[UserContent]) -> String {
    let text = content
        .iter()
        .filter_map(|block| match block {
            UserContent::Text(text) => Some(text.text.as_str()),
            UserContent::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if !text.is_empty() {
        return text;
    }
    if content
        .iter()
        .any(|block| matches!(block, UserContent::Image(_)))
    {
        "(see attached image)".to_owned()
    } else {
        "(no tool output)".to_owned()
    }
}

/// An assistant message's wire form. Its text joins into `content`. Its tool calls go into
/// `tool_calls`. Its thinking goes back under the reasoning field it came from. A message with
/// neither text nor tool calls is skipped.
fn assistant_wire(model: &Model, message: &AssistantMessage) -> Option<WireMessage> {
    let reasoning = proxy_reasoning(message);
    // The reasoning array holds offsets into the text, so blank text blocks are sent too.
    let text: String = message
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) if reasoning.is_some() || !text.text.trim().is_empty() => {
                Some(text.text.as_str())
            }
            AssistantContent::Text(_)
            | AssistantContent::Thinking(_)
            | AssistantContent::ToolCall(_) => None,
        })
        .collect();
    let thinking: Vec<&ThinkingContent> = message
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Thinking(thinking) if !thinking.thinking.trim().is_empty() => {
                Some(thinking)
            }
            AssistantContent::Text(_)
            | AssistantContent::Thinking(_)
            | AssistantContent::ToolCall(_) => None,
        })
        .collect();
    let tool_calls: Vec<WireToolCall> = message
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::ToolCall(call) => Some(WireToolCall {
                id: call.id.clone(),
                kind: "function",
                function: WireFunctionCall {
                    name: capped_name(&call.name, model.tool_name_max_length).into_owned(),
                    arguments: Value::Object(call.arguments.clone()).to_string(),
                },
                extra_content: call.thought_signature.as_ref().map(|signature| {
                    WireExtraContent {
                        google: WireGoogleExtra {
                            thought_signature: signature.clone(),
                        },
                    }
                }),
            }),
            AssistantContent::Text(_) | AssistantContent::Thinking(_) => None,
        })
        .collect();

    let content = (!text.is_empty()).then_some(WireContent::Text(text));
    if content.is_none() && tool_calls.is_empty() {
        return None;
    }
    let mut wire = WireAssistant {
        content,
        reasoning_content: None,
        reasoning: None,
        reasoning_text: None,
        reasoning_details: None,
        tool_calls,
    };
    if let Some(details) = reasoning {
        wire.reasoning_details = Some(details);
    } else if let Some(field) = thinking
        .first()
        .and_then(|first| first.thinking_signature.as_deref())
        .and_then(|signature| REASONING_FIELDS.iter().find(|field| **field == signature))
    {
        let joined = thinking
            .iter()
            .map(|block| block.thinking.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        match *field {
            "reasoning_content" => wire.reasoning_content = Some(joined),
            "reasoning" => wire.reasoning = Some(joined),
            _ => wire.reasoning_text = Some(joined),
        }
    }
    Some(WireMessage::Assistant(wire))
}
