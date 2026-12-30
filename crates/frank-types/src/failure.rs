//! Why a provider request failed, as a provider-neutral code the harness routes on, and the text
//! classifiers for the classes a status code cannot name: a request over the model's context
//! window, an exhausted account quota, and a 400 that refuses one request parameter.
//!
//! Sources:
//! - upstream `packages/ai/src/utils/overflow.ts@746d995` lines 3-80: the overflow wording and its
//!   throttling exclusions. Its regexes are rewritten as lowercased substrings, because frank-types
//!   carries no regex dependency.
//! - second reference `crates/pa-ai/src/utils_inner/overflow.rs`: the same wording as regexes. The three
//!   numbered limits (`NUMBERED_OVERFLOW_MARKERS`) keep its digit requirement.
//! - Old Frank `frank_providers/src/retry.rs`: the status table.
//! - `QUOTA_MARKERS` is the list that lived as `LIMIT_MARKERS` in `crates/frank-ai/src/retry.rs`
//!   at 5f0693f^ and moved here with the same nine markers.
//! - deepseek-harness is not a source here. Its wording is not copied.

use serde::{Deserialize, Serialize};

use crate::{StopReason, Usage};

/// Why a provider request failed. The harness routes on this code, never on the message text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FailureCode {
    /// No response arrived.
    Transport,
    /// HTTP 408, 424 or 425, or a response-header timeout.
    Timeout,
    /// The reply showed no content within `firstTokenTimeoutMs`, so the request was aborted. The
    /// model stalled rather than failed, so the route moves to its next step without retrying it.
    FirstTokenTimeout,
    /// HTTP 429.
    RateLimited,
    /// HTTP 500 to 599.
    Server,
    /// Any other status the provider answered with.
    Rejected,
    /// The request is over the model's context window.
    ContextWindowExceeded,
    /// The account is out of quota or budget.
    Quota,
    /// HTTP 400 naming a request parameter the model refuses, such as `max_output_tokens`. The same request cannot succeed on this model, so the route moves to its next step; it is not retried.
    UnsupportedRequest,
    /// The model refused the request with a policy stop (`StopReason::Refusal`). Another model may
    /// answer it, so the route moves to its next step without an account move or a retry.
    Refused,
    /// The login was refused when its token was refreshed. The account needs a new sign-in; the call moves on to the next account.
    CredentialRefused,
    /// A terminal reply with no content blocks.
    EmptyResponse,
}

impl FailureCode {
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::Transport
                | Self::Timeout
                | Self::RateLimited
                | Self::Server
                | Self::EmptyResponse
        )
    }
}

macro_rules! stream_idle {
    () => {
        "stream idle"
    };
}

/// The error phrases Frank writes itself and later reads back to decide on a resend or a revive.
/// The writer builds its message from the constant and the reader asks a function below, so a
/// reworded phrase cannot change what is retried. They hang on `FailureCode`, the type the other
/// crates already import.
impl FailureCode {
    /// Context of a failed read of the provider's response body.
    pub const READING_PROVIDER_STREAM: &str = "reading provider stream";
    /// Not written since 1c934b9ba. A peer built before it can still send it over the relay.
    pub const DRAINING_PROVIDER_STREAM: &str = "draining provider stream";
    pub const STREAM_ENDED_WITHOUT_FINISH_REASON: &str = "stream ended without finish_reason";
    pub const STREAM_ENDED_WITHOUT_TERMINAL_EVENT: &str =
        "stream ended without response.completed or response.incomplete";
    pub const STREAM_ENDED_WITHOUT_STOP_REASON: &str = "stream ended without a stop reason";
    /// Followed by the name of the event that never came.
    pub const STREAM_ENDED_BEFORE: &str = "stream ended before";
    pub const STREAM_IDLE: &str = stream_idle!();
    pub const RELAY_UNREACHABLE: &str =
        "The machine holding your accounts is out of reach; the chat will carry on when the link is back.";
    /// Older peers and saved lane errors use these two relay messages.
    pub const RELAY_CLOSED_BEFORE_DONE: &str = "relay connection closed before done";
    /// Followed by the socket's error.
    pub const RELAY_READ_FAILED: &str = "relay read failed: ";
    /// Followed by the status and `)`.
    pub const REQUEST_FAILED: &str = "request failed (HTTP";
    pub const NO_RESPONSE_HEADERS: &str = "sent no response headers";
    /// Starts the text of a provider's own error frame.
    pub const PROVIDER_ERROR: &str = "provider error:";
    pub const PROVIDER_DOWN: &str = "no lane is admitted on it until a probe answers";
    pub const PROVIDERS_OFF: &str = "(disabledProviders)";

