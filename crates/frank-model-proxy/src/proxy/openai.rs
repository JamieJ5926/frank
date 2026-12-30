use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use frank_ai::catalog::ModelRow;
use frank_ai::openai_completions::PROXY_REASONING_FORMAT;
use frank_types::{
    AssistantContent, AssistantMessage, AssistantMessageEvent, Context, ImageContent, JsonObject,
    Message, StopReason, SystemMessage, TextContent, ThinkingContent, ThinkingLevel, Tool,
    ToolCall, ToolResultMessage, Usage, UserContent, UserMessage, UserMessageContent,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);
const DATA_URL_ONLY: &str = "only data: image URLs are supported";

pub(super) struct ChatRequest {
    model: Option<String>,
    turns: Vec<Turn>,
    stream: bool,
    token_cap: Option<u32>,
    reasoning: Option<ThinkingLevel>,
    include_usage: bool,
    tools: Option<Vec<Tool>>,
    conversation: Option<u64>,
}

enum Turn {
    System(String),
    User(UserMessageContent),
    Assistant(Reply),
    Tool {
        call_id: String,
        content: Vec<UserContent>,
    },
}

/// An assistant message as the client sent it back.
struct Reply {
    text: String,
    calls: Vec<ToolCall>,
    /// The thinking the client sent back in `reasoning_details`, in order.
    reasoning: Vec<Reasoning>,
    /// The plain `reasoning_content`. It is used only when no detail is.
    plain_reasoning: Option<String>,
}

/// One `reasoning_details` entry this proxy wrote, read back. A thinking entry stands for its
/// block; a `reasoning.effort` entry has none and carries the level the reply was made with.
struct Reasoning {
    block: Option<ThinkingContent>,
    effort: Option<ThinkingLevel>,
    provider: Option<String>,
    api: Option<String>,
    model: Option<String>,
    text_before: usize,
    calls_before: usize,
}

pub(super) fn parse(body: &[u8], session: Option<&str>) -> Result<ChatRequest, String> {
    let body: Body = serde_json::from_slice(body).map_err(|error| error.to_string())?;
    if body.n.is_some_and(|n| !is_one(&n)) {
        return Err("n must be 1".to_owned());
    }
    let mut turns = Vec::new();
    for message in body.messages {
        if let Some(turn) = turn_of(message)? {
            turns.push(turn);
        }
    }
    Ok(ChatRequest {
        model: body.model,
        turns,
        stream: body.stream,
        token_cap: body.max_completion_tokens.or(body.max_tokens),
        reasoning: body
            .reasoning_effort
            .as_ref()
            .and_then(Value::as_str)
            .and_then(reasoning_level),
        include_usage: body
            .stream_options
            .is_some_and(|options| options.include_usage),
        tools: tools_of(body.tools)?,
        conversation: super::conversation_key(
            session,
            body.prompt_cache_key.as_ref().and_then(Value::as_str),
        ),
    })
}

impl ChatRequest {
    pub(super) fn wants_stream(&self) -> bool {
        self.stream
    }

    pub(super) fn include_usage(&self) -> bool {
        self.include_usage
    }

    pub(super) fn conversation(&self) -> Option<u64> {
        self.conversation
    }

    /// The level the request asks for, or the proxy's default when it names none.
    pub(super) fn thinking_level(&self, default: ThinkingLevel) -> ThinkingLevel {
        self.reasoning.unwrap_or(default)
    }

    /// The level the request named with `reasoning_effort`, or `None` when it named none.
    pub(super) fn named_thinking_level(&self) -> Option<ThinkingLevel> {
        self.reasoning
    }

    pub(super) fn echoed_model(&self, fallback: &str) -> String {
        match &self.model {
            Some(model) => model.clone(),
            None => fallback.to_owned(),
        }
    }

