//! The `anthropic-messages` provider: one Messages API request, read as server-sent events.
//!
//! The request body is in `request`, the SSE state machine in `events`, and usage and cost in `usage`.
//!
//! A `refusal` or `sensitive` stop is a completed `StopReason::Refusal`, not an error event: `events`
//! keeps the turn and sets `error_message` to `frank_types::refusal_line`.
//!
//! The row supplies the base URL, the headers, the auth scheme (`apiKeyHeader` and `apiKeyPrefix`),
//! and the `anthropic-version` value. A row missing `anthropicVersion` or `apiKeyHeader` is an error.

mod events;
mod request;
mod tool_names;
mod usage;

use anyhow::{Context as _, Result, anyhow, bail};
use frank_types::{AssistantMessage, AssistantMessageEvent, Context, Ledger, Model, ThinkingLevel};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use tokio_util::sync::CancellationToken;

use events::Reply;
use frank_ai::cache::{CacheControl, CacheOptions};
use frank_ai::call;
use frank_ai::catalog::{CacheMarkers, ModelRow};
use frank_ai::credentials::{api_key_for, invalidate_for};
use frank_ai::endpoint;
use frank_ai::idle::{IdleTimeout, bounded};
use frank_ai::provider::{BoxFuture, Endpoint, Provider};
use frank_ai::registry::{self, ProviderEntry};
use frank_ai::retry;
use frank_ai::sse::SseParser;
use frank_ai::stream::{StreamOptions, ThinkingBudgets};
use frank_ai::wire::insert_header;

/// Streams one reply and returns its final message. Each event goes to `on_event` as it happens:
/// `start`, the block events, then `done` or `error`.
///
/// The errors returned are a failing credential command, a row with an invalid header or a missing
/// `anthropicVersion` or `apiKeyHeader`, a `cacheMarkers` the api does not send, and a failure before
/// the reply shows any content: a transport failure, a response-header timeout, a non-2xx response, a
/// stream error event before its first content block, or cancellation before the response arrives.
/// They are returned as `Err` so the agent loop can classify and retry them. Every later failure ends
/// the reply instead: a stream error event after a content block, a stop reason that is not a normal
/// stop, and cancellation once the stream has opened. Those emit an `error` event and return the
/// partial message.
///
/// A 401 before any event refreshes the key once and sends again. The second 401 is returned as an
/// error like any other non-2xx response.
///
/// A provider or account that refuses the progress-updates beta or its display value answers the
/// request with HTTP 400. That request is sent again once as if the setting were off. No other 400
/// is, and an error frame inside an open stream never is: the reply may already hold a tool call.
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
        thinking,
        json_object: _,
        // Fast mode is the openai-completions `service_tier` field; Anthropic requests have none.
        fast_mode: _,
    } = options;
    let key = tokio::select! {
        _ = cancel.cancelled() => bail!("request aborted"),
        key = api_key_for(row, account) => key?,
    };
    let oauth = call::subscription_login(row, account, &key);
    let marker = cache_marker(row, cache, oauth)?;
    let tools: Vec<String> = context
        .tools
        .iter()
        .flatten()
        .map(|tool| tool.name.clone())
        .collect();
    let mut initial_call = call::begin(&row.model, account, ledger.purpose, ledger.attempt, context);
    initial_call.billed = call::billed(row, account, oauth)?;
    ledger.billed = initial_call.billed;
    let mut reply = Reply::new(&row.model, tools, initial_call, on_event);
    reply.inflight = inflight.clone();
    reply.asked_1h = marker.is_some_and(|marker| marker.ttl == Some("1h"));
    let mut body = request::build(
        &row.model,
        context,
        marker,
        cache.message_window,
        level,
        thinking,
    )?;
    reply.notes = body.asks_updates();
    let mut request_headers = headers(&row.model, &key, oauth, reply.notes)?;
    let mut outcome = attempt(
        &row.model,
        request_headers,
        &body,
        idle,
        stream_event_max_bytes,
        cancel,
        &mut reply,
    )
    .await;
    if let Err(error) = &outcome
        && reply.unauthorized
    {
        let mut failed = std::mem::replace(
            &mut reply.call,
            call::begin(
                &row.model,
                account,
                ledger.purpose,
                ledger.attempt + 1,
                context,
            ),
        );
        call::failed(&mut failed, cancel.is_cancelled(), error);
        ledger.push(failed);
        invalidate_for(row, account);
        let key = tokio::select! {
            _ = cancel.cancelled() => bail!("request aborted"),
            key = api_key_for(row, account) => key?,
        };
        let oauth = call::subscription_login(row, account, &key);
        reply.call.billed = call::billed(row, account, oauth)?;
        ledger.billed = reply.call.billed;
        request_headers = headers(&row.model, &key, oauth, reply.notes)?;
        outcome = attempt(
            &row.model,
            request_headers,
            &body,
            idle,
            stream_event_max_bytes,
            cancel,
            &mut reply,
        )
        .await;
    }
    // `started` tells the HTTP 400 from an error frame, which also leaves 400 as the call's status.
    if let Err(error) = &outcome
        && reply.notes
        && !reply.started()
        && reply.call.http_status == Some(400)
        && refuses_updates(&error.to_string())
    {
        let next = reply.call.attempt + 1;
        let mut failed = std::mem::replace(
            &mut reply.call,
            call::begin(&row.model, account, ledger.purpose, next, context),
        );
        call::failed(&mut failed, cancel.is_cancelled(), error);
        ledger.push(failed);
        body = request::build(
            &row.model,
            context,
            marker,
            cache.message_window,
            level,
            ThinkingBudgets {
                progress_updates: false,
                ..thinking
            },
        )?;
        reply.notes = false;
        let key = tokio::select! {
            _ = cancel.cancelled() => bail!("request aborted"),
            key = api_key_for(row, account) => key?,
        };
        let oauth = call::subscription_login(row, account, &key);
        reply.call.billed = call::billed(row, account, oauth)?;
        ledger.billed = reply.call.billed;
        request_headers = headers(&row.model, &key, oauth, false)?;
        outcome = attempt(
            &row.model,
            request_headers,
            &body,
            idle,
            stream_event_max_bytes,
            cancel,
            &mut reply,
        )
        .await;
    }
    match outcome {
        Err(error)
            if !reply.started() || (error.is::<retry::ProviderError>() && !reply.has_content()) =>
        {
            ledger.push(reply.failed_call(cancel.is_cancelled(), &error));
            Err(error)
        }
        outcome => {
            let (message, record) = reply.finish(outcome, cancel);
            ledger.push(record);
            Ok(message)
        }
    }
}