    /// Whether the reply was cut off while it was being read, as the stream reader words it.
    /// Case-insensitive.
    pub fn is_cut_while_read(message: &str) -> bool {
        let read_cuts = [
            Self::READING_PROVIDER_STREAM,
            Self::DRAINING_PROVIDER_STREAM,
            Self::STREAM_ENDED_WITHOUT_FINISH_REASON,
            Self::STREAM_ENDED_WITHOUT_TERMINAL_EVENT,
            Self::STREAM_ENDED_WITHOUT_STOP_REASON,
            Self::STREAM_ENDED_BEFORE,
            Self::STREAM_IDLE,
        ];
        contains_any(&message.to_ascii_lowercase(), &read_cuts)
    }

    /// Whether the text names a dropped connection, in the HTTP library's or a provider's words.
    /// Case-insensitive.
    pub fn is_transport_drop(message: &str) -> bool {
        contains_any(&message.to_ascii_lowercase(), &TRANSPORT_DROPS)
    }

    /// Whether `message` is the error of a relay transport cut: the socket closed or failed before
    /// the reply's `done`.
    pub fn is_relay_cut(message: &str) -> bool {
        message == Self::RELAY_UNREACHABLE
            || message == Self::RELAY_CLOSED_BEFORE_DONE
            || message.starts_with(Self::RELAY_READ_FAILED)
    }

    /// Whether a lane's error text names a provider or transport failure. A reply cut while read is
    /// one, matched as `is_cut_while_read` matches it; the rest is case-sensitive. A lane's error is
    /// the reply's own text, with no `PROVIDER_ERROR` in front of a reader's words.
    pub fn names_provider_failure(message: &str) -> bool {
        let ours = [
            Self::PROVIDER_DOWN,
            Self::REQUEST_FAILED,
            Self::NO_RESPONSE_HEADERS,
            Self::PROVIDER_ERROR,
            Self::PROVIDERS_OFF,
            // A cut relay is often the key holder's daemon reloading, over by the time of a revive.
            // They are matched anywhere: the route and the outage wait put their own words around them.
            Self::RELAY_UNREACHABLE,
            Self::RELAY_CLOSED_BEFORE_DONE,
            Self::RELAY_READ_FAILED,
        ];
        Self::is_cut_while_read(message)
            || contains_any(message, &ours)
            || contains_any(message, &REQUEST_LIBRARY_MARKERS)
    }

    /// Whether the text says the provider is out of credit. Case-insensitive.
    pub fn names_credit_outage(message: &str) -> bool {
        let lower = message.to_ascii_lowercase();
        names_status(&lower, 402) || contains_any(&lower, &CREDIT_MARKERS)
    }

    /// Whether the text says the provider is busy. Case-insensitive.
    pub fn names_capacity_outage(message: &str) -> bool {
        let lower = message.to_ascii_lowercase();
        names_status(&lower, 429) || contains_any(&lower, &CAPACITY_MARKERS)
    }

    /// Whether the text says the provider is switched off.
    pub fn names_providers_off(message: &str) -> bool {
        message.contains(Self::PROVIDERS_OFF)
    }

    /// The HTTP status of a refused request, read from the first one the text names.
    pub fn refused_status(message: &str) -> Option<u16> {
        let lower = message.to_ascii_lowercase();
        let prefix = format!("{} ", Self::REQUEST_FAILED.to_ascii_lowercase());
        let digits = &lower[lower.find(&prefix)? + prefix.len()..];
        let status: String = digits.chars().take_while(char::is_ascii_digit).collect();
        status.parse().ok()
    }
}

/// Whether `lower` names a request refused with `status`.
fn names_status(lower: &str, status: u16) -> bool {
    let prefix = FailureCode::REQUEST_FAILED.to_ascii_lowercase();
    lower.contains(&format!("{prefix} {status}"))
}

// Library and provider wording: text Frank reads but does not write. All lowercase.

/// A dropped connection, as the HTTP library or a provider words it.
const TRANSPORT_DROPS: [&str; 4] = [
    "unexpected eof",
    "connection reset",
    "broken pipe",
    "timed out",
];

/// The HTTP library's errors for a request or a body that failed.
const REQUEST_LIBRARY_MARKERS: [&str; 2] =
    ["error sending request", "error decoding response body"];

/// Credit wording a provider puts in the body of a status other than 402.
const CREDIT_MARKERS: [&str; 2] = ["credit balance", "out of credit"];

/// A busy provider.
const CAPACITY_MARKERS: [&str; 2] = ["at capacity", "overloaded"];

/// Wording of a throttling error. Checked before the overflow list, because a Bedrock throttling
/// body can also say "too many tokens". All markers are lowercase.
const THROTTLE_MARKERS: [&str; 4] = [
    "rate limit",          // upstream, generic rate limiting
    "too many requests",   // upstream, generic HTTP 429 style
    "throttling error",    // upstream, Bedrock's human-readable prefix "Throttling error:"
    "throttlingexception", // Bedrock's error name in the body, "ThrottlingException: Too many tokens"
];