    pub(super) fn context(&self, row: &ModelRow) -> Context {
        // A leading system message is the system prompt. The Anthropic builder splits it for
        // caching.
        let mut turns = self.turns.as_slice();
        let mut system_prompt = None;
        if let Some(Turn::System(text)) = turns.first() {
            system_prompt = Some(text.clone());
            turns = &turns[1..];
        }
        let mut names: HashMap<&str, &str> = HashMap::new();
        let mut messages = Vec::with_capacity(turns.len());
        for turn in turns {
            messages.push(match turn {
                Turn::System(text) => Message::System(SystemMessage {
                    content: text.clone(),
                    timestamp: 0,
                }),
                Turn::User(content) => Message::User(UserMessage {
                    content: content.clone(),
                    timestamp: 0,
                }),
                Turn::Assistant(reply) => {
                    for call in &reply.calls {
                        names.insert(call.id.as_str(), call.name.as_str());
                    }
                    Message::Assistant(assistant_message(reply, row))
                }
                Turn::Tool { call_id, content } => Message::ToolResult(ToolResultMessage {
                    tool_call_id: call_id.clone(),
                    tool_name: names
                        .get(call_id.as_str())
                        .map_or_else(String::new, |name| (*name).to_owned()),
                    content: content.clone(),
                    details: None,
                    is_error: false,
                    timestamp: 0,
                    duration_ms: None,
                }),
            });
        }
        let mut context = Context {
            system_prompt,
            messages,
            tools: self.tools.clone(),
            conversation_key: self.conversation,
            ..Default::default()
        };
        // The client sent back only the thinking it may replay, so every reply in the request is
        // bound.
        frank_ai::transform::bind_replies(&mut context);
        context
    }

    pub(super) fn max_tokens(&self) -> Option<u32> {
        self.token_cap
    }
}

pub(super) fn models_json(ids: &[String]) -> Vec<u8> {
    let data = ids
        .iter()
        .map(|id| ModelEntry {
            id,
            object: "model",
            created: 0,
            owned_by: "frank",
        })
        .collect();
    to_bytes(&ModelList {
        object: "list",
        data,
    })
}

pub(super) fn error_json(message: &str, kind: &str) -> Vec<u8> {
    to_bytes(&ErrorBody {
        error: ErrorObject { message, kind },
    })
}

pub(super) struct Sink {
    id: String,
    created: u64,
    model: String,
    /// Bytes of text and thinking already written, by content index.
    sent: Vec<usize>,
    /// Each tool call's stream state, by content index.
    calls: Vec<Option<CallState>>,
    /// Tool calls begun so far: the next call's position in `tool_calls`.
    begun: usize,
}

/// Where one tool call's stream stands on the wire.
struct CallState {
    ordinal: usize,
    header_sent: bool,
    /// Argument bytes written so far.
    sent: usize,
}

