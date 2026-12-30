//! Bounded retry for transient provider failures: the policy, the backoff delay, and the typed error
//! a provider returns so the caller can tell a transient failure from a permanent one. A
//! response that carries `x-should-retry: false` is final even when its status is retryable.
//!
//! The backoff delay is kept apart from account and billing state: a usage-limit message is not
//! retried. The status and text classification, and the failure codes it produces, are in
//! `frank-types` (`FailureCode` and `classify_status`). The wait header is read by
//! `retry_after`: `retry-after-ms`, then `retry-after` as a decimal number of seconds, then
//! as an IMF-fixdate. When no header gives a wait, it is read from the error body. Backoff jitter
//! is computed by `jittered_delay_ms` and `retry_jitter_rand01`, scaled by the jitter percent.

use std::fmt;
use std::time::Duration;

use frank_types::{FailureCode, classify_status, transient_code};
use reqwest::header::HeaderMap;

use crate::idle::{IdleTimeout, bounded};

/// Whether a failed request is retried, how many times, and how the wait grows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
    /// The longest one model call waits for its provider to be reachable again, in seconds, once the
    /// retries above are spent on a dropped network. 0 does not wait: the call ends as it did.
    pub outage_wait_secs: u64,
    /// The spread of each backoff wait, in percent of the wait: 0 waits the exact backoff. A provider's retry-after wait is never jittered.
    pub jitter_percent: u32,
    /// The most backoff retries one model call makes across every route it moves through; an answered outage probe starts the count again. 0 leaves the ceiling off.
    pub max_episode_retries: u32,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 2000,
            max_delay_ms: 60_000,
            outage_wait_secs: 1800,
            jitter_percent: 20,
            max_episode_retries: 8,
        }
    }
}

impl RetryPolicy {
    /// `attempt` is 1 for the first retry.
    pub fn allows(&self, attempt: u32) -> bool {
        self.enabled && attempt <= self.max_retries
    }

    /// Whether one more backoff retry fits the episode ceiling, given the `episode_retries` this model
    /// call has already made across its routes. 0 leaves the ceiling off.
    pub fn allows_episode(&self, episode_retries: u32) -> bool {
        self.max_episode_retries == 0 || episode_retries < self.max_episode_retries
    }

    /// `base_delay_ms * 2^(attempt-1)`, saturating, capped at `max_delay_ms`.
    pub fn delay_ms(&self, attempt: u32) -> u64 {
        let factor = 2u64.saturating_pow(attempt.saturating_sub(1));
        self.base_delay_ms
            .saturating_mul(factor)
            .min(self.max_delay_ms)
    }
}

/// A provider request that failed. Its `Display` is the message the user sees.
#[derive(Debug)]
pub struct ProviderError {
    pub code: FailureCode,
    pub message: String,
    /// The provider's wait, from a `retry-after` header or the error body, when it gave one.
    pub retry_after: Option<Duration>,
    /// The provider sent `x-should-retry: false`: the request is final on every route.
    pub no_retry: bool,
}

impl ProviderError {
    pub fn is_retryable(&self) -> bool {
        !self.no_retry && self.code.is_retryable()
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderError {}

/// The retry wait for `delay_ms`, jittered by `rand01` (a uniform sample in
/// `[0, 1]`; `0.5` is the identity); pure so tests stay deterministic.
#[must_use]
pub fn jittered_delay_ms(delay_ms: u64, rand01: f64, jitter_percent: u32) -> u64 {
    let rand01 = rand01.clamp(0.0, 1.0);
    let fraction = f64::from(jitter_percent.min(100)) / 100.0;
    let factor = 1.0 + fraction * (2.0 * rand01 - 1.0);
    ((delay_ms as f64) * factor).round() as u64
}

/// One uniform sample in `[0, 1]` for [`jittered_delay_ms`]: a time-seeded
/// xorshift step (uniformity is not security here, only spread).
pub fn retry_jitter_rand01() -> f64 {
    static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::from(duration.subsec_nanos()) ^ (duration.as_secs() << 32)
        });
    let mut x = nanos ^ count.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    (x % 10_000) as f64 / 10_000.0
}