/// Wording of an unavailable service, which is not overflow. Lowercase.
const NON_OVERFLOW_MARKERS: [&str; 1] = [
    "service unavailable", // upstream, Bedrock's human-readable prefix "Service unavailable:"
];

/// Wording that names a provider busy or outage. All markers are lowercase.
const OUTAGE_MARKERS: [&str; 5] = [
    "overloaded",
    "server error",
    "provider returned error",
    // upstream packages/ai/src/utils/retry.ts "model is at capacity"; xAI "currently at capacity".
    "at capacity",
    // The idle error of frank-ai's reader, up to its duration. The bare phrase is not enough:
    // 'invalid stream idle timeout parameter' is not an outage.
    concat!(stream_idle!(), " for"),
];

/// Wording that names a request over the model's context window. All markers are lowercase and
/// matched against the lowercased text. The numbered limits are in `NUMBERED_OVERFLOW_MARKERS`.
const OVERFLOW_MARKERS: [&str; 25] = [
    "prompt is too long", // Anthropic, e.g. "prompt is too long: 213462 tokens > 200000 maximum"
    "prompt too long", // z.ai and Ollama, e.g. "Prompt too long", "prompt too long; exceeded max context length"
    "prompt exceeds max length", // z.ai CN endpoint
    "request_too_large", // Anthropic, HTTP 413 request byte-size overflow
    "input is too long for requested model", // Amazon Bedrock
    "exceeds the context window", // OpenAI, e.g. "Your input exceeds the context window of this model"
    "exceeds the maximum number of tokens", // Google Gemini, e.g. "exceeds the maximum number of tokens allowed (1048575)"
    "reduce the length of the messages", // Groq, e.g. "Please reduce the length of the messages or completion"
    "exceeds the maximum allowed input length", // OpenRouter and Poolside, e.g. "exceeds the maximum allowed input length of Y tokens"
    "is longer than the model's context length", // Together AI, e.g. "The input (X tokens) is longer than the model's context length (Y tokens)"
    "exceeds the available context size",        // llama.cpp server
    "greater than the context length",           // LM Studio
    "context window exceeds limit", // MiniMax, "invalid params, context window exceeds limit"
    "exceeded model token limit", // Kimi For Coding, "exceeded model token limit: X (requested: Y)"
    "too large for model with", // Mistral, "... too large for model with Y maximum context length"
    "configured context size is", // DS4 server, "Prompt has X tokens, but the configured context size is Y tokens"
    "model_context_window_exceeded", // z.ai non-standard finish reason surfaced as error text
    "range of input length should be", // DashScope and Qwen, "Range of input length should be [1, X]"
    "context_length_exceeded",         // generic fallback
    "context length exceeded",         // generic fallback, space spelling
    "context_window_exceeded",         // generic fallback
    "context window exceeded",         // generic fallback, space spelling
    "too many tokens", // generic fallback, also in Bedrock throttling bodies (see THROTTLE_MARKERS)
    "token limit exceeded", // generic fallback
    "prompt tokens limit exceeded", // OpenRouter's 402 body, "Prompt tokens limit exceeded: 93850 > 67968"
];

/// Limit wording that counts as overflow only when a digit follows it within `NUMBER_WINDOW`
/// bytes, as the upstream and second-reference patterns require (`exceeds the limit of \d+` and the like).
/// Without the digit the words alone match ordinary prose.
const NUMBERED_OVERFLOW_MARKERS: [&str; 3] = [
    "exceeds the limit of", // GitHub Copilot, "prompt token count of X exceeds the limit of Y"
    "maximum prompt length is", // xAI, "This model's maximum prompt length is 131072"
    "maximum context length", // OpenRouter and LiteLLM, "maximum context length is X tokens"
];

const NUMBER_WINDOW: usize = 16;

/// Wording of a 400 that refuses one request parameter. All markers are lowercase.
const UNSUPPORTED_REQUEST_MARKERS: [&str; 2] = ["has an unsupported value", "unsupported parameter"];

/// Wording that names an exhausted account quota, balance or budget. A retry cannot fix these, so
/// they are never retried whatever the status. All markers are lowercase.
const QUOTA_MARKERS: [&str; 13] = [
    "gousagelimiterror",
    "freeusagelimiterror",
    "monthly usage limit reached",
    "available balance",
    "insufficient_quota",
    "insufficient quota",
    "top up",
    "out of budget",
    "quota exceeded",
    "billing",
    "subscription_sharing_usage_limit_exceeded",
    "credit balance",
    "out of credit",
];