impl Sink {
    pub(super) fn open(model: &str) -> Self {
        let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            id: format!("chatcmpl-{n}"),
            created: frank_types::since_epoch(SystemTime::now()).map_or(0, |span| span.as_secs()),
            model: model.to_owned(),
            sent: Vec::new(),
            calls: Vec::new(),
            begun: 0,
        }
    }

    pub(super) fn event(&mut self, event: &AssistantMessageEvent) -> serde_json::Result<Vec<u8>> {
        Ok(match event {
            AssistantMessageEvent::TextDelta {
                content_index,
                delta,
                ..
            } => self.emit(*content_index, delta, false),
            AssistantMessageEvent::TextEnd {
                content_index,
                content,
                ..
            } => {
                // openai-completions and scripted send TextDelta then TextEnd of the whole block. A
                // TextEnd with no delta before it carries the whole text; the tail is the part not yet
                // written.
                let prior = self.sent_at(*content_index);
                self.emit(*content_index, content.get(prior..).unwrap_or(""), false)
            }
            AssistantMessageEvent::ThinkingDelta {
                content_index,
                delta,
                note,
            } => {
                // A progress note is not reasoning, so it never reaches reasoning_content.
                if *note {
                    Vec::new()
                } else {
                    self.emit(*content_index, delta, true)
                }
            }
            AssistantMessageEvent::ThinkingEnd {
                content_index,
                content,
            } => {
                let prior = self.sent_at(*content_index);
                self.emit(*content_index, content.get(prior..).unwrap_or(""), true)
            }
            AssistantMessageEvent::ToolcallStart {
                content_index,
                name,
                id,
            } => self.start_call(*content_index, name, id.as_deref()),
            AssistantMessageEvent::ToolcallDelta {
                content_index,
                delta,
            } => self.call_delta(*content_index, delta),
            AssistantMessageEvent::ToolcallEnd {
                content_index,
                tool_call,
            } => self.call_end(*content_index, tool_call)?,
            AssistantMessageEvent::Start { .. }
            | AssistantMessageEvent::TextStart { .. }
            | AssistantMessageEvent::ThinkingStart { .. }
            | AssistantMessageEvent::Done { .. }
            | AssistantMessageEvent::Error { .. } => Vec::new(),
        })
    }

    /// Ends the stream: the reply's reasoning details, the finish chunk, the usage when asked,
    /// then [DONE].
    pub(super) fn finish(
        &mut self,
        reply: &AssistantMessage,
        effort: Option<ThinkingLevel>,
        reason: &str,
        include_usage: bool,
    ) -> Vec<u8> {
        let mut bytes = Vec::new();
        let details = reasoning_details(reply, effort);
        if !details.is_empty() {
            bytes.extend(self.chunk(
                Delta {
                    reasoning_details: Some(details.as_slice()),
                    ..Delta::default()
                },
                None,
            ));
        }
        bytes.extend(self.chunk(Delta::default(), Some(wire_reason(reason))));
        if include_usage {
            bytes.extend(self.frame_of(&[], Some(usage_of(&reply.usage))));
        }
        bytes.extend_from_slice(b"data: [DONE]\n\n");
        bytes
    }

    pub(super) fn json_body(
        &self,
        reply: &AssistantMessage,
        effort: Option<ThinkingLevel>,
        reason: &str,
    ) -> serde_json::Result<Vec<u8>> {
        let text = reply_text(&reply.content);
        let reasoning = reply_reasoning(&reply.content);
        let calls = tool_calls_of(&reply.content)?;
        let details = reasoning_details(reply, effort);
        Ok(to_bytes(&Completion {
            id: &self.id,
            object: "chat.completion",
            created: self.created,
            model: &self.model,
            choices: [CompletionChoice {
                index: 0,
                message: CompletionMessage {
                    role: "assistant",
                    // Null when the reply is tool calls alone, as the OpenAI wire sends it.
                    content: (!text.is_empty() || calls.is_empty()).then_some(text.as_str()),
                    reasoning_content: reasoning.as_deref(),
                    reasoning_details: (!details.is_empty()).then_some(details.as_slice()),
                    tool_calls: (!calls.is_empty()).then_some(calls.as_slice()),
                },
                finish_reason: wire_reason(reason),
            }],
            usage: usage_of(&reply.usage),
        }))
    }

    /// Writes a text or thinking delta. `reasoning` picks `reasoning_content` over `content`.
    fn emit(&mut self, index: usize, text: &str, reasoning: bool) -> Vec<u8> {
        if text.is_empty() {
            return Vec::new();
        }
        let prior = self.sent_at(index);
        self.note(index, prior + text.len());
        let delta = if reasoning {
            Delta {
                reasoning_content: Some(text),
                ..Delta::default()
            }
        } else {
            Delta {
                content: Some(text),
                ..Delta::default()
            }
        };
        self.chunk(delta, None)
    }

    /// A tool call's header goes out when the provider has its id and name. Without them it waits
    /// for the end of the call.
    fn start_call(&mut self, index: usize, name: &str, id: Option<&str>) -> Vec<u8> {
        let state = self.call_state(index);
        let ordinal = state.ordinal;
        match id {
            Some(id) if !id.is_empty() && !name.is_empty() => {
                state.header_sent = true;
                self.call_chunk(ToolDelta {
                    index: ordinal,
                    id: Some(id),
                    kind: Some("function"),
                    function: FunctionDelta {
                        name: Some(name),
                        arguments: "",
                    },
                })
            }
            _ => Vec::new(),
        }
    }

    /// An argument fragment goes out only once the header has. Before that it is dropped and not
    /// counted, so `call_end` sends the whole arguments.
    fn call_delta(&mut self, index: usize, fragment: &str) -> Vec<u8> {
        let Some(state) = self.calls.get_mut(index).and_then(Option::as_mut) else {
            return Vec::new();
        };
        if !state.header_sent || fragment.is_empty() {
            return Vec::new();
        }
        state.sent += fragment.len();
        let ordinal = state.ordinal;
        self.call_chunk(ToolDelta {
            index: ordinal,
            id: None,
            kind: None,
            function: FunctionDelta {
                name: None,
                arguments: fragment,
            },
        })
    }

    /// Sends the header if it has not gone out, and the whole arguments when no argument byte has.
    fn call_end(&mut self, index: usize, call: &ToolCall) -> serde_json::Result<Vec<u8>> {
        let state = self.call_state(index);
        let ordinal = state.ordinal;
        let header = !state.header_sent;
        let arguments = (state.sent == 0)
            .then(|| arguments_json(&call.arguments))
            .transpose()?;
        state.header_sent = true;
        let mut bytes = Vec::new();
        if header {
            bytes.extend(self.call_chunk(ToolDelta {
                index: ordinal,
                id: Some(&call.id),
                kind: Some("function"),
                function: FunctionDelta {
                    name: Some(&call.name),
                    arguments: "",
                },
            }));
        }
        if let Some(arguments) = &arguments {
            bytes.extend(self.call_chunk(ToolDelta {
                index: ordinal,
                id: None,
                kind: None,
                function: FunctionDelta {
                    name: None,
                    arguments,
                },
            }));
        }
        Ok(bytes)
    }

    /// The state of the call at `index`, begun now when it has none yet.
    fn call_state(&mut self, index: usize) -> &mut CallState {
        if index >= self.calls.len() {
            self.calls.resize_with(index + 1, || None);
        }
        let fresh = self.calls[index].is_none();
        let ordinal = self.begun;
        if fresh {
            self.begun += 1;
        }
        self.calls[index].get_or_insert(CallState {
            ordinal,
            header_sent: false,
            sent: 0,
        })
    }

    fn sent_at(&self, index: usize) -> usize {
        self.sent.get(index).copied().unwrap_or(0)
    }

    fn note(&mut self, index: usize, bytes: usize) {
        if index >= self.sent.len() {
            self.sent.resize(index + 1, 0);
        }
        self.sent[index] = bytes;
    }

    fn call_chunk(&self, call: ToolDelta<'_>) -> Vec<u8> {
        self.chunk(
            Delta {
                tool_calls: Some([call]),
                ..Delta::default()
            },
            None,
        )
    }

    fn chunk(&self, delta: Delta<'_>, reason: Option<&str>) -> Vec<u8> {
        self.frame_of(
            &[Choice {
                index: 0,
                delta,
                finish_reason: reason,
            }],
            None,
        )
    }

    fn frame_of(&self, choices: &[Choice<'_>], usage: Option<UsageOut>) -> Vec<u8> {
        frame(&to_bytes(&Chunk {
            id: &self.id,
            object: "chat.completion.chunk",
            created: self.created,
            model: &self.model,
            choices,
            usage,
        }))
    }
}

