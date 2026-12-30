//! The openai-responses provider: one Responses API request, read as server-sent events.
//!
//! The skeleton copies `openai_completions`: one `Turn` carrying the reply under construction, the
//! one 401 retry, calls written through `call::begin` / `replied` / `failed`, and the same
//! status/error plumbing. What differs is the wire: `POST .../responses` with the transcript as
//! input items and instructions, and the Responses SSE event vocabulary. A function call arrives
//! whole in `response.output_item.done`, so its start, delta and end events fire there together,
//! with its arguments parsed at that point rather than streamed as partial JSON.

mod body;

use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use frank_types::{
    AssistantContent, AssistantMessage, AssistantMessageEvent, Call, Context, FailureCode, Ledger,
    Model, StopReason, TextContent, ThinkingContent, ThinkingLevel, ToolCall, Usage, now_ms,
    transient_code,
};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::accounts::{AccountCredential, AccountRow};
use crate::call;
use crate::catalog::ModelRow;
use crate::credentials::{api_key_for, fresh_for, invalidate_for};
use crate::endpoint;
use crate::idle::{IdleTimeout, bounded};
use crate::oauth::store::StoredLogin;
use crate::provider::{BoxFuture, Endpoint, Provider};
use crate::retry;
use crate::sse::SseParser;
use crate::stream::StreamOptions;
use crate::wire::{insert_header, parse_arguments};
use frank_types::inflight::InflightMeter;

use body::request_body;

