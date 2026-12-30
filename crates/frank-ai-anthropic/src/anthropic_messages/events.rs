//! The anthropic-messages reply state machine: turns framed stream payloads into an
//! `AssistantMessage` and `AssistantMessageEvent`s.

use anyhow::{Context as _, Result, bail};
use frank_ai::retry::ProviderError;
use frank_types::{
    AssistantContent, AssistantMessage, AssistantMessageEvent, Call, JsonObject, Model, StopReason,
    TextContent, ThinkingContent, ToolCall, Usage, WebSource, classify_status,
};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::tool_names::from_wire;
use super::usage::{RawUsage, StopDetails, apply_usage, map_stop_reason};
use frank_ai::call;
use frank_ai::wire::parse_arguments;
use frank_types::now_ms;

const REDACTED_THINKING: &str = "[Reasoning redacted]";

pub(super) struct Reply<'m, 's> {
    model: &'m Model,
    /// The request's tool names, which a reply's tool_use names map back to.
    tools: Vec<String>,
    output: AssistantMessage,
    /// The wire's model id from `message_start`, kept even when it equals the request.
    wire_model: Option<String>,
    pub(super) call: Call,
    /// The last response's status was 401: the one error `stream` sends again with a fresh key.
    pub(super) unauthorized: bool,
    sink: &'s mut dyn FnMut(AssistantMessageEvent),
    open: Vec<OpenBlock>,
    /// Every content block as the wire sent it, kept in case the reply stops with `pause_turn`.
    raw: Vec<RawBlock>,
    phase: Phase,
    started: bool,
    /// The request asked for progress updates, so every thinking block with text is one.
    pub(super) notes: bool,
    /// The lane's open-request meter, set by `stream` from the ledger; `None` outside a lane.
    pub(super) inflight: Option<std::sync::Arc<frank_types::inflight::InflightMeter>>,
    /// The request's cache markers asked for the one-hour lifetime; set by `stream`.
    pub(super) asked_1h: bool,
}

struct OpenBlock {
    wire_index: u64,
    content_index: usize,
    partial_json: String,
}

struct RawBlock {
    wire_index: u64,
    block: Value,
    /// The `input` JSON so far, parsed into `block` only for a paused reply.
    partial_json: String,
}

impl RawBlock {
    /// Applies one stream delta to the block.
    fn apply(&mut self, delta: &BlockDelta) {
        let (key, text) = match delta {
            BlockDelta::TextDelta { text } => ("text", text),
            BlockDelta::ThinkingDelta { thinking } => ("thinking", thinking),
            BlockDelta::SignatureDelta { signature } => ("signature", signature),
            BlockDelta::InputJsonDelta { partial_json } => {
                self.partial_json.push_str(partial_json);
                return;
            }
            BlockDelta::CitationsDelta { citation } => {
                match &mut self.block["citations"] {
                    Value::Array(citations) => citations.push(citation.clone()),
                    other => *other = Value::Array(vec![citation.clone()]),
                }
                return;
            }
            BlockDelta::Other => return,
        };
        match &mut self.block[key] {
            Value::String(held) => held.push_str(text),
            other => *other = Value::String(text.clone()),
        }
    }