fn turn_of(message: WireMessage) -> Result<Option<Turn>, String> {
    match message.role.as_str() {
        "tool" => Ok(Some(Turn::Tool {
            call_id: message.tool_call_id.unwrap_or_default(),
            content: content_blocks(message.content)?,
        })),
        "system" | "developer" => Ok(present(text_of(message.content)).map(Turn::System)),
        "user" => Ok(user_content(message.content)?.map(Turn::User)),
        "assistant" => assistant_turn(message),
        role => Err(format!("unknown role {role}")),
    }
}

fn user_content(content: Option<Content>) -> Result<Option<UserMessageContent>, String> {
    Ok(match content {
        None => None,
        Some(Content::Text(text)) => present(text).map(UserMessageContent::Text),
        Some(Content::Parts(parts)) => Some(blocks_of(parts)?)
            .filter(|blocks| !blocks.is_empty())
            .map(UserMessageContent::Blocks),
    })
}

/// A tool result's content: its text and images, in order.
fn content_blocks(content: Option<Content>) -> Result<Vec<UserContent>, String> {
    match content {
        None => Ok(Vec::new()),
        Some(Content::Text(text)) if text.is_empty() => Ok(Vec::new()),
        Some(Content::Text(text)) => Ok(vec![UserContent::Text(TextContent { text })]),
        Some(Content::Parts(parts)) => blocks_of(parts),
    }
}

fn blocks_of(parts: Vec<Part>) -> Result<Vec<UserContent>, String> {
    let mut blocks = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            Part::Typed { kind, text, .. } if kind == "text" => {
                if let Some(text) = text.filter(|text| !text.is_empty()) {
                    blocks.push(UserContent::Text(TextContent { text }));
                }
            }
            Part::Typed {
                kind,
                image_url: Some(image),
                ..
            } if kind == "image_url" => blocks.push(UserContent::Image(image_of(&image.url)?)),
            Part::Other(Value::String(text)) if !text.is_empty() => {
                blocks.push(UserContent::Text(TextContent { text }));
            }
            Part::Typed { .. } | Part::Other(_) => {}
        }
    }
    Ok(blocks)
}