/// A reply the provider cut at the output cap before it wrote any output (upstream overflow.ts:170-175).
/// A missing output count is unknown, not zero, so it is never this case.
pub fn zero_output_length(stop: StopReason, usage: &Usage) -> bool {
    stop == StopReason::Length && usage.output == Some(0)
}

/// A length stop that fills the window: the reply was cut below `max_tokens` (a zero-output stop
/// counts too), and the context (input, cache counts and output) reaches `percent` of the window.
/// The provider cap is not a window limit, so a reply that reached `max_tokens` never fires. A
/// missing input count means the context is unknown, so no.
pub fn length_fills_window(
    stop: StopReason,
    usage: &Usage,
    window: u64,
    max_tokens: u32,
    percent: u64,
) -> bool {
    let below_cap = usage.output.is_some_and(|o| o < u64::from(max_tokens));
    if stop != StopReason::Length || !(zero_output_length(stop, usage) || below_cap) {
        return false;
    }
    let Some(input) = usage.input else {
        return false;
    };
    let context = input
        .saturating_add(usage.cache_read.unwrap_or(0))
        .saturating_add(usage.cache_write.unwrap_or(0))
        .saturating_add(usage.output.unwrap_or(0));
    u128::from(context) * 100 >= u128::from(window) * u128::from(percent)
}

/// The code for a request the provider answered with `status`, reading `detail` (the response body)
/// for the classes a status alone cannot name. Text wins over the status.
pub fn classify_status(status: u16, detail: &str) -> FailureCode {
    if quota_exceeded(detail) {
        return FailureCode::Quota;
    }
    if is_context_overflow(detail) {
        return FailureCode::ContextWindowExceeded;
    }
    match status {
        // 402 is the payment-required answer itself, whatever wording the body uses: a provider
        // that sends it wanted money, not a different request. Vercel's is "402 A positive credit
        // balance is required", which no `QUOTA_MARKERS` entry matches.
        402 => FailureCode::Quota,
        400 if unsupported_request(detail) => FailureCode::UnsupportedRequest,
        // A 413 is a body too large for the window; text that names a throttle or outage wins.
        413 if !non_overflow(&detail.to_ascii_lowercase()) => FailureCode::ContextWindowExceeded,
        408 | 424 | 425 => FailureCode::Timeout,
        429 => FailureCode::RateLimited,
        500..=599 => FailureCode::Server,
        _ => FailureCode::Rejected,
    }
}

/// Whether `detail` names a request over the model's context window.
pub fn is_context_overflow(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    !non_overflow(&lower)
        && (contains_any(&lower, &OVERFLOW_MARKERS) || names_numbered_limit(&lower))
}

/// Whether `lower` names a throttle or outage, which is never an overflow.
fn non_overflow(lower: &str) -> bool {
    contains_any(lower, &THROTTLE_MARKERS) || contains_any(lower, &NON_OVERFLOW_MARKERS)
}

/// Whether `detail` names a request parameter the model refuses (`generation_config.max_output_tokens
/// has an unsupported value.`). `classify_status` reads it for HTTP 400 only.
pub fn unsupported_request(detail: &str) -> bool {
    contains_any(&detail.to_ascii_lowercase(), &UNSUPPORTED_REQUEST_MARKERS)
}

/// Whether `detail` names an exhausted account quota or budget.
pub fn quota_exceeded(detail: &str) -> bool {
    contains_any(&detail.to_ascii_lowercase(), &QUOTA_MARKERS)
}

/// Whether a provider error frame names a throttle or outage that should be retried.
pub fn transient_wording(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    !quota_exceeded(detail)
        && !is_context_overflow(detail)
        && (non_overflow(&lower) || contains_any(&lower, &OUTAGE_MARKERS))
}

/// The code for a provider error frame before any content was sent: `None` when `detail` names no
/// transient wording, `RateLimited` for throttle wording, `Server` for outage wording.
pub fn transient_code(detail: &str) -> Option<FailureCode> {
    if !transient_wording(detail) {
        return None;
    }
    let lower = detail.to_ascii_lowercase();
    Some(if contains_any(&lower, &THROTTLE_MARKERS) {
        FailureCode::RateLimited
    } else {
        FailureCode::Server
    })
}

fn contains_any(lower: &str, markers: &[&str]) -> bool {
    markers.iter().any(|marker| lower.contains(marker))
}

/// Whether a numbered limit marker in `lower` is followed by a digit within `NUMBER_WINDOW` bytes.
fn names_numbered_limit(lower: &str) -> bool {
    NUMBERED_OVERFLOW_MARKERS.iter().any(|marker| {
        lower.match_indices(marker).any(|(at, _)| {
            let start = at + marker.len();
            let end = (start + NUMBER_WINDOW).min(lower.len());
            lower.as_bytes()[start..end].iter().any(u8::is_ascii_digit)
        })
    })
}