/// The wait before retry `attempt`: the provider's `retry-after` when it gave one, else the policy's
/// backoff spread by `jitter_percent` and then capped; a retry-after wait is capped and not spread.
pub fn delay_before(policy: &RetryPolicy, attempt: u32, retry_after: Option<Duration>) -> Duration {
    let millis = match retry_after {
        Some(wait) => u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
        None => jittered_delay_ms(
            policy.delay_ms(attempt),
            retry_jitter_rand01(),
            policy.jitter_percent,
        ),
    };
    Duration::from_millis(millis.min(policy.max_delay_ms))
}

/// Whether the provider sent `x-should-retry: false`, which refuses a retry whatever the status.
pub fn should_retry_refused(headers: &HeaderMap) -> bool {
    headers
        .get("x-should-retry")
        .and_then(|value| value.to_str().ok())
        == Some("false")
}

/// The error for a provider that answered with a non-success `status`. The body decides the code
/// when the status alone cannot name it, see `classify_status`.
pub fn status_error(
    model_id: &str,
    status: reqwest::StatusCode,
    headers: &HeaderMap,
    body: &str,
) -> anyhow::Error {
    let mut code = classify_status(status.as_u16(), body);
    if code == FailureCode::Rejected
        && let Some(transient) = transient_code(body)
    {
        code = transient;
    }
    // A context-overflow answer must carry overflow wording in its suffix: the carried-reply
    // path has no typed code, so chat.rs reads the formatted text. When the typed code is
    // ContextWindowExceeded, signal wording replaces even a recognized excerpt (which may
    // lack an overflow marker). A credit outage carries its wording and the next step first,
    // then the provider's excerpt; otherwise the excerpt wins, then signal wording.
    let wording = signal_wording(code, status, body);
    let suffix = if code == FailureCode::ContextWindowExceeded {
        wording.map(str::to_owned)
    } else if is_credit_answer(status, body) {
        Some(credit_suffix(sanitized_excerpt(body)))
    } else {
        sanitized_excerpt(body).or_else(|| wording.map(str::to_owned))
    };
    let message = match suffix {
        Some(suffix) => format!("model '{model_id}' request failed (HTTP {status}): {suffix}"),
        None => format!("model '{model_id}' request failed (HTTP {status}):"),
    };
    ProviderError {
        code,
        message,
        retry_after: retry_after(headers).or_else(|| retry_after_body(body)),
        no_retry: should_retry_refused(headers),
    }
    .into()
}

/// One line of `value`: control characters (including newlines and tabs) become spaces, the result
/// is trimmed and cut to at most `max_chars` characters. Cutting by `chars()` keeps a multi-byte
/// character whole, so a long Unicode message cannot panic or split a character.
fn single_line_excerpt(value: &str, max_chars: usize) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>()
        .trim()
        .chars()
        .take(max_chars)
        .collect()
}

/// The credit wording a 402 or a credit-worded body carries. The readers match it as text:
/// `FailureCode::names_credit_outage` and the revive hold in `frank-daemon`.
const OUT_OF_CREDIT: &str = "out of credit";

/// The suffix of a credit outage: the credit wording, the next step, then the provider's own excerpt
/// when it sent one.
fn credit_suffix(excerpt: Option<String>) -> String {
    let next = format!("{OUT_OF_CREDIT}: top up the account, or switch the model with /model");
    match excerpt {
        Some(excerpt) => format!("{next}. The provider said: {excerpt}"),
        None => next,
    }
}

/// Whether the answer is a credit outage by the base's own test: a 402, or a body that names
/// credit balance or out of credit. A bare Quota code is not one (a 403 `Insufficient quota`).
fn is_credit_answer(status: reqwest::StatusCode, body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    status.as_u16() == 402 || lower.contains("credit balance") || lower.contains(OUT_OF_CREDIT)
}