/// The base64 image a `data:` URL carries. Any other URL is refused.
fn image_of(url: &str) -> Result<ImageContent, String> {
    let (head, data) = url
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(','))
        .ok_or_else(|| DATA_URL_ONLY.to_owned())?;
    let mime_type = head
        .strip_suffix(";base64")
        .ok_or_else(|| DATA_URL_ONLY.to_owned())?;
    Ok(ImageContent {
        data: data.to_owned(),
        mime_type: mime_type.to_owned(),
    })
}

fn assistant_turn(message: WireMessage) -> Result<Option<Turn>, String> {
    let text = text_of(message.content);
    let calls: Vec<ToolCall> = message
        .tool_calls
        .unwrap_or_default()
        .into_iter()
        .map(call_of)
        .collect();
    let reasoning = match message.reasoning_details {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut reasoning = Vec::new();
            for item in &items {
                reasoning.extend(reasoning_of(item)?);
            }
            reasoning
        }
        Some(_) => return Err("reasoning_details must be an array".to_owned()),
    };
    let plain_reasoning = message.reasoning_content.filter(|text| !text.is_empty());
    let has_thinking = reasoning.iter().any(|detail| detail.block.is_some());
    if text.is_empty() && calls.is_empty() && !has_thinking {
        return Ok(None);
    }
    Ok(Some(Turn::Assistant(Reply {
        text,
        calls,
        reasoning,
        plain_reasoning,
    })))
}

fn call_of(call: WireToolCall) -> ToolCall {
    let (arguments, arguments_error) =
        frank_ai::wire::parse_arguments(&call.function.name, &call.function.arguments);
    ToolCall {
        id: call.id,
        name: call.function.name,
        arguments,
        arguments_error,
        thought_signature: None,
    }
}

/// The entry a `reasoning_details` item this proxy wrote stands for. Another format is not ours
/// and gives `None`.
fn reasoning_of(value: &Value) -> Result<Option<Reasoning>, String> {
    if value.get("format").and_then(Value::as_str) != Some(PROXY_REASONING_FORMAT) {
        return Ok(None);
    }
    let detail = Detail::deserialize(value)
        .map_err(|error| format!("reasoning_details entry is malformed: {error}"))?;
    let (block, effort) = match detail.kind.as_str() {
        "reasoning.text" => (
            Some(ThinkingContent {
                thinking: detail.text.unwrap_or_default(),
                thinking_signature: detail.signature,
                redacted: None,
            }),
            None,
        ),
        "reasoning.encrypted" => (
            Some(ThinkingContent {
                thinking: String::new(),
                thinking_signature: Some(detail.data.unwrap_or_default()),
                redacted: Some(true),
            }),
            None,
        ),
        "reasoning.effort" => (
            None,
            detail
                .effort
                .as_ref()
                .and_then(Value::as_str)
                .and_then(ThinkingLevel::from_name),
        ),
        kind => return Err(format!("reasoning_details type {kind:?} is not supported")),
    };
    Ok(Some(Reasoning {
        block,
        effort,
        provider: detail.provider,
        api: detail.api,
        model: detail.model,
        text_before: detail.text_before,
        calls_before: detail.calls_before,
    }))
}

