//! Provider stream: one model call through the provider registered for the row's `api`, or the
//! relay provider when the row is relayed.
//!
//! Resolves the api's provider from the registry, or the relay provider for a relayed row, then
//! delegates the call to it. The builtin-provider and cloudflare branches and the environment-key
//! lookup are not part of this path.
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use frank_types::{
    AssistantContent, AssistantMessage, AssistantMessageEvent, Context, ErrorClass, FailureCode,
    Ledger, StopReason, ThinkingLevel,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::cache::CacheOptions;
use crate::call;
use crate::idle::IdleTimeout;
use crate::image_strip::ImageStrip;
use crate::provider::{Endpoint, Provider};
use crate::registry;
use crate::retry::{self, ProviderError};

/// Token budget per thinking level, for a request that carries a budget.
///
/// The `thinkingBudgets` settings always supply all four values. The `Default` impl below gives
/// the same four numbers for a caller that sets none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThinkingBudgets {
    pub minimal: u32,
    pub low: u32,
    pub medium: u32,
    pub high: u32,
    /// The `thinkingProgressUpdates` setting. An `anthropic-messages` request to a model that writes
    /// progress updates asks for those in place of reasoning summaries.
    pub progress_updates: bool,
}

impl Default for ThinkingBudgets {
    fn default() -> Self {
        Self {
            minimal: 1_024,
            low: 2_048,
            medium: 8_192,
            high: 16_384,
            progress_updates: false,
        }
    }
}

/// The per-request provider settings one reply is streamed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamOptions {
    pub cache: CacheOptions,
    /// The idle budget, and the first-token budget the route's deadline runs on.
    pub idle: IdleTimeout,
    /// The largest single provider stream event in bytes (setting httpStreamEventMaxBytes).
    pub stream_event_max_bytes: usize,
    /// The per-level thinking budgets a request that carries one draws on.
    pub thinking: ThinkingBudgets,
    /// Ask for one JSON object as the whole reply. An `openai-completions` request sends
    /// `response_format: {"type":"json_object"}`; an `anthropic-messages` request has no such field and
    /// sends nothing, so the prompt alone carries the contract there.
    pub json_object: bool,
    /// Fast mode (`/fast`) is on for this request. An `openai-completions` row that sets
    /// `fastServiceTier` sends that tier as `service_tier`; other apis ignore the flag.
    pub fast_mode: bool,
}

/// Streams one reply through the provider registered for `endpoint.row.model.api`, or the relay
/// provider when `endpoint.row.relay` names a key holder's socket, and returns its final message.
/// The endpoint names the row and the account a call draws its key from, if any.
/// Each event goes to `on_event` as it happens: `start`, the block events, then `done` or `error`.
///
/// Errors come before any content: an `api` with no registered provider, a relayed row whose relay
/// provider the runtime has not installed, whose error names the api and lists the registered apis,
/// and the provider's setup failures, such as a failing credential command. A transport failure, a response-header timeout, a non-2xx response or a stream error frame
/// before the first content block is also an `Err`, a `retry::ProviderError` that `retry` classifies.
/// Every failure after content ends the reply with an `error` event and an `Error` or `Aborted` stop
/// reason on the returned message. A spent account is sent nothing: the call ends at once with
/// [`crate::accounts`]'s quota `Err`, unless its key has been replaced since.
///
/// `options.idle.first_token_millis()` bounds the wait for the reply's first content: when it runs
/// out the request is aborted, the attempt is recorded in the usage ledger, and the
/// `first_token_timeout` error goes back to the caller, which moves the route to its next chain
/// step. The window is over once any block event arrives, so a reply that has started is never cut
/// by it. Zero turns the deadline off.
pub async fn stream(
    endpoint: Endpoint<'_>,
    options: StreamOptions,
    context: &Context,
    level: ThinkingLevel,
    cancel: &CancellationToken,
    ledger: &mut Ledger<'_>,
    on_event: &mut dyn FnMut(AssistantMessageEvent),
) -> Result<AssistantMessage> {
    if crate::accounts::refusal(endpoint.row, endpoint.account).is_some() {
        // Its key may have been replaced since: read it again before refusing. The read is not
        // kept, so a key replaced after this refusal is read when the mark ends, not the cached one.
        crate::credentials::reread(endpoint.row, endpoint.account).await;
        crate::credentials::drop_cached(endpoint.row, endpoint.account);
        if let Some(refused) = crate::accounts::refusal(endpoint.row, endpoint.account) {
            return Err(refused.into());
        }
    }
    send(endpoint, options, context, level, cancel, ledger, on_event).await
}