/// Streams one reply and returns its final message. Each event goes to `on_event` as it happens:
/// `start`, the block events, then `done` or `error`.
///
/// The errors returned are a failing credential command or login refresh, and a failure before any
/// content: a transport failure, a non-2xx response, cancellation before the response arrives, or
/// a `response.failed` event before any content block. They are returned as `Err` so the agent loop
/// can classify them. Every later failure ends the reply instead: a `response.failed` event after
/// content, and cancellation once the stream has opened. Those emit an `error` event and return the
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
    let StreamOptions { cache, idle, stream_event_max_bytes, .. } = options;
    // An OAuth account names a login, so the key comes from the same fresh login the
    // `chatgpt-account-id` header does; any other account (or none) reads the plain key.
    let (key, login) = tokio::select! {
        _ = cancel.cancelled() => bail!("request aborted"),
        resolved = resolve_key(row, account) => resolved?,
    };
    let mut request_headers =
        headers_for(&row.model, &key, login.as_ref(), context.conversation_key)?;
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
    let mut outcome = turn.run(request_headers, context, level, cancel, cache).await;
    record_refusal(ledger, &mut turn, &outcome, cancel);
    if outcome.as_ref().is_err_and(|_| turn.unauthorized) {
        invalidate_for(row, account);
        let (key, login) = tokio::select! {
            _ = cancel.cancelled() => bail!("request aborted"),
            resolved = resolve_key(row, account) => resolved?,
        };
        request_headers = headers_for(&row.model, &key, login.as_ref(), context.conversation_key)?;
        turn.call = call::begin(
            &row.model,
            account,
            ledger.purpose,
            ledger.attempt + 1,
            context,
        );
        turn.call.billed = call::billed(row, account, call::subscription_login(row, account, &key))?;
        ledger.billed = turn.call.billed;
        outcome = turn.run(request_headers, context, level, cancel, cache).await;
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

/// The key and login one request runs under: a fresh login when the endpoint names an OAuth
/// account, else the plain key and no login.
async fn resolve_key(
    row: &ModelRow,
    account: Option<&AccountRow>,
) -> Result<(String, Option<StoredLogin>)> {
    match account {
        Some(account) if matches!(account.credential, AccountCredential::Oauth { .. }) => {
            let login = fresh_for(row, account).await?;
            Ok((login.access_token.clone(), Some(login)))
        }
        _ => Ok((api_key_for(row, account).await?, None)),
    }
}

/// One attempt's headers: the endpoint's, a login's ChatGPT account id, the Codex originator.
fn headers_for(
    model: &Model,
    key: &str,
    login: Option<&StoredLogin>,
    session: Option<u64>,
) -> Result<HeaderMap> {
    let mut headers = endpoint::headers(model, key, session)?;
    if let Some(login) = login {
        // The ChatGPT endpoint needs the account id header; a stored login without one (an
        // exchange with no parsable id_token) cannot be told apart from another account.
        match login.account_id.as_deref().filter(|id| !id.is_empty()) {
            Some(account_id) => insert_header(&mut headers, "chatgpt-account-id", account_id)?,
            // A typed credential refusal, not a plain failure: the route moves to the next
            // account when one is configured, and the message keeps the sign-in instruction.
            None => {
                return Err(retry::credential_error(anyhow::anyhow!(
                    "the stored login for '{}' carries no account id; run `frank login chatgpt` again so the sign-in carries an account id",
                    login.label
                )));
            }
        }
    }
    insert_header(&mut headers, "originator", "codex_cli_rs")?;
    Ok(headers)
}

/// The `openai-responses` provider. The registry builds one for that api name.
pub struct OpenAiResponses;

impl Provider for OpenAiResponses {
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

/// One open text or thinking block is `current`. A tool call arrives whole, so none stays open.
struct Turn<'m, 's> {
    model: &'m Model,
    idle: IdleTimeout,
    stream_event_max_bytes: usize,
    output: AssistantMessage,
    call: Call,
    sink: &'s mut dyn FnMut(AssistantMessageEvent),
    current: Option<usize>,
    started: bool,
    wire_model: Option<String>,
    inflight: Option<std::sync::Arc<InflightMeter>>,
    /// The terminal event (`response.completed` or `response.incomplete`) arrived.
    finished: bool,
    /// The last response's status was 401: the one error `stream` sends again with a fresh key.
    unauthorized: bool,
}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    /// The reasoning field the deltas came from, kept as the block's `thinking_signature`.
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
                response_model: None, response_id: None,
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
            started: false,
            unauthorized: false,
            wire_model: None,
            inflight,
            finished: false,
        }
    }

    async fn run(
        &mut self,
        mut headers: HeaderMap,
        context: &Context,
        level: ThinkingLevel,
        cancel: &CancellationToken, cache: crate::cache::CacheOptions,
    ) -> Result<()> {
        let inflight = self.inflight.clone();
        let model = self.model;
        let body = request_body(model, context, level, cache);
        if let Some(key) = &body.prompt_cache_key {
            headers.entry("session-id").or_insert(HeaderValue::from_str(key)?);
        }
        self.call.affinity_header_sent = Some(headers.contains_key("session-id")); let bytes = serde_json::to_vec(&body).context("serializing request body")?;
        let url = endpoint::url(model, "responses");
        self.call.timing.request_start_ms = Some(now_ms());
        if let Some(meter) = inflight.as_deref() {
            meter.begin(bytes.len() as u64);
        }
        // `.json()` set this only when the row's headers left it out; `.header()` would append a second one.
        headers
            .entry(CONTENT_TYPE)
            .or_insert(HeaderValue::from_static("application/json"));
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
                read = bounded(&wait, &model.id, retry::error_body(&mut response, self.stream_event_max_bytes)) => read,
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
                self.apply_event(&payload)?;
                // response.completed / response.incomplete is terminal: stop reading even if
                // the endpoint holds the body open without [DONE], or the next bounded read
                // times out and turns a completed reply into an error. The drain below then
                // returns the socket on its own short, cancel-aware budget.
                if self.finished {
                    done = true;
                    break;
                }
            }
            if done {
                break;
            }
        }
        self.call.timing.done_ms = Some(now_ms());
        // A body read to its end is what returns the socket to the client's pool, so drain it for
        // reuse. A server that leaves the chunked body open after the terminal event must not hold
        // the reply or ignore a cancel, so the drain is capped in total and the cancel wins. A read
        // error here costs only the socket's reuse: the reply is already complete.
        let drain = tokio::time::sleep(Duration::from_millis(u64::from(
            model.drain_idle_ms.unwrap_or(500),
        )));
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
        if !self.finished {
            bail!("{}", FailureCode::STREAM_ENDED_WITHOUT_TERMINAL_EVENT);
        }
        self.finish_blocks();
        Ok(())
    }

    fn apply_event(&mut self, payload: &str) -> Result<()> {
        let value: Value =
            serde_json::from_str(payload).context("parsing provider stream event")?;
        if let Some(response) = value.get("response") {
            if let Some(id) = response.get("id").and_then(Value::as_str)
                && self.output.response_id.is_none()
            {
                self.output.response_id = Some(id.to_owned());
            }
            if let Some(model_id) = response.get("model").and_then(Value::as_str) {
                if self.wire_model.is_none() {
                    self.wire_model = Some(model_id.to_owned());
                }
                if model_id != self.model.id && self.output.response_model.is_none() {
                    self.output.response_model = Some(model_id.to_owned());
                }
            }
        }
        match value.get("type").and_then(Value::as_str).unwrap_or_default() {
            "response.output_text.delta" => {
                if let Some(delta) = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|delta| !delta.is_empty())
                {
                    self.stream_block(Kind::Text, delta);
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|delta| !delta.is_empty())
                {
                    self.stream_block(Kind::Thinking("reasoning_summary_text"), delta);
                }
            }
            // Raw reasoning is never rendered: only the public `reasoning_summary_text`
            // deltas above become Thinking blocks. `reasoning_text` deltas are dropped.
            "response.reasoning_text.delta" => {}
            "response.output_item.done" => {
                if let Some(item) = value.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    self.tool_call_done(item);
                }
            }
            "response.completed" => {
                if let Some(response) = value.get("response") {
                    self.output.usage = usage_of(response, self.model);
                }
                self.output.stop_reason = if self
                    .output
                    .content
                    .iter()
                    .any(|block| matches!(block, AssistantContent::ToolCall(_)))
                {
                    StopReason::ToolUse
                } else {
                    StopReason::Stop
                };
                self.finished = true;
            }
            "response.incomplete" => {
                if let Some(response) = value.get("response") {
                    self.output.usage = usage_of(response, self.model);
                }
                self.output.stop_reason = StopReason::Length;
                self.finished = true;
            }
            "response.failed" => {
                let message = value
                    .get("response")
                    .and_then(|response| response.get("error"))
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .filter(|message| !message.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| "openai responses failed".to_owned());
                return Err(failed_event(message).into());
            }
            "error" => {
                let message = value
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|message| !message.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| "openai responses failed".to_owned());
                return Err(failed_event(message).into());
            }
            _ => {}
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

    /// A finished function call. The whole call arrives at once in `output_item.done`, so the
    /// start, the arguments delta and the end fire together, with the arguments parsed now.
    /// Malformed arguments keep the call with an empty object and an `arguments_error` the loop
    /// answers with, instead of failing the reply.
    fn tool_call_done(&mut self, item: &Value) {
        self.mark_first_output();
        self.finish_current();
        let id = item
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
        if name.is_empty() {
            return;
        }
        let name = name.to_owned();
        let raw_arguments = match item.get("arguments") {
            Some(Value::String(arguments)) => arguments.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        };
        let (arguments, arguments_error) = parse_arguments(&name, &raw_arguments);
        let content_index = self.push_block(AssistantContent::ToolCall(Box::new(ToolCall {
            id: id.clone(),
            name: name.clone(),
            arguments,
            arguments_error,
            thought_signature: None,
        })));
        self.emit(AssistantMessageEvent::ToolcallStart {
            content_index,
            name: name.clone(),
            id: (!id.is_empty()).then_some(id.clone()),
        });
        if !raw_arguments.is_empty() {
            self.emit(AssistantMessageEvent::ToolcallDelta {
                content_index,
                delta: raw_arguments,
            });
        }
        let tool_call = match &self.output.content[content_index] {
            AssistantContent::ToolCall(call) => (**call).clone(),
            _ => unreachable!("the block just pushed is a tool call"),
        };
        self.emit(AssistantMessageEvent::ToolcallEnd {
            content_index,
            tool_call,
        });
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

    /// Closes the open block at the end of the stream. Tool calls already ended at their `done`.
    fn finish_blocks(&mut self) {
        self.finish_current();
    }
    fn push_block(&mut self, block: AssistantContent) -> usize {
        self.output.content.push(block);
        self.output.content.len() - 1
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

/// The typed error a failed-response event ends the stream with. A failure before any content
/// block goes back to the caller as this error, never as tokens.
fn failed_event(message: String) -> retry::ProviderError {
    retry::ProviderError {
        code: transient_code(&message).unwrap_or(FailureCode::Server),
        message,
        retry_after: None,
        no_retry: false,
    }
}

/// Reads a completed or incomplete response's usage. `input` is `input_tokens` less the cached
/// count it reports, as openai-completions reads its prompt count; a count the wire omits stays
/// `None`, and cache write is zero because this wire reports none for a reply that billed none.
fn usage_of(response: &Value, model: &Model) -> Usage {
    let Some(usage) = response.get("usage") else {
        return Usage::default();
    };
    let get = |key: &str| usage.get(key).and_then(Value::as_u64);
    let cache_read = usage
        .get("input_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64);
    let input_tokens = get("input_tokens");
    let input = input_tokens.and_then(|input| input.checked_sub(cache_read.unwrap_or(0)));
    let output = get("output_tokens");
    let total_tokens = get("total_tokens").or_else(|| {
        input_tokens
            .zip(output)
            .and_then(|(input, output)| input.checked_add(output))
    });
    let counts = Usage {
        input,
        output,
        cache_read,
        cache_write: Some(0),
        reasoning: usage
            .get("output_tokens_details")
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(Value::as_u64),
        total_tokens,
        ..Usage::default()
    };
    Usage {
        cost: model.cost.cost_of(&counts),
        ..counts
    }
}