/// The assistant message a reply came from. Its content is the text and calls cut at each thinking
/// block's offsets, so the thinking sits where the model put it.
fn assistant_message(reply: &Reply, row: &ModelRow) -> AssistantMessage {
    let mut content = Vec::new();
    let has_thinking = reply.reasoning.iter().any(|detail| detail.block.is_some());
    if !has_thinking
        && let Some(text) = &reply.plain_reasoning
        && row.model.api == "openai-completions"
    {
        content.push(AssistantContent::Thinking(ThinkingContent {
            thinking: text.clone(),
            thinking_signature: Some("reasoning_content".to_owned()),
            redacted: None,
        }));
    }
    let mut cut = 0;
    let mut calls_cut = 0;
    for detail in &reply.reasoning {
        let Some(block) = &detail.block else {
            continue;
        };
        // An offset that is past the end or splits a character takes the rest of the text.
        let end = if reply.text.is_char_boundary(detail.text_before) {
            detail.text_before
        } else {
            reply.text.len()
        };
        if end > cut {
            content.push(text_block(&reply.text[cut..end]));
            cut = end;
        }
        let upto = detail.calls_before.min(reply.calls.len());
        if upto > calls_cut {
            content.extend(
                reply.calls[calls_cut..upto]
                    .iter()
                    .cloned()
                    .map(Box::new)
                    .map(AssistantContent::ToolCall),
            );
            calls_cut = upto;
        }
        content.push(AssistantContent::Thinking(block.clone()));
    }
    if cut < reply.text.len() {
        content.push(text_block(&reply.text[cut..]));
    }
    content.extend(
        reply.calls[calls_cut..]
            .iter()
            .cloned()
            .map(Box::new)
            .map(AssistantContent::ToolCall),
    );
    // The first used detail names the upstream that made the thinking, so frank-ai drops it when
    // the row now points at another model.
    let (provider, api, model) = match reply.reasoning.first() {
        Some(detail) => (
            detail
                .provider
                .clone()
                .unwrap_or_else(|| row.model.provider.clone()),
            detail.api.clone().unwrap_or_else(|| row.model.api.clone()),
            detail.model.clone().unwrap_or_else(|| row.model.id.clone()),
        ),
        None => (
            row.model.provider.clone(),
            row.model.api.clone(),
            row.model.id.clone(),
        ),
    };
    AssistantMessage {
        content,
        api,
        provider,
        model,
        response_model: None,
        response_id: None,
        usage: Usage::default(),
        stop_reason: if reply.calls.is_empty() {
            StopReason::Stop
        } else {
            StopReason::ToolUse
        },
        error_message: None,
        timestamp: 0,
        duration_ms: None,
        thinking_level: reply
            .reasoning
            .iter()
            .find_map(|detail| detail.effort)
            .map(|level| level.name().to_owned()),
        web_sources: Vec::new(),
        paused_blocks: Vec::new(),
        replay_key: None,
    }
}

fn text_block(text: &str) -> AssistantContent {
    AssistantContent::Text(TextContent {
        text: text.to_owned(),
    })
}

fn tools_of(tools: Option<Vec<WireTool>>) -> Result<Option<Vec<Tool>>, String> {
    let Some(tools) = tools else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(tools.len());
    for tool in tools {
        if tool.kind != "function" {
            return Err(format!(
                "tool type {:?} is not supported; only function tools are",
                tool.kind
            ));
        }
        let Some(function) = tool.function else {
            return Err("a function tool needs a function object".to_owned());
        };
        out.push(Tool {
            name: function.name,
            description: function.description.unwrap_or_default(),
            parameters: function
                .parameters
                .unwrap_or_else(|| Value::Object(Map::new())),
        });
    }
    Ok((!out.is_empty()).then_some(out))
}

/// The level a `reasoning_effort` names. `none` is off.
fn reasoning_level(name: &str) -> Option<ThinkingLevel> {
    if name == "none" {
        Some(ThinkingLevel::Off)
    } else {
        ThinkingLevel::from_name(name)
    }
}

fn present(text: String) -> Option<String> {
    if text.is_empty() { None } else { Some(text) }
}

/// The text of a message: its text parts, joined with nothing. Images are not text.
fn text_of(content: Option<Content>) -> String {
    match content {
        None => String::new(),
        Some(Content::Text(text)) => text,
        Some(Content::Parts(parts)) => parts.into_iter().filter_map(text_part).collect(),
    }
}

fn text_part(part: Part) -> Option<String> {
    match part {
        Part::Typed { kind, text, .. } if kind == "text" => text.filter(|piece| !piece.is_empty()),
        Part::Other(Value::String(text)) if !text.is_empty() => Some(text),
        Part::Typed { .. } | Part::Other(_) => None,
    }
}

/// The text blocks of a reply, joined with nothing, as the client's `content` carries them.
fn reply_text(content: &[AssistantContent]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

/// The thinking text of a reply, for `reasoning_content`. Redacted thinking has no text.
fn reply_reasoning(content: &[AssistantContent]) -> Option<String> {
    let text: String = content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Thinking(thinking) if thinking.redacted != Some(true) => {
                Some(thinking.thinking.as_str())
            }
            _ => None,
        })
        .collect();
    (!text.is_empty()).then_some(text)
}

fn tool_calls_of(content: &[AssistantContent]) -> serde_json::Result<Vec<ToolCallOut<'_>>> {
    content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::ToolCall(call) => Some(call),
            _ => None,
        })
        .map(|call| {
            Ok(ToolCallOut {
                id: &call.id,
                kind: "function",
                function: FunctionOut {
                    name: &call.name,
                    arguments: arguments_json(&call.arguments)?,
                },
            })
        })
        .collect()
}