/// Canonical signal wording for the parsers that read only the formatted error chain
/// (daemon revive's credit/capacity checks, accounts' credential check, chat's
/// overflow_body fallback when no typed code survives). Derived from the typed `code`
/// and the classified wording markers, never from raw body text, so a sanitized-away
/// body still carries the words those decisions key on. "prompt is too long" is an
/// OVERFLOW_MARKERS entry (failure.rs) and not a QUOTA_MARKERS entry, so overflow_body
/// reads it as overflow and never as quota.
fn signal_wording(
    code: FailureCode,
    status: reqwest::StatusCode,
    body: &str,
) -> Option<&'static str> {
    // Credit wording or a 402 first, as the old raw text read: a quota-worded 429 with no
    // credit marker was a capacity answer, not a credit outage, because 429 matched first.
    if is_credit_answer(status, body) {
        return Some(OUT_OF_CREDIT);
    }
    let lower = body.to_ascii_lowercase();
    if status.as_u16() == 429 || lower.contains("at capacity") || lower.contains("overloaded") {
        return Some("at capacity");
    }
    if code == FailureCode::ContextWindowExceeded {
        return Some("prompt is too long");
    }
    if code == FailureCode::Quota {
        return Some(OUT_OF_CREDIT);
    }
    if lower.contains("invalid api key")
        || lower.contains("incorrect api key")
        || lower.contains("invalid x-api-key")
        || lower.contains("invalid_api_key")
        || lower.contains("authentication_error")
        || lower.contains("permission_error")
    {
        return Some("invalid api key");
    }
    None
}

fn error_field<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    name: &str,
) -> Option<&'a str> {
    object.get(name).and_then(serde_json::Value::as_str)
}

/// The excerpt of a provider error body worth showing: only the `type`, `code` and `message` of the
/// recognized error envelope, each single-line and bounded. A body that is not JSON, is not an
/// object, or carries no `message` in its envelope yields `None`, so the caller shows the status
/// alone and no other body text (a credential or unrelated field in the envelope) can reach the
/// message. The nested `error` object (OpenAI, Anthropic) is read first, then the top level.
fn sanitized_excerpt(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let object = value.as_object()?;
    let nested = object.get("error").and_then(serde_json::Value::as_object);
    let envelope = [nested, Some(object)]
        .into_iter()
        .flatten()
        .find(|candidate| error_field(*candidate, "message").is_some())?;
    let message = single_line_excerpt(error_field(envelope, "message")?, 240);
    if message.is_empty() {
        return None;
    }
    let kind = error_field(envelope, "type")
        .map(|kind| single_line_excerpt(kind, 64))
        .filter(|kind| !kind.is_empty());
    let code = match envelope.get("code") {
        Some(serde_json::Value::String(code)) => {
            Some(single_line_excerpt(code, 64)).filter(|code| !code.is_empty())
        }
        Some(serde_json::Value::Number(code)) => Some(code.to_string()),
        _ => None,
    };
    Some(match (kind, code) {
        (Some(kind), Some(code)) => format!("{kind} ({code}): {message}"),
        (Some(kind), None) => format!("{kind}: {message}"),
        (None, Some(code)) => format!("{code}: {message}"),
        (None, None) => message,
    })
}

