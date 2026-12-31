//! Relay client: a provider that hands one model call to the key holder's daemon over a unix
//! socket and streams its reply back. The wire is JSON lines: one request line, then a reply per
//! event and one `done`, or one `refused` before any event.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, RwLock};
use std::time::Duration;

use anyhow::Result;
use frank_types::{
    AssistantContent, AssistantMessage, AssistantMessageEvent, Call, Context, FailureCode, Ledger,
    Model, Purpose, StopReason, TextContent, ThinkingContent, ThinkingLevel, now_ms,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;

use crate::cache::CacheRetention;
use crate::call;
use crate::idle::bounded;
use crate::provider::{BoxFuture, Endpoint, Provider};
use crate::retry::ProviderError;
use crate::stream::StreamOptions;

/// The provider every relayed row streams through.
#[derive(Clone, Copy)]
pub struct RelayProvider {
    connect_timeout_ms: u64,
}

impl RelayProvider {
    pub fn new(connect_timeout_ms: u64) -> Self {
        Self { connect_timeout_ms }
    }
}

/// The relay provider the stream path hands a relayed row's request to. The runtime builds it
/// from settings and publishes it with `install`; the stream path reads it per request.
static INSTALLED: RwLock<Option<RelayProvider>> = RwLock::new(None);

/// Publishes `provider` as the relay provider the stream path uses for a relayed row. The runtime
/// builds it with [`RelayProvider::new`] from the connect timeout setting and calls this where it
/// reads settings. A second call replaces the first, so a settings reload reaches the next request.
pub fn install(provider: RelayProvider) {
    *INSTALLED.write().unwrap_or_else(|e| e.into_inner()) = Some(provider);
}

/// The published relay provider, or `None` before the runtime installs one.
pub fn installed() -> Option<RelayProvider> {
    *INSTALLED.read().unwrap_or_else(|e| e.into_inner())
}

/// The account label that last answered each (session digest, model key), sent back so a restarted
/// key holder keeps the conversation on its account.
static ACCOUNTS: Mutex<BTreeMap<(String, String), String>> = Mutex::new(BTreeMap::new());

/// Seed the first relay request after a move with the account saved in the session.
pub fn remember_account(conversation_key: String, model_key: String, account: String) {
    let mut accounts = ACCOUNTS.lock().unwrap_or_else(|e| e.into_inner());
    accounts.insert((conversation_key, model_key), account);
}

/// The one request line: the model call the key holder runs.
#[derive(Serialize)]
struct Request<'a> {
    v: u32,
    model: String,
    context: &'a Context,
    level: ThinkingLevel,
    options: RequestOptions,
    lane: &'a str,
    session: String,
    purpose: Purpose,
    attempt: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestOptions {
    json_object: bool,
    fast_mode: bool,
    /// The cache lifetime the caller asks for. Unset leaves it to the key holder's settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_retention: Option<CacheRetention>,
}

/// One reply line: an event, the final done, or a refusal before any event.
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Reply {
    Event { event: AssistantMessageEvent },
    Done { done: Done },
    Refused { refused: Refused },
}

#[derive(Deserialize)]
struct Done {
    message: AssistantMessage,
    #[serde(default)]
    calls: Vec<Call>,
}

/// The refusal the key holder answered the call with before streaming any event.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Refused {
    pub code: FailureCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default)]
    pub no_retry: bool,
}

impl Refused {
    fn into_error(self) -> ProviderError {
        ProviderError {
            code: self.code,
            message: self.message,
            retry_after: self.retry_after_ms.map(Duration::from_millis),
            no_retry: self.no_retry,
        }
    }
}