/// Whether a refused request's error names the progress-updates beta or the `display` field.
fn refuses_updates(error: &str) -> bool {
    [
        request::UPDATES_BETA,
        "thinking.adaptive.display",
        "thinking.enabled.display",
    ]
    .iter()
    .any(|name| error.contains(name))
}

/// The marker a row's requests carry, or `None`. `none` retention writes no marker. `openai-compat`
/// is an OpenAI-completions marker, so an anthropic-messages row that names it is a setup error.
fn cache_marker(
    row: &ModelRow,
    cache: CacheOptions,
    subscription_login: bool,
) -> Result<Option<CacheControl>> {
    match row.effective_cache_markers() {
        CacheMarkers::Anthropic => Ok(row.cache_control(cache.retention, subscription_login)),
        CacheMarkers::Off => Ok(None),
        CacheMarkers::OpenAiCompat => bail!(
            "model '{}/{}' has cacheMarkers 'openai-compat', which anthropic-messages does not send",
            row.model.provider,
            row.model.id
        ),
    }
}

/// One cancellable send-and-read. Its result is the reply's outcome; a 401 is a `ProviderError` and
/// sets `reply.unauthorized`, which `stream` reads to send once more with a fresh key.
async fn attempt(
    model: &Model,
    headers: HeaderMap,
    body: &request::Request<'_>,
    idle: IdleTimeout,
    stream_event_max_bytes: usize,
    cancel: &CancellationToken,
    reply: &mut Reply<'_, '_>,
) -> Result<()> {
    tokio::select! {
        _ = cancel.cancelled() => Err(anyhow!("request aborted")),
        result = exchange(model, headers, body, idle, stream_event_max_bytes, reply) => result,
    }
}