/// The text of a non-2xx body, read up to `max_bytes`: a longer body is cut there, so an endpoint that
/// keeps sending cannot grow the process. The stream's `httpStreamEventMaxBytes` is the ceiling.
pub async fn error_body(
    response: &mut reqwest::Response,
    max_bytes: usize,
) -> Result<String, reqwest::Error> {
    let mut body = Vec::new();
    while body.len() < max_bytes {
        let Some(chunk) = response.chunk().await? else {
            break;
        };
        let room = max_bytes - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// The error for a request that got no response: a connection, timeout or body failure.
pub fn transport_error(error: reqwest::Error) -> anyhow::Error {
    ProviderError {
        code: FailureCode::Transport,
        message: format!("{:#}", anyhow::Error::new(error)),
        retry_after: None,
        no_retry: false,
    }
    .into()
}

/// The account failure of a refused login: the token endpoint refused the refresh, so the account is
/// unusable until it signs in again. It is non-retryable, and the route moves to the next account.
pub fn credential_error(source: anyhow::Error) -> anyhow::Error {
    ProviderError {
        code: FailureCode::CredentialRefused,
        message: format!("{source:#}"),
        retry_after: None,
        no_retry: false,
    }
    .into()
}

/// The error for a provider that sent no response headers within the idle budget. It is retryable,
/// like a transport failure, because a stalled provider often answers the next attempt.
pub fn header_timeout(model_id: &str, budget_ms: u64) -> anyhow::Error {
    ProviderError {
        code: FailureCode::Timeout,
        message: format!(
            "model '{model_id}' sent no response headers for {budget_ms} ms; raise httpIdleTimeoutMs, or set it to 0 to disable the idle timeout"
        ),
        retry_after: None,
        no_retry: false,
    }
    .into()
}

/// The error for a reply that showed no content within its first-token budget. It is not retried on
/// the same model: the model stalled, so the route falls to its next step at once. The cause is the
/// one word the usage and route records keep: `first_token_timeout`.
pub fn first_token_timeout(model_id: &str, budget_ms: u64) -> anyhow::Error {
    ProviderError {
        code: FailureCode::FirstTokenTimeout,
        message: format!(
            "first_token_timeout model '{model_id}' showed no first token in {budget_ms} ms; raise firstTokenTimeoutMs, or set it to 0 to disable the deadline"
        ),
        retry_after: None,
        no_retry: false,
    }
    .into()
}

/// Awaits a send until its response headers arrive, failing with `header_timeout` when the idle
/// budget runs out first. A budget of 0 waits without a deadline.
pub async fn until_headers<F: std::future::Future>(
    idle: IdleTimeout,
    model_id: &str,
    send: F,
) -> anyhow::Result<F::Output> {
    bounded(&idle.wait(), model_id, send)
        .await
        .map_err(|_| header_timeout(model_id, idle.millis()))
}

/// The provider's wait: `retry-after-ms` in milliseconds when it sent one, else `retry-after` in
/// seconds, either a decimal, else `retry-after` as an IMF-fixdate. A value that is negative, not
/// finite or not a number is skipped. A date at or before now is a past wait, so it yields `None`
/// the same as a garbage value: zero would be an immediate retry. `delay_before` caps the wait at
/// `retry.maxAgentDelayMs`.
pub fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    retry_after_at(headers, frank_types::now_ms())
}

/// `retry_after` with the clock passed in, so a test can fix `now`.
pub fn retry_after_at(headers: &HeaderMap, now_ms: u64) -> Option<Duration> {
    let wait = |name: &str, seconds_per_unit: f64| {
        let value = headers
            .get(name)?
            .to_str()
            .ok()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| *value > 0.0)?;
        Duration::try_from_secs_f64(value * seconds_per_unit).ok()
    };
    wait("retry-after-ms", 0.001)
        .or_else(|| wait("retry-after", 1.0))
        .or_else(|| retry_after_date(headers, now_ms))
}

/// The phrases that introduce a wait in an error's text.
const WAIT_PHRASES: [&str; 4] = ["try again in", "retry in", "retry after", "resets in"];

/// The units a written wait may use, each with its length in seconds.
const WAIT_UNITS: [(&str, f64); 17] = [
    ("ms", 0.001),
    ("s", 1.0),
    ("sec", 1.0),
    ("secs", 1.0),
    ("second", 1.0),
    ("seconds", 1.0),
    ("m", 60.0),
    ("min", 60.0),
    ("mins", 60.0),
    ("minute", 60.0),
    ("minutes", 60.0),
    ("h", 3600.0),
    ("hour", 3600.0),
    ("hours", 3600.0),
    ("d", 86400.0),
    ("day", 86400.0),
    ("days", 86400.0),
];

/// The wait an error body names: Google's `retryDelay`, else its `quotaResetDelay`, wherever they
/// sit in the JSON, else the first duration that follows one of `WAIT_PHRASES`.
fn retry_after_body(body: &str) -> Option<Duration> {
    let structured = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            ["retryDelay", "quotaResetDelay"]
                .into_iter()
                .find_map(|key| keyed_wait(&value, key))
        });
    structured.or_else(|| {
        let bytes = body.as_bytes();
        (0..bytes.len()).find_map(|start| {
            WAIT_PHRASES.iter().find_map(|phrase| {
                let end = start + phrase.len();
                bytes
                    .get(start..end)?
                    .eq_ignore_ascii_case(phrase.as_bytes())
                    .then(|| leading_duration(&body[end..]))?
            })
        })
    })
}