impl Provider for RelayProvider {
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
        Box::pin(async move {
            let model = &endpoint.row.model;
            let socket = endpoint.row.relay.clone().ok_or_else(|| {
                anyhow::anyhow!("model '{}' is not a relayed row", model.id)
            })?;
            let mut attempt = call::begin(
                model,
                endpoint.account,
                ledger.purpose,
                ledger.attempt,
                context,
            );

            let connect = tokio::select! {
                _ = cancel.cancelled() => Err(anyhow::anyhow!("request aborted")),
                result = connect_relay(&socket, self.connect_timeout_ms) => result.map_err(|_| unreachable_relay()),
            };
            let stream = match connect {
                Ok(stream) => stream,
                Err(error) => return fail(ledger, &mut attempt, cancel.is_cancelled(), error),
            };

            let conversation = context
                .conversation_key
                .map(|key| (key.to_string(), model.key().to_string()));
            let account = conversation.as_ref().and_then(|conversation| {
                let accounts = ACCOUNTS.lock().unwrap_or_else(|e| e.into_inner());
                accounts.get(conversation).cloned()
            });

            let request = Request {
                v: 1,
                model: model.key().to_string(),
                context,
                level,
                options: RequestOptions {
                    json_object: options.json_object,
                    fast_mode: options.fast_mode,
                    cache_retention: options.cache.retention,
                },
                // The lane that sends the call, or empty for a call no lane makes. The key holder files
                // the call under it.
                lane: ledger.lane.as_deref().unwrap_or(""),
                session: context
                    .conversation_key
                    .map(|key| key.to_string())
                    .unwrap_or_default(),
                purpose: ledger.purpose,
                attempt: ledger.attempt,
                account,
            };
            let mut payload = serde_json::to_vec(&request)
                .map_err(|error| anyhow::anyhow!("encoding the relay request: {error}"))?;
            payload.push(b'\n');
            let inflight = ledger.inflight.clone();
            if let Some(meter) = inflight.as_deref() {
                meter.begin(payload.len() as u64);
            }

            let (read_half, mut write_half) = stream.into_split();
            let write = tokio::select! {
                _ = cancel.cancelled() => Err(anyhow::anyhow!("request aborted")),
                result = async {
                    write_half.write_all(&payload).await?;
                    write_half.flush().await
                } => result.map_err(|_| unreachable_relay()),
            };
            if let Err(error) = write {
                return fail(ledger, &mut attempt, cancel.is_cancelled(), error);
            }

            let mut reader = BufReader::new(read_half);
            let mut idle = options.idle.wait();
            let mut partial: Option<AssistantMessage> = None;
            let mut started = false;
            loop {
                let mut line = String::new();
                let read = tokio::select! {
                    _ = cancel.cancelled() => Err(anyhow::anyhow!("request aborted")),
                    result = bounded(&idle, &model.id, reader.read_line(&mut line)) => result,
                };
                match read {
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) => {
                        let error = unreachable_relay();
                        return finish_error(
                            error, started, partial, model, cancel, &mut attempt, ledger,
                            &mut *on_event,
                        );
                    }
                    Err(error) => {
                        return finish_error(
                            error, started, partial, model, cancel, &mut attempt, ledger,
                            &mut *on_event,
                        );
                    }
                };
                // No newline means the socket closed, between lines or partway through one.
                if !line.ends_with('\n') {
                    let error = unreachable_relay();
                    return finish_error(
                        error, started, partial, model, cancel, &mut attempt, ledger, &mut *on_event,
                    );
                }
                idle.record(line.as_bytes());
                if let Some(meter) = inflight.as_deref() {
                    meter.received(line.len() as u64);
                }
                let reply: Reply = match serde_json::from_str(&line) {
                    Ok(reply) => reply,
                    Err(error) => {
                        let error = anyhow::Error::new(ProviderError {
                            code: FailureCode::Server,
                            message: format!("invalid relay reply line: {error}"),
                            retry_after: None,
                            no_retry: false,
                        });
                        return finish_error(
                            error, started, partial, model, cancel, &mut attempt, ledger,
                            &mut *on_event,
                        );
                    }
                };
                match reply {
                    Reply::Event { event } => {
                        // A reply cut off from here on may have been billed: the stamp is how
                        // the session totals know it.
                        if matches!(
                            event,
                            AssistantMessageEvent::TextDelta { .. }
                                | AssistantMessageEvent::ThinkingDelta { .. }
                                | AssistantMessageEvent::ToolcallDelta { .. }
                        ) {
                            attempt.timing.first_output_ms.get_or_insert_with(now_ms);
                        }
                        started = true;
                        fold_event(&mut partial, model, &event);
                        on_event(event);
                    }
                    Reply::Refused { refused } => {
                        let error = anyhow::Error::new(refused.into_error());
                        return finish_error(
                            error, started, partial, model, cancel, &mut attempt, ledger,
                            &mut *on_event,
                        );
                    }
                    Reply::Done { done } => {
                        let Done { message, calls } = done;
                        if !matches!(message.stop_reason, StopReason::Error | StopReason::Aborted)
                            && let Some(conversation) = conversation
                            && let Some(account) =
                                calls.iter().rev().find_map(|record| record.account.clone())
                        {
                            let mut accounts = ACCOUNTS.lock().unwrap_or_else(|e| e.into_inner());
                            accounts.insert(conversation, account);
                        }
                        if calls.is_empty() {
                            call::replied(&mut attempt, model, &message, 200);
                            ledger.push(attempt);
                        } else {
                            for record in calls {
                                ledger.push(record);
                            }
                        }
                        return Ok(message);
                    }
                }
            }
        })
    }
}