async fn exchange(
    model: &Model,
    headers: HeaderMap,
    body: &request::Request<'_>,
    idle: IdleTimeout,
    stream_event_max_bytes: usize,
    reply: &mut Reply<'_, '_>,
) -> Result<()> {
    let inflight = reply.inflight.clone();
    let url = format!("{}/v1/messages", model.base_url.trim_end_matches('/'));
    let bytes = serde_json::to_vec(body).context("serializing request body")?;
    reply.request_sent();
    if let Some(meter) = inflight.as_deref() {
        meter.begin(bytes.len() as u64);
    }
    // `.json()` set this only when the row's headers left it out; `.header()` would append a second one.
    let mut headers = headers;
    headers
        .entry(CONTENT_TYPE)
        .or_insert(HeaderValue::from_static("application/json"));
    // Declared before `response` so the stream is counted until its body is gone.
    let client = endpoint::lease();
    let mut response = retry::until_headers(
        idle,
        &model.id,
        client.post(url).headers(headers).body(bytes).send(),
    )
    .await?
    .map_err(|error| -> anyhow::Error {
        if error.is_builder() {
            return anyhow::Error::new(error);
        }
        retry::transport_error(error)
    })
    .with_context(|| format!("sending request for model '{}'", model.id))?;
    let status = response.status();
    reply.status(
        status.as_u16(),
        retry::rate_limit_headers(response.headers()),
    );
    if !status.is_success() {
        let headers = response.headers().clone();
        let text = match bounded(
            &idle.wait(),
            &model.id,
            retry::error_body(&mut response, stream_event_max_bytes),
        )
        .await
        {
            Ok(Ok(text)) => text,
            // The status already arrived, so a body Frank could not read (including one that went
            // idle) costs only its text: the status still decides whether it retries.
            Ok(Err(error)) => format!("reading the response body failed: {error}"),
            Err(idle) => idle.to_string(),
        };
        // Set only once the 401 error is complete: a cancel during the body read must not send again.
        reply.unauthorized = status == reqwest::StatusCode::UNAUTHORIZED;
        return Err(retry::status_error(&model.id, status, &headers, &text));
    }

    reply.start();
    let mut parser = SseParser::provider_events(stream_event_max_bytes);
    let mut idle = idle.wait();
    while let Some(bytes) = bounded(&idle, &model.id, response.chunk())
        .await?
        .context(frank_types::FailureCode::READING_PROVIDER_STREAM)?
    {
        if let Some(meter) = inflight.as_deref() {
            meter.received(bytes.len() as u64);
        }
        let payloads = parser.push(&bytes)?;
        // A stalled provider keeps sending pings, so they are not progress by themselves.
        if parser.take_progress() {
            idle.record(&bytes);
        } else {
            idle.record_ping();
        }
        for payload in payloads {
            reply.apply(&payload)?;
        }
    }
    for payload in parser.finish()? {
        reply.apply(&payload)?;
    }
    reply.end()
}

/// Adds `token` to the `anthropic-beta` list unless the list already names it (ASCII case-insensitive).
/// A missing or empty header counts as no entries.
fn merge_beta_token(map: &mut HeaderMap, token: &str) -> Result<()> {
    let current = match map.get("anthropic-beta") {
        Some(value) => value
            .to_str()
            .context("the anthropic-beta header is not ASCII")?
            .to_owned(),
        None => String::new(),
    };
    let mut entries: Vec<&str> = current
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    if entries
        .iter()
        .any(|entry| entry.eq_ignore_ascii_case(token))
    {
        return Ok(());
    }
    entries.push(token);
    insert_header(map, "anthropic-beta", &entries.join(","))
}

/// The request headers for `model` and `key`, in the order they are applied: `anthropic-version`
/// from the row, then the row's headers (which replace it when they name it), then the key header
/// last, so the key wins over a row header of the same name. The row's headers go out exactly as
/// declared, plus the perMessageEffort and tool-stream tokens when the row sets them, and the
/// progress-updates token when the request asks for updates. A subscription row (one with a
/// `systemIdentity`) sends its own headers only with a subscription login, as `subscription_login` decides.
fn headers(model: &Model, key: &str, oauth: bool, updates: bool) -> Result<HeaderMap> {
    let mut map = HeaderMap::new();
    let Some(version) = model.anthropic_version.as_deref() else {
        bail!(
            "model '{}' has no anthropicVersion; set anthropicVersion on its models.toml row",
            model.id
        );
    };
    insert_header(&mut map, "anthropic-version", version)?;
    if oauth || model.system_identity.is_none() {
        for (name, value) in &model.headers {
            insert_header(&mut map, name, value)?;
        }
    }
    if let Some(token) = model.per_message_effort_beta() {
        merge_beta_token(&mut map, token)?;
    }
    if let Some(token) = model.tool_stream_beta_token() {
        merge_beta_token(&mut map, token)?;
    }
    if updates {
        merge_beta_token(&mut map, request::UPDATES_BETA)?;
    }
    let Some(row_name) = model.api_key_header.as_deref() else {
        bail!(
            "model '{}' has no apiKeyHeader; set apiKeyHeader on its models.toml row",
            model.id
        );
    };
    // An OAuth access token is accepted only as a bearer token, so the row's header and prefix give way.
    let (name, prefix) = if oauth {
        ("authorization", "Bearer ")
    } else {
        (row_name, model.api_key_prefix.as_deref().unwrap_or(""))
    };
    let name_bytes = HeaderName::from_bytes(name.as_bytes())
        .with_context(|| format!("apiKeyHeader '{name}' is not a valid HTTP header name"))?;
    let mut value = HeaderValue::from_str(&format!("{prefix}{key}"))
        .context("the API key is not a valid HTTP header value")?;
    value.set_sensitive(true);
    map.insert(name_bytes, value);
    Ok(map)
}

pub struct AnthropicMessages;

impl Provider for AnthropicMessages {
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

pub static ENTRY: ProviderEntry = ProviderEntry {
    api: "anthropic-messages",
    provider: &AnthropicMessages,
    catalog_rows: registry::no_rows,
    listed: registry::always,
};