/// The first duration held by a string under `key`, at any depth of `value`.
fn keyed_wait(value: &serde_json::Value, key: &str) -> Option<Duration> {
    match value {
        serde_json::Value::Object(object) => object
            .get(key)
            .and_then(serde_json::Value::as_str)
            .and_then(leading_duration)
            .or_else(|| object.values().find_map(|child| keyed_wait(child, key))),
        serde_json::Value::Array(items) => items.iter().find_map(|child| keyed_wait(child, key)),
        _ => None,
    }
}

/// The duration `text` starts with: number and unit parts written together or separated by a
/// space, such as `1m30s`, `3h 20m`, `1 minute 30 seconds` or `5 seconds`. A part joined with no
/// space that has no unit or an unknown one voids the whole duration, and so does a zero total,
/// which would be an immediate retry. After a space, only another number and known unit continues
/// the sum; anything else ends the duration with the sum so far.
fn leading_duration(text: &str) -> Option<Duration> {
    let mut rest = text.trim_start();
    let (first, after) = duration_part(rest)?;
    let mut seconds = first;
    rest = after;
    loop {
        // A single space starts another part; what follows a space ends the duration when it is
        // not a number and a known unit, while a part joined with no space must be valid.
        let (separated, next) = match rest.strip_prefix(' ') {
            Some(next) => (true, next),
            None => (false, rest),
        };
        match duration_part(next) {
            Some((part, after)) => {
                seconds += part;
                rest = after;
            }
            None if separated => break,
            None if next.starts_with(|ch: char| ch.is_ascii_digit()) => return None,
            None => break,
        }
    }
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|wait| !wait.is_zero())
}

/// One number and unit part at the start of `text`, in seconds, and what follows it. A space
/// between the number and its unit is allowed, as in `5 seconds`.
fn duration_part(text: &str) -> Option<(f64, &str)> {
    if !text.starts_with(|ch: char| ch.is_ascii_digit()) {
        return None;
    }
    let digits = text
        .find(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .unwrap_or(text.len());
    let (number, after) = text.split_at(digits);
    let after = after.strip_prefix(' ').unwrap_or(after);
    let letters = after
        .find(|ch: char| !ch.is_ascii_alphabetic())
        .unwrap_or(after.len());
    let (unit, after) = after.split_at(letters);
    let (_, scale) = WAIT_UNITS
        .iter()
        .find(|(name, _)| unit.eq_ignore_ascii_case(name))?;
    Some((number.parse::<f64>().ok()? * scale, after))
}

/// The rate-limit headers of a response, as a compact JSON object of header name to value: the
/// `anthropic-ratelimit-*` and `x-ratelimit-*` headers and `retry-after`. `None` when none is sent.
pub fn rate_limit_headers(headers: &HeaderMap) -> Option<String> {
    let map: serde_json::Map<String, serde_json::Value> = headers
        .iter()
        .filter(|(name, _)| {
            let name = name.as_str();
            name.starts_with("anthropic-ratelimit-")
                || name.starts_with("x-ratelimit-")
                || name == "retry-after"
        })
        .filter_map(|(name, value)| {
            let value = value.to_str().ok()?;
            Some((name.as_str().to_owned(), value.into()))
        })
        .collect();
    (!map.is_empty()).then(|| serde_json::Value::Object(map).to_string())
}

/// The wait until an IMF-fixdate `retry-after`, such as `Wed, 21 Oct 2026 07:28:00 GMT`. chrono
/// rejects a weekday that disagrees with the date. Its RFC 2822 parser reads `GMT` and numeric
/// offsets such as `+0000`.
fn retry_after_date(headers: &HeaderMap, now_ms: u64) -> Option<Duration> {
    let value = headers.get("retry-after")?.to_str().ok()?;
    let until = chrono::DateTime::parse_from_rfc2822(value.trim())
        .ok()?
        .timestamp_millis();
    let until = u64::try_from(until).ok()?;
    until
        .checked_sub(now_ms)
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
}