/// Proves the key holder answers on `socket`, with no model call. A connect alone proves nothing:
/// an `ssh -R` socket whose far listener is gone still accepts and then closes. `{}` is not a
/// request, so the listener answers it with a `refused` line and logs nothing. The connect and the
/// reply each get the installed connect timeout.
pub async fn probe(socket: &Path) -> Result<()> {
    let provider = installed().ok_or_else(|| {
        anyhow::anyhow!(
            "relay probe of {} failed: the relay provider is not installed",
            socket.display()
        )
    })?;
    let timeout_ms = provider.connect_timeout_ms;
    let mut stream = connect_relay(socket, timeout_ms).await?;
    let bytes = within(socket, "probe", timeout_ms, async {
        stream.write_all(b"{}\n").await?;
        BufReader::new(&mut stream)
            .read_until(b'\n', &mut Vec::new())
            .await
    })
    .await?;
    if bytes == 0 {
        return Err(transport_error(format!(
            "relay probe to {} failed: connection closed with no reply",
            socket.display()
        )));
    }
    Ok(())
}

async fn connect_relay(socket: &Path, timeout_ms: u64) -> Result<UnixStream> {
    within(socket, "connect", timeout_ms, UnixStream::connect(socket)).await
}

/// Runs one socket `step` under `timeout_ms`, where 0 means no limit.
async fn within<T>(
    socket: &Path,
    step: &str,
    timeout_ms: u64,
    io: impl Future<Output = std::io::Result<T>>,
) -> Result<T> {
    let result = if timeout_ms == 0 {
        io.await
    } else {
        match tokio::time::timeout(Duration::from_millis(timeout_ms), io).await {
            Ok(result) => result,
            Err(_) => {
                return Err(transport_error(format!(
                    "relay {step} to {} timed out after {timeout_ms} ms",
                    socket.display()
                )));
            }
        }
    };
    result.map_err(|error| {
        transport_error(format!(
            "relay {step} to {} failed: {error}",
            socket.display()
        ))
    })
}

fn unreachable_relay() -> anyhow::Error {
    transport_error(FailureCode::RELAY_UNREACHABLE.to_owned())
}

fn transport_error(message: String) -> anyhow::Error {
    anyhow::Error::new(ProviderError {
        code: FailureCode::Transport,
        message,
        retry_after: None,
        no_retry: false,
    })
}

/// Records an attempt that ended before any event: the ledger keeps it and the caller gets the
/// error to classify and retry.
fn fail(
    ledger: &mut Ledger<'_>,
    attempt: &mut Call,
    cancelled: bool,
    error: anyhow::Error,
) -> Result<AssistantMessage> {
    call::failed(attempt, cancelled, &error);
    ledger.push(std::mem::take(attempt));
    Err(error)
}

/// A failure once events may have reached the caller ends the reply instead: the partial message
/// takes the error and an `error` event goes to the caller.
#[allow(clippy::too_many_arguments)]
fn finish_error(
    error: anyhow::Error,
    started: bool,
    partial: Option<AssistantMessage>,
    model: &Model,
    cancel: &CancellationToken,
    attempt: &mut Call,
    ledger: &mut Ledger<'_>,
    on_event: &mut dyn FnMut(AssistantMessageEvent),
) -> Result<AssistantMessage> {
    if !started {
        return fail(ledger, attempt, cancel.is_cancelled(), error);
    }
    let aborted = cancel.is_cancelled();
    let reason = if aborted {
        StopReason::Aborted
    } else {
        StopReason::Error
    };
    let mut message = partial.unwrap_or_else(|| empty_message(model));
    message.stop_reason = reason;
    message.error_message = Some(format!("{error:#}"));
    call::failed(attempt, aborted, &error);
    ledger.push(std::mem::take(attempt));
    on_event(AssistantMessageEvent::Error {
        reason,
        error: message.clone(),
    });
    Ok(message)
}