    /// The block to send back. An `input` that does not parse keeps what the block started with, so it
    /// never fails the stream.
    fn finish(mut self) -> Value {
        if let Ok(input) = serde_json::from_str(&self.partial_json) {
            self.block["input"] = input;
        }
        self.block
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Waiting,
    Streaming,
    Stopped,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
    MessageStart {
        message: MessageStart,
    },
    ContentBlockStart {
        index: u64,
        content_block: Value,
    },
    ContentBlockDelta {
        index: u64,
        delta: BlockDelta,
    },
    ContentBlockStop {
        index: u64,
    },
    MessageDelta {
        delta: MessageDelta,
        usage: Option<RawUsage>,
    },
    MessageStop,
    Error {
        error: ApiError,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct ApiError {
    #[serde(rename = "type")]
    kind: String,
    message: String,
}

/// The error an in-stream `error` frame carries. Its type names the HTTP status the same failure gets,
/// so the frame is classified by that status.
fn stream_error(model: &Model, error: ApiError) -> anyhow::Error {
    let detail = format!("{}: {}", error.kind, error.message);
    ProviderError {
        code: classify_status(status_of(&error.kind).unwrap_or(0), &detail),
        message: format!("model '{}' stream failed ({detail})", model.id),
        retry_after: None,
        no_retry: false,
    }
    .into()
}

/// The HTTP status Anthropic answers each error type with. An unknown type is `None`.
fn status_of(kind: &str) -> Option<u16> {
    match kind {
        "invalid_request_error" => Some(400),
        "authentication_error" => Some(401),
        "permission_error" => Some(403),
        "not_found_error" => Some(404),
        "request_too_large" => Some(413),
        "rate_limit_error" => Some(429),
        "api_error" => Some(500),
        "overloaded_error" => Some(529),
        _ => None,
    }
}

/// The sources in a `web_search_tool_result` block: each `web_search_result` entry that carries a URL.
fn web_sources(content: &Value) -> Vec<WebSource> {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["type"] == "web_search_result")
        .filter_map(|entry| {
            let url = entry["url"].as_str()?;
            Some(WebSource {
                title: entry["title"].as_str().unwrap_or_default().to_owned(),
                url: url.to_owned(),
            })
        })
        .collect()
}

#[derive(Deserialize)]
struct MessageStart {
    id: Option<String>,
    model: Option<String>,
    usage: Option<RawUsage>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BlockStart {
    Text {
        #[serde(default)]
        text: String,
    },
    Thinking {
        #[serde(default)]
        thinking: String,
        signature: Option<String>,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
    },
    /// Its `content` is read from the raw block: an error reply carries an object there, and a typed
    /// list would fail the whole event.
    WebSearchToolResult,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BlockDelta {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    SignatureDelta {
        signature: String,
    },
    CitationsDelta {
        citation: Value,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct MessageDelta {
    stop_reason: Option<String>,
    stop_details: Option<StopDetails>,
}

impl<'m, 's> Reply<'m, 's> {
    pub(super) fn new(
        model: &'m Model,
        tools: Vec<String>,
        call: Call,
        sink: &'s mut dyn FnMut(AssistantMessageEvent),
    ) -> Self {
        Self {
            model,
            tools,
            call,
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
            wire_model: None,
            sink,
            open: Vec::new(),
            raw: Vec::new(),
            phase: Phase::Waiting,
            started: false,
            unauthorized: false,
            notes: false,
            inflight: None,
            asked_1h: false,
        }
    }

    pub(super) fn request_sent(&mut self) {
        self.call.timing.request_start_ms = Some(now_ms());
    }

    pub(super) fn status(&mut self, status: u16, rate_limit: Option<String>) {
        self.call.http_status = Some(status);
        self.call.rate_limit = rate_limit;
    }

    pub(super) fn start(&mut self) {
        self.emit(AssistantMessageEvent::Start {
            partial: self.output.clone(),
        });
    }

    pub(super) fn apply(&mut self, payload: &str) -> Result<()> {
        let event: Event = serde_json::from_str(payload)
            .with_context(|| format!("parsing Anthropic stream event: {payload}"))?;
        match event {
            Event::MessageStart { message } => self.message_start(message),
            Event::ContentBlockStart {
                index,
                content_block,
            } => self
                .block_start(index, content_block)
                .with_context(|| format!("parsing Anthropic stream event: {payload}"))?,
            Event::ContentBlockDelta { index, delta } => self.block_delta(index, delta),
            Event::ContentBlockStop { index } => self.block_stop(index),
            Event::MessageDelta { delta, usage } => self.message_delta(delta, usage)?,
            Event::MessageStop => self.phase = Phase::Stopped,
            Event::Error { error } => {
                // The stream's 200 gives way to the status the frame names; an unknown type keeps it.
                if let Some(status) = status_of(&error.kind) {
                    self.call.http_status = Some(status);
                }
                return Err(stream_error(self.model, error));
            }
            Event::Other => {}
        }
        Ok(())
    }

    pub(super) fn end(&self) -> Result<()> {
        if self.phase == Phase::Streaming {
            let ended = frank_types::FailureCode::STREAM_ENDED_BEFORE;
            bail!("Anthropic {ended} message_stop");
        }
        if self.output.stop_reason == StopReason::Pending {
            let ended = frank_types::FailureCode::STREAM_ENDED_WITHOUT_STOP_REASON;
            bail!("Anthropic {ended}");
        }
        Ok(())
    }

    pub(super) fn finish(
        mut self,
        outcome: Result<()>,
        cancel: &CancellationToken,
    ) -> (AssistantMessage, Call) {
        self.call.timing.done_ms = Some(now_ms());
        match outcome {
            Ok(()) => {
                let status = self
                    .call
                    .http_status
                    .expect("a reply starts only after its status is recorded");
                call::replied(&mut self.call, self.model, &self.output, status);
                // `replied` copies `response_model`, which drops a wire id equal to the request.
                self.call.model_served = self.model_served();
                let reason = self.output.stop_reason;
                self.emit(AssistantMessageEvent::Done {
                    reason,
                    message: self.output.clone(),
                });
            }
            Err(error) => {
                let aborted = cancel.is_cancelled();
                let reason = if aborted {
                    StopReason::Aborted
                } else {
                    StopReason::Error
                };
                call::failed(&mut self.call, aborted, &error);
                self.call.stop_reason = Some(reason);
                self.record_usage();
                self.output.stop_reason = reason;
                self.output.error_message = Some(format!("{error:#}"));
                self.emit(AssistantMessageEvent::Error {
                    reason,
                    error: self.output.clone(),
                });
            }
        }
        (self.output, self.call)
    }

    fn emit(&mut self, event: AssistantMessageEvent) {
        self.started = true;
        (self.sink)(event);
    }

    pub(super) fn started(&self) -> bool {
        self.started
    }

    /// Whether the reply has a content block yet. Before one, a failure shows the user no reply text.
    pub(super) fn has_content(&self) -> bool {
        !self.output.content.is_empty()
    }

    /// The call record of a failure before the first content block: the failure, and the usage the
    /// stream reported before it failed.
    pub(super) fn failed_call(mut self, cancelled: bool, error: &anyhow::Error) -> Call {
        call::failed(&mut self.call, cancelled, error);
        self.record_usage();
        self.call
    }

    /// Copies the usage, cost and served model the reply holds so far onto its call record.
    fn record_usage(&mut self) {
        self.call.usage = self.output.usage.clone();
        self.call.cost = self.output.usage.cost.total();
        self.call.cost_source = call::cost_source(self.model, &self.output.usage);
        self.call.context.used = self.output.usage.total_tokens;
        self.call.model_served = self.model_served();
    }

    /// The model the provider named for this reply, from the wire when it sent one.
    fn model_served(&self) -> Option<String> {
        self.wire_model
            .clone()
            .or_else(|| self.output.response_model.clone())
    }

    fn message_start(&mut self, message: MessageStart) {
        self.output.response_id = message.id;
        let served = message.model;
        self.wire_model = served.clone();
        self.output.response_model = served.filter(|model| *model != self.model.id);
        if let Some(usage) = message.usage {
            apply_usage(
                &mut self.output.usage,
                &usage,
                &self.model.cost,
                self.asked_1h,
            );
        }
        self.phase = Phase::Streaming;
    }

    fn block_start(&mut self, index: u64, raw: Value) -> Result<()> {
        let block = BlockStart::deserialize(&raw)?;
        self.raw.push(RawBlock {
            wire_index: index,
            block: raw,
            partial_json: String::new(),
        });
        let content = match block {
            BlockStart::Text { text } => AssistantContent::Text(TextContent { text }),
            BlockStart::Thinking {
                thinking,
                signature,
            } => AssistantContent::Thinking(ThinkingContent {
                thinking,
                thinking_signature: signature.filter(|signature| !signature.is_empty()),
                redacted: None,
            }),
            BlockStart::RedactedThinking { data } => AssistantContent::Thinking(ThinkingContent {
                thinking: REDACTED_THINKING.to_owned(),
                thinking_signature: Some(data),
                redacted: Some(true),
            }),
            BlockStart::ToolUse { id, name } => AssistantContent::ToolCall(Box::new(ToolCall {
                id,
                name: from_wire(&self.model.wire_tool_names, &self.tools, &name),
                arguments_error: None,
                arguments: JsonObject::new(),
                thought_signature: None,
            })),
            BlockStart::WebSearchToolResult => {
                // A search result is not a content block: its sources go to the reply's list, not its content.
                if let Some(raw) = self.raw.last() {
                    self.output
                        .web_sources
                        .extend(web_sources(&raw.block["content"]));
                }
                return Ok(());
            }
            BlockStart::Other => return Ok(()),
        };
        self.output.content.push(content);
        let content_index = self.output.content.len() - 1;
        self.open.push(OpenBlock {
            wire_index: index,
            content_index,
            partial_json: String::new(),
        });
        let event = match &self.output.content[content_index] {
            AssistantContent::Text(_) => AssistantMessageEvent::TextStart { content_index },
            AssistantContent::Thinking(_) => AssistantMessageEvent::ThinkingStart { content_index },
            AssistantContent::ToolCall(call) => AssistantMessageEvent::ToolcallStart {
                content_index,
                name: call.name.clone(),
                id: (!call.id.is_empty()).then(|| call.id.clone()),
            },
        };
        self.emit(event);
        Ok(())
    }

    fn block_delta(&mut self, index: u64, delta: BlockDelta) {
        if let Some(raw) = self.raw.iter_mut().rfind(|raw| raw.wire_index == index) {
            raw.apply(&delta);
        }
        let Some(position) = self.open.iter().position(|block| block.wire_index == index) else {
            return;
        };
        let content_index = self.open[position].content_index;
        self.call.timing.first_output_ms.get_or_insert_with(now_ms);
        match delta {
            BlockDelta::TextDelta { text } => {
                let AssistantContent::Text(block) = &mut self.output.content[content_index] else {
                    return;
                };
                self.call.timing.first_token_ms.get_or_insert_with(now_ms);
                block.text.push_str(&text);
                self.emit(AssistantMessageEvent::TextDelta {
                    content_index,
                    delta: text,
                });
            }
            BlockDelta::ThinkingDelta { thinking } => {
                let AssistantContent::Thinking(block) = &mut self.output.content[content_index]
                else {
                    return;
                };
                block.thinking.push_str(&thinking);
                self.emit(AssistantMessageEvent::ThinkingDelta {
                    content_index,
                    delta: thinking,
                    note: self.notes,
                });
            }
            BlockDelta::InputJsonDelta { partial_json } => {
                if !matches!(
                    self.output.content[content_index],
                    AssistantContent::ToolCall(_)
                ) {
                    return;
                }
                self.open[position].partial_json.push_str(&partial_json);
                self.emit(AssistantMessageEvent::ToolcallDelta {
                    content_index,
                    delta: partial_json,
                });
            }
            BlockDelta::SignatureDelta { signature } => {
                let AssistantContent::Thinking(block) = &mut self.output.content[content_index]
                else {
                    return;
                };
                block
                    .thinking_signature
                    .get_or_insert_with(String::new)
                    .push_str(&signature);
            }
            // Citations are kept only on the raw block.
            BlockDelta::CitationsDelta { .. } | BlockDelta::Other => {}
        }
    }

    fn block_stop(&mut self, index: u64) {
        let Some(position) = self.open.iter().position(|block| block.wire_index == index) else {
            return;
        };
        let OpenBlock {
            content_index,
            partial_json,
            ..
        } = self.open.remove(position);
        if let AssistantContent::ToolCall(call) = &self.output.content[content_index]
            && call.name.is_empty()
        {
            // A call the stream never named cannot run, so it is not kept.
            self.output.content.remove(content_index);
            for block in &mut self.open {
                if block.content_index > content_index {
                    block.content_index -= 1;
                }
            }
            return;
        }
        if let AssistantContent::ToolCall(call) = &mut self.output.content[content_index] {
            let (arguments, arguments_error) = parse_arguments(&call.name, &partial_json);
            call.arguments = arguments;
            call.arguments_error = arguments_error;
        }
        let event = match &self.output.content[content_index] {
            AssistantContent::Text(block) => AssistantMessageEvent::TextEnd {
                content_index,
                content: block.text.clone(),
            },
            AssistantContent::Thinking(block) => AssistantMessageEvent::ThinkingEnd {
                content_index,
                content: block.thinking.clone(),
            },
            AssistantContent::ToolCall(call) => AssistantMessageEvent::ToolcallEnd {
                content_index,
                tool_call: (**call).clone(),
            },
        };
        self.emit(event);
    }

    fn message_delta(&mut self, delta: MessageDelta, usage: Option<RawUsage>) -> Result<()> {
        if let Some(usage) = usage {
            apply_usage(
                &mut self.output.usage,
                &usage,
                &self.model.cost,
                self.asked_1h,
            );
        }
        if let Some(reason) = delta.stop_reason {
            let (stop_reason, detail) = map_stop_reason(&reason, delta.stop_details.as_ref())?;
            self.output.stop_reason = stop_reason;
            if stop_reason == StopReason::Pause {
                self.output.paused_blocks = std::mem::take(&mut self.raw)
                    .into_iter()
                    .map(RawBlock::finish)
                    .collect();
            }
            if let Some(detail) = detail {
                self.output.error_message =
                    Some(frank_types::refusal_line(&self.model.id, &detail));
            }
        }
        Ok(())
    }
}