/// One `reasoning_details` entry per thinking block of the reply, in order. `text_before` and
/// `calls_before` count what precedes the block, so a later request can rebuild the order. When
/// the request named an effort, a last `reasoning.effort` entry records it, with the same level
/// name the agent stamps on a direct chat's reply.
fn reasoning_details(
    reply: &AssistantMessage,
    effort: Option<ThinkingLevel>,
) -> Vec<ReasoningDetail<'_>> {
    let mut details = Vec::new();
    let mut text_before = 0;
    let mut calls_before = 0;
    for block in &reply.content {
        match block {
            AssistantContent::Text(text) => text_before += text.text.len(),
            AssistantContent::ToolCall(_) => calls_before += 1,
            AssistantContent::Thinking(thinking) => {
                let redacted = thinking.redacted == Some(true);
                details.push(ReasoningDetail {
                    kind: if redacted {
                        "reasoning.encrypted"
                    } else {
                        "reasoning.text"
                    },
                    format: PROXY_REASONING_FORMAT,
                    provider: &reply.provider,
                    api: &reply.api,
                    model: &reply.model,
                    text: (!redacted).then_some(thinking.thinking.as_str()),
                    signature: if redacted {
                        None
                    } else {
                        thinking.thinking_signature.as_deref()
                    },
                    data: redacted.then(|| thinking.thinking_signature.as_deref().unwrap_or("")),
                    effort: None,
                    text_before,
                    calls_before,
                });
            }
        }
    }
    if let Some(effort) = effort {
        details.push(ReasoningDetail {
            kind: "reasoning.effort",
            format: PROXY_REASONING_FORMAT,
            provider: &reply.provider,
            api: &reply.api,
            model: &reply.model,
            text: None,
            signature: None,
            data: None,
            effort: Some(effort.name()),
            text_before,
            calls_before,
        });
    }
    details
}

/// The arguments as the JSON text the wire carries.
fn arguments_json(arguments: &JsonObject) -> serde_json::Result<String> {
    serde_json::to_string(arguments)
}

fn usage_of(usage: &Usage) -> UsageOut {
    // The inverse of `usage_from`: the prompt holds the cache reads and writes, and the output
    // already includes the reasoning tokens.
    let cache_read = usage.cache_read.unwrap_or(0);
    let cache_write = usage.cache_write.unwrap_or(0);
    let prompt = usage.input.unwrap_or(0) + cache_read + cache_write;
    let completion = usage.output.unwrap_or(0);
    UsageOut {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: prompt + completion,
        prompt_tokens_details: PromptDetails {
            cached_tokens: cache_read,
            cache_write_tokens: cache_write,
        },
        completion_tokens_details: CompletionDetails {
            reasoning_tokens: usage.reasoning.unwrap_or(0),
        },
    }
}

fn is_one(value: &Value) -> bool {
    value.as_u64() == Some(1) || value.as_f64() == Some(1.0)
}

/// Wire `finish_reason`. `tool_calls` ends a reply that made calls. A provider policy stop stays
/// `content_filter` (OpenAI) or arrives as `refusal` (Anthropic); frank-ai maps
/// `content_filter` to `StopReason::Refusal`.
/// The mapping keeps `length` and `tool_calls`; a content-filter signal maps to `content_filter`.
fn wire_reason(reason: &str) -> &'static str {
    match reason {
        "length" | "Length" => "length",
        "tool_calls" | "function_call" | "toolUse" | "ToolUse" => "tool_calls",
        "content_filter" | "contentFilter" | "sensitive" | "refusal" => "content_filter",
        _ => "stop",
    }
}

fn frame(json: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(json.len() + 8);
    out.extend_from_slice(b"data: ");
    out.extend_from_slice(json);
    out.extend_from_slice(b"\n\n");
    out
}

fn to_bytes(value: &impl Serialize) -> Vec<u8> {
    serde_json::to_vec(value).expect("openai wire value serializes")
}

#[derive(Deserialize)]
struct Body {
    #[serde(default)]
    model: Option<String>,
    messages: Vec<WireMessage>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    n: Option<Value>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(default)]
    max_completion_tokens: Option<u32>,
    #[serde(default)]
    tools: Option<Vec<WireTool>>,
    #[serde(default)]
    reasoning_effort: Option<Value>,
    #[serde(default)]
    stream_options: Option<WireStreamOptions>,
    #[serde(default)]
    prompt_cache_key: Option<Value>,
}