fn empty_message(model: &Model) -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        response_model: None,
        response_id: None,
        usage: Default::default(),
        stop_reason: StopReason::Pending,
        error_message: None,
        timestamp: now_ms(),
        duration_ms: None,
        thinking_level: None,
        web_sources: Vec::new(),
        paused_blocks: Vec::new(),
        replay_key: None,
    }
}

fn slot<'a>(
    partial: &'a mut Option<AssistantMessage>,
    model: &Model,
    index: usize,
) -> &'a mut Vec<AssistantContent> {
    let message = partial.get_or_insert_with(|| empty_message(model));
    while message.content.len() <= index {
        message
            .content
            .push(AssistantContent::Text(TextContent { text: String::new() }));
    }
    &mut message.content
}

/// Folds one streamed event into the partial reply so a failure after content can return what was
/// said so far. Tool-call arguments arrive as deltas of raw JSON text and fill in at `ToolcallEnd`.
fn fold_event(partial: &mut Option<AssistantMessage>, model: &Model, event: &AssistantMessageEvent) {
    match event {
        AssistantMessageEvent::Start { partial: seed } => *partial = Some(seed.clone()),
        AssistantMessageEvent::TextStart { content_index } => {
            let content = slot(partial, model, *content_index);
            if !matches!(content[*content_index], AssistantContent::Text(_)) {
                content[*content_index] = AssistantContent::Text(TextContent {
                    text: String::new(),
                });
            }
        }
        AssistantMessageEvent::TextDelta { content_index, delta } => {
            let content = slot(partial, model, *content_index);
            if let AssistantContent::Text(text) = &mut content[*content_index] {
                text.text.push_str(delta);
            }
        }
        AssistantMessageEvent::TextEnd {
            content_index,
            content: text,
        } => {
            let content = slot(partial, model, *content_index);
            content[*content_index] = AssistantContent::Text(TextContent { text: text.clone() });
        }
        AssistantMessageEvent::ThinkingStart { content_index } => {
            let content = slot(partial, model, *content_index);
            content[*content_index] = AssistantContent::Thinking(ThinkingContent {
                thinking: String::new(),
                thinking_signature: None,
                redacted: None,
            });
        }
        AssistantMessageEvent::ThinkingDelta {
            content_index,
            delta,
            ..
        } => {
            let content = slot(partial, model, *content_index);
            if let AssistantContent::Thinking(thinking) = &mut content[*content_index] {
                thinking.thinking.push_str(delta);
            }
        }
        AssistantMessageEvent::ThinkingEnd {
            content_index,
            content: text,
        } => {
            let content = slot(partial, model, *content_index);
            if let AssistantContent::Thinking(thinking) = &mut content[*content_index] {
                thinking.thinking = text.clone();
            }
        }
        AssistantMessageEvent::ToolcallStart {
            content_index, name, id,
        } => {
            let content = slot(partial, model, *content_index);
            content[*content_index] = AssistantContent::ToolCall(Box::new(frank_types::ToolCall {
                id: id.clone().unwrap_or_default(),
                name: name.clone(),
                arguments: Default::default(),
                arguments_error: None,
                thought_signature: None,
            }));
        }
        AssistantMessageEvent::ToolcallDelta { .. } => {}
        AssistantMessageEvent::ToolcallEnd {
            content_index,
            tool_call,
        } => {
            let content = slot(partial, model, *content_index);
            content[*content_index] = AssistantContent::ToolCall(Box::new(tool_call.clone()));
        }
        AssistantMessageEvent::Done { message, .. } => *partial = Some(message.clone()),
        AssistantMessageEvent::Error { error, .. } => *partial = Some(error.clone()),
    }
}