/// [`stream`] for the request that asks whether a provider answers again: it is sent even past a
/// payment-error mark, and a reply ends that account's mark. A live 429 hold still waits.
pub async fn probe(
    endpoint: Endpoint<'_>,
    options: StreamOptions,
    context: &Context,
    level: ThinkingLevel,
    cancel: &CancellationToken,
    ledger: &mut Ledger<'_>,
    on_event: &mut dyn FnMut(AssistantMessageEvent),
) -> Result<AssistantMessage> {
    if let Some(refused) = crate::accounts::probe_refusal(endpoint.row, endpoint.account) {
        return Err(refused.into());
    }
    let reply = send(endpoint, options, context, level, cancel, ledger, on_event).await?;
    if !matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted) {
        crate::accounts::answered(endpoint.row, endpoint.account);
    }
    Ok(reply)
}

/// The call [`stream`] documents, without its spent-account check.
async fn send(
    endpoint: Endpoint<'_>,
    options: StreamOptions,
    context: &Context,
    level: ThinkingLevel,
    cancel: &CancellationToken,
    ledger: &mut Ledger<'_>,
    on_event: &mut dyn FnMut(AssistantMessageEvent),
) -> Result<AssistantMessage> {
    let relay;
    let stripping;
    let provider: &dyn Provider = if endpoint.row.relay.is_some() {
        // A relayed row's `api` names the key holder's protocol, which is not installed here; the
        // runtime builds the relay provider from settings and installs it before any request.
        relay = crate::relay::installed().ok_or_else(|| {
            anyhow::anyhow!(
                "model '{}' is a relayed row, but the relay provider is not installed",
                endpoint.row.model.key()
            )
        })?;
        &relay
    } else {
        // Not around the relay: the key holder's own `stream` call wraps its provider.
        stripping = ImageStrip(registry::lookup(&endpoint.row.model.api)?);
        &stripping
    };
    let patterns: Vec<&str> = endpoint
        .row
        .error_reply_patterns
        .iter()
        .map(String::as_str)
        .filter(|pattern| !pattern.is_empty())
        .collect();
    let first_ms = options.idle.first_token_millis();
    // A budget past the clock opens a window that never closes, the way `IdleTimeout` treats one:
    // the deadline is off, and no timer is built.
    let deadline_at = match first_ms {
        0 => None,
        ms => tokio::time::Instant::now().checked_add(Duration::from_millis(ms)),
    };
    let Some(deadline_at) = deadline_at else {
        return reply(
            provider, endpoint, options, context, level, cancel, ledger, on_event, &patterns, None,
        )
        .await;
    };

    // The attempt the deadline cuts: the provider never reaches its own ledger push when the request
    // is dropped, so this record is what the usage ledger keeps of the stalled request.
    let mut attempt = call::begin(
        &endpoint.row.model,
        endpoint.account,
        ledger.purpose,
        ledger.attempt,
        context,
    );
    let showed = Arc::new(Notify::new());
    let child = cancel.child_token();
    let result = {
        let pending = reply(
            provider,
            endpoint,
            options,
            context,
            level,
            &child,
            ledger,
            on_event,
            &patterns,
            Some(&showed),
        );
        tokio::pin!(pending);
        let deadline = tokio::time::sleep_until(deadline_at);
        tokio::pin!(deadline);
        let mut waiting = true;
        loop {
            // Polled in this order so a reply that has just shown its first token is never cut by a
            // deadline that came due in the same poll.
            tokio::select! {
                biased;
                result = &mut pending => break result,
                () = showed.notified(), if waiting => waiting = false,
                () = &mut deadline, if waiting => {
                    child.cancel();
                    break Err(retry::first_token_timeout(&endpoint.row.model.id, first_ms));
                }
            }
        }
    };
    attempt.billed = ledger.billed;

    if result
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<ProviderError>())
        .is_some_and(|error| error.code == FailureCode::FirstTokenTimeout)
    {
        call::failed(
            &mut attempt,
            cancel.is_cancelled(),
            &retry::first_token_timeout(&endpoint.row.model.id, first_ms),
        );
        attempt.stop_reason = Some(StopReason::Error);
        ledger.calls.push(attempt);
    }
    result
}