#[derive(Deserialize)]
struct WireStreamOptions {
    #[serde(default)]
    include_usage: bool,
}

#[derive(Deserialize)]
struct WireMessage {
    role: String,
    #[serde(default)]
    content: Option<Content>,
    #[serde(default)]
    tool_calls: Option<Vec<WireToolCall>>,
    #[serde(default)]
    tool_call_id: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    reasoning_details: Option<Value>,
}

#[derive(Deserialize)]
struct WireToolCall {
    #[serde(default)]
    id: String,
    function: WireCall,
}

#[derive(Deserialize)]
struct WireCall {
    name: String,
    #[serde(default)]
    arguments: String,
}

#[derive(Deserialize)]
struct WireTool {
    #[serde(rename = "type")]
    kind: String,
    function: Option<WireFunction>,
}

#[derive(Deserialize)]
struct WireFunction {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Parts(Vec<Part>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Part {
    Typed {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        image_url: Option<ImageUrl>,
    },
    Other(Value),
}

#[derive(Deserialize)]
struct ImageUrl {
    url: String,
}

/// One `reasoning_details` entry as this proxy reads it back.
#[derive(Deserialize)]
struct Detail {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    api: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    signature: Option<String>,
    #[serde(default)]
    data: Option<String>,
    #[serde(default)]
    effort: Option<Value>,
    #[serde(default)]
    text_before: usize,
    #[serde(default)]
    calls_before: usize,
}

#[derive(Serialize)]
struct Chunk<'a> {
    id: &'a str,
    object: &'a str,
    created: u64,
    model: &'a str,
    choices: &'a [Choice<'a>],
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<UsageOut>,
}

#[derive(Serialize)]
struct Choice<'a> {
    index: u32,
    delta: Delta<'a>,
    finish_reason: Option<&'a str>,
}

#[derive(Serialize, Default)]
struct Delta<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<[ToolDelta<'a>; 1]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_details: Option<&'a [ReasoningDetail<'a>]>,
}

/// A streamed tool call fragment. The header carries `id`, `type` and the name; later fragments
/// carry only `arguments`.
#[derive(Serialize)]
struct ToolDelta<'a> {
    index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    function: FunctionDelta<'a>,
}

#[derive(Serialize)]
struct FunctionDelta<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    arguments: &'a str,
}

#[derive(Serialize)]
struct ReasoningDetail<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    format: &'static str,
    provider: &'a str,
    api: &'a str,
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signature: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'a str>,
    text_before: usize,
    calls_before: usize,
}

#[derive(Serialize)]
struct ToolCallOut<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: FunctionOut<'a>,
}

#[derive(Serialize)]
struct FunctionOut<'a> {
    name: &'a str,
    arguments: String,
}

#[derive(Serialize)]
struct UsageOut {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    prompt_tokens_details: PromptDetails,
    completion_tokens_details: CompletionDetails,
}

#[derive(Serialize)]
struct PromptDetails {
    cached_tokens: u64,
    cache_write_tokens: u64,
}

#[derive(Serialize)]
struct CompletionDetails {
    reasoning_tokens: u64,
}

#[derive(Serialize)]
struct Completion<'a> {
    id: &'a str,
    object: &'a str,
    created: u64,
    model: &'a str,
    choices: [CompletionChoice<'a>; 1],
    usage: UsageOut,
}

#[derive(Serialize)]
struct CompletionChoice<'a> {
    index: u32,
    message: CompletionMessage<'a>,
    finish_reason: &'a str,
}

#[derive(Serialize)]
struct CompletionMessage<'a> {
    role: &'a str,
    content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_details: Option<&'a [ReasoningDetail<'a>]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<&'a [ToolCallOut<'a>]>,
}

#[derive(Serialize)]
struct ModelList<'a> {
    object: &'a str,
    data: Vec<ModelEntry<'a>>,
}

#[derive(Serialize)]
struct ModelEntry<'a> {
    id: &'a str,
    object: &'a str,
    created: u64,
    owned_by: &'a str,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    error: ErrorObject<'a>,
}

#[derive(Serialize)]
struct ErrorObject<'a> {
    message: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
}