/// The provider's call, with the error-reply pattern guard when the row names patterns. `showed`
/// carries the reply's first content block, so the caller's first-token deadline can end there.
#[allow(clippy::too_many_arguments)]
async fn reply(
    provider: &dyn Provider,
    endpoint: Endpoint<'_>,
    options: StreamOptions,
    context: &Context,
    level: ThinkingLevel,
    cancel: &CancellationToken,
    ledger: &mut Ledger<'_>,
    on_event: &mut dyn FnMut(AssistantMessageEvent),
    patterns: &[&str],
    showed: Option<&Notify>,
) -> Result<AssistantMessage> {
    if patterns.is_empty() {
        let mut mark = |event: AssistantMessageEvent| {
            if let Some(showed) = showed {
                first_token(showed, &event);
            }
            on_event(event);
        };
        return provider
            .stream(endpoint, options, context, level, cancel, ledger, &mut mark)
            .await;
    }

    let max_pattern_len = patterns.iter().map(|p| p.len()).max().unwrap_or(0);
    let mut buffering = true;
    let mut buffered: Vec<AssistantMessageEvent> = Vec::new();
    let mut seen_text = String::new();
    let sent_from = ledger.calls.len();

    let result = {
        let mut guarded = |event: AssistantMessageEvent| {
            if let Some(showed) = showed {
                first_token(showed, &event);
            }
            if !buffering {
                on_event(event);
                return;
            }
            match &event {
                AssistantMessageEvent::TextDelta { delta, .. } => {
                    seen_text.push_str(delta);
                    buffered.push(event);
                    if seen_text.len() > max_pattern_len
                        && matched_error_pattern(&seen_text, patterns).is_none()
                    {
                        buffering = false;
                        for pending in buffered.drain(..) {
                            on_event(pending);
                        }
                    }
                }
                AssistantMessageEvent::Start { .. }
                | AssistantMessageEvent::TextStart { .. }
                | AssistantMessageEvent::TextEnd { .. }
                | AssistantMessageEvent::Done { .. }
                | AssistantMessageEvent::Error { .. } => {
                    buffered.push(event);
                }
                _ => {
                    buffering = false;
                    for pending in buffered.drain(..) {
                        on_event(pending);
                    }
                    on_event(event);
                }
            }
        };
        provider
            .stream(
                endpoint,
                options,
                context,
                level,
                cancel,
                ledger,
                &mut guarded,
            )
            .await
    };

    if let Ok(ref message) = result
        && buffering
        && !has_tool_call(message)
    {
        let text = reply_text(message);
        if let Some(pattern) = matched_error_pattern(&text, patterns) {
            let error = anyhow::Error::new(ProviderError {
                code: FailureCode::Server,
                message: format!(
                    "provider reply matched error pattern '{pattern}': {}",
                    text.trim()
                ),
                retry_after: None,
                no_retry: false,
            });
            for record in &mut ledger.calls[sent_from..] {
                call::failed(record, false, &error);
                record.stop_reason = Some(StopReason::Error);
                record.error_class = Some(ErrorClass::Provider);
            }
            return Err(error);
        }
    }

    for pending in buffered.drain(..) {
        on_event(pending);
    }
    result
}

/// Tells the deadline the reply's first token arrived: any event after `start`, which is the seed
/// the provider sends once it has the response, not a token.
fn first_token(showed: &Notify, event: &AssistantMessageEvent) {
    if !matches!(event, AssistantMessageEvent::Start { .. }) {
        showed.notify_one();
    }
}

fn matched_error_pattern<'a>(text: &str, patterns: &[&'a str]) -> Option<&'a str> {
    let lower = text.to_ascii_lowercase();
    patterns
        .iter()
        .copied()
        .find(|pattern| lower.contains(&pattern.to_ascii_lowercase()))
}

fn has_tool_call(message: &AssistantMessage) -> bool {
    message
        .content
        .iter()
        .any(|block| matches!(block, AssistantContent::ToolCall(_)))
}

fn reply_text(message: &AssistantMessage) -> String {
    let mut out = String::new();
    for block in &message.content {
        if let AssistantContent::Text(text) = block {
            out.push_str(&text.text);
        }
    }
    out
}
