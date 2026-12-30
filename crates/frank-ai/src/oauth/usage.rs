//! The provider usage endpoints this module reads: Claude's subscription usage (the five-hour and
//! seven-day windows of one OAuth login), xAI's Grok billing (weekly credits and monthly quota),
//! ChatGPT's rate limits, and OpenCode Go's usage (rolling, weekly and monthly windows of one key).
//! Error messages carry the HTTP status and never the response body.

use std::sync::RwLock;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use frank_types::QuotaWindow;
use reqwest::header::ACCEPT;
use serde_json::Value;

/// The usage GET timeout, set once per process from `accounts.usageTimeoutSecs` (`configure`).
static TIMEOUT: RwLock<Option<Duration>> = RwLock::new(None);

/// Sets the usage GET timeout for this process. The caller is the settings load. A second call
/// replaces the first.
pub fn configure(timeout: Duration) {
    *TIMEOUT.write().unwrap_or_else(|e| e.into_inner()) = Some(timeout);
}

fn request_timeout() -> Duration {
    TIMEOUT
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .expect("usage request timeout is configured at settings load (accounts.usageTimeoutSecs)")
}

const WINDOWS: [&str; 2] = ["five_hour", "seven_day"];

/// The OpenCode Go usage body's keys and the window ids they store under, in report order.
const OPENCODE_WINDOWS: [(&str, &str); 3] = [
    ("rolling", "opencode_rolling"),
    ("weekly", "opencode_weekly"),
    ("monthly", "opencode_monthly"),
];

/// Windows the body reports with a numeric `utilization`, in the order of `WINDOWS`. A window
/// that is null or has no numeric `utilization` is skipped.
pub fn parse_claude_usage(body: &str, now_ms: i64) -> Result<Vec<QuotaWindow>> {
    let value: Value = serde_json::from_str(body).context("claude usage response was not JSON")?;
    Ok(WINDOWS
        .iter()
        .filter_map(|id| window(&value, id, now_ms))
        .collect())
}

fn window(value: &Value, id: &str, now_ms: i64) -> Option<QuotaWindow> {
    let window = value.get(id)?;
    let percent = window.get("utilization")?.as_f64()?;
    let resets_at_ms = window
        .get("resets_at")
        .and_then(Value::as_str)
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|stamp| stamp.timestamp_millis());
    let used_percent = if resets_at_ms.is_some_and(|reset| reset <= now_ms) {
        0.0
    } else {
        percent
    };
    Some(QuotaWindow {
        id: id.to_owned(),
        used_percent,
        resets_at_ms,
    })
}

/// GET `{base_url}/usage` with the login's access token, then parse the body. `base_url` comes
/// from `accounts.usageBaseUrl`; one trailing `/` is trimmed. `beta` is the `anthropic-beta` token
/// the endpoint needs for an OAuth token, from `accounts.usageBeta`. The request ends after
/// `accounts.usageTimeoutSecs` (`configure`), so one stalled account does not hold the poll. A
/// failed request is not retried.
pub async fn fetch_claude_usage(
    base_url: &str,
    access_token: &str,
    beta: &str,
    now_ms: i64,
) -> Result<Vec<QuotaWindow>> {
    let base = base_url.strip_suffix('/').unwrap_or(base_url);
    let response = crate::endpoint::client()
        .get(format!("{base}/usage"))
        .timeout(request_timeout())
        .bearer_auth(access_token)
        .header("anthropic-beta", beta)
        .header(ACCEPT, "application/json")
        .send()
        .await
        .context("claude usage request failed")?;
    let status = response.status();
    if !status.is_success() {
        bail!("claude usage failed: HTTP {status}");
    }
    let text = response
        .text()
        .await
        .context("claude usage response could not be read")?;
    parse_claude_usage(&text, now_ms)
}

/// The windows of the ChatGPT body's `rate_limit`: `primary_window`, then `secondary_window` when it
/// is not null. A window with no numeric `used_percent`, no `limit_window_seconds`, or neither
/// `reset_at` nor `reset_after_seconds` is skipped. The id is `five_hour` for 18000 seconds,
/// `seven_day` for 604800, and `{seconds}s` for any other length. A reset is `reset_at` in epoch
/// seconds, else `now_ms` plus `reset_after_seconds`.
pub fn parse_chatgpt_usage(body: &str, now_ms: i64) -> Result<Vec<QuotaWindow>> {
    let value: Value = serde_json::from_str(body).context("chatgpt usage response was not JSON")?;
    let rate_limit = value.get("rate_limit");
    Ok(["primary_window", "secondary_window"]
        .iter()
        .filter_map(|key| chatgpt_window(rate_limit?.get(key)?, now_ms))
        .collect())
}

fn chatgpt_window(window: &Value, now_ms: i64) -> Option<QuotaWindow> {
    let used_percent = window.get("used_percent")?.as_f64()?;
    let seconds = window.get("limit_window_seconds")?.as_i64()?;
    let resets_at_ms = match window.get("reset_at").and_then(Value::as_i64) {
        Some(reset_at) => reset_at.saturating_mul(1000),
        None => {
            let after = window.get("reset_after_seconds")?.as_i64()?;
            now_ms.saturating_add(after.saturating_mul(1000))
        }
    };
    let id = match seconds {
        18_000 => "five_hour".to_owned(),
        604_800 => "seven_day".to_owned(),
        other => format!("{other}s"),
    };
    Some(QuotaWindow {
        id,
        used_percent,
        resets_at_ms: Some(resets_at_ms),
    })
}

/// GET `url` with the login's access token and account id, then parse the body. `url` comes from
/// `accounts.chatgptUsageUrl`. The request ends after `accounts.usageTimeoutSecs` (`configure`). A
/// failed request is not retried.
pub async fn fetch_chatgpt_usage(
    url: &str,
    access_token: &str,
    account_id: &str,
    now_ms: i64,
) -> Result<Vec<QuotaWindow>> {
    let response = crate::endpoint::client()
        .get(url)
        .timeout(request_timeout())
        .bearer_auth(access_token)
        .header("ChatGPT-Account-Id", account_id)
        .header("originator", "codex_cli_rs")
        .header(ACCEPT, "application/json")
        .send()
        .await
        .context("chatgpt usage request failed")?;
    let status = response.status();
    if !status.is_success() {
        bail!("chatgpt usage failed: HTTP {status}");
    }
    let text = response
        .text()
        .await
        .context("chatgpt usage response could not be read")?;
    parse_chatgpt_usage(&text, now_ms)
}

/// The windows of the OpenCode Go body's `usage` object, in the order of `OPENCODE_WINDOWS`. A window
/// that is missing or has no numeric `percent` is skipped. A `resetsAt` that has passed reads as 0 used.
pub fn parse_opencode_usage(body: &str, now_ms: i64) -> Result<Vec<QuotaWindow>> {
    let value: Value =
        serde_json::from_str(body).context("opencode usage response was not JSON")?;
    let Some(usage) = value.get("usage") else {
        bail!("opencode usage response has no usage object");
    };
    Ok(OPENCODE_WINDOWS
        .iter()
        .filter_map(|&(key, id)| opencode_window(usage.get(key)?, id, now_ms))
        .collect())
}

fn opencode_window(window: &Value, id: &str, now_ms: i64) -> Option<QuotaWindow> {
    let percent = window.get("percent")?.as_f64()?;
    let resets_at_ms = window
        .get("resetsAt")
        .and_then(Value::as_str)
        .and_then(rfc3339_ms);
    let used_percent = if resets_at_ms.is_some_and(|reset| reset <= now_ms) {
        0.0
    } else {
        percent
    };
    Some(QuotaWindow {
        id: id.to_owned(),
        used_percent,
        resets_at_ms,
    })
}

/// GET `url` with the account's OpenCode Go key, then parse the body. `url` comes from
/// `accounts.opencodeUsageUrl`. `None` is HTTP 403: the key has no OpenCode Go subscription. The
/// request ends after `accounts.usageTimeoutSecs` (`configure`). A failed request is not retried.
pub async fn fetch_opencode_usage(
    url: &str,
    key: &str,
    now_ms: i64,
) -> Result<Option<Vec<QuotaWindow>>> {
    let response = crate::endpoint::client()
        .get(url)
        .timeout(request_timeout())
        .bearer_auth(key)
        .header(ACCEPT, "application/json")
        .send()
        .await
        .context("opencode usage request failed")?;
    let status = response.status();
    if status == reqwest::StatusCode::FORBIDDEN {
        return Ok(None);
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        bail!("opencode usage failed: HTTP {status}: the key was refused");
    }
    if !status.is_success() {
        bail!("opencode usage failed: HTTP {status}");
    }
    let text = response
        .text()
        .await
        .context("opencode usage response could not be read")?;
    Ok(Some(parse_opencode_usage(&text, now_ms)?))
}

/// Endpoints of the Grok CLI billing proxy: the weekly `format=credits` URL, the monthly URL, and the
/// `X-XAI-Token-Auth` header value. All three come from `accounts.xaiUsage*` settings.
pub struct XaiEndpoints<'a> {
    pub credits_url: &'a str,
    pub monthly_url: &'a str,
    pub token_auth: &'a str,
}

/// The weekly SuperGrok credits window (`config.creditUsagePercent`), or None when the body lacks it.
pub fn parse_xai_credits(body: &str, now_ms: i64) -> Option<QuotaWindow> {
    let value: Value = serde_json::from_str(body).ok()?;
    let config = value.get("config")?;
    let percent = config.get("creditUsagePercent")?.as_f64()?;
    if !(0.0..=100.0).contains(&percent) {
        return None;
    }
    let resets_at_ms = rfc3339_ms(config.get("currentPeriod")?.get("end")?.as_str()?)?;
    Some(xai_window("xai_weekly", percent, resets_at_ms, now_ms))
}

/// The unified-billing monthly included quota (`config.used` of `config.monthlyLimit`), or None.
pub fn parse_xai_monthly(body: &str, now_ms: i64) -> Option<QuotaWindow> {
    let value: Value = serde_json::from_str(body).ok()?;
    let config = value.get("config")?;
    let limit = xai_amount(config.get("monthlyLimit")?)?;
    if limit <= 0.0 {
        return None;
    }
    let used = xai_amount(config.get("used")?)?;
    let resets_at_ms = rfc3339_ms(config.get("billingPeriodEnd")?.as_str()?)?;
    let percent = (used / limit * 100.0).clamp(0.0, 100.0);
    Some(xai_window("xai_monthly", percent, resets_at_ms, now_ms))
}

/// A monthly amount: a bare number, or the `{val: number}` object the billing proxy wraps it in.
fn xai_amount(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.get("val")?.as_f64())
}

fn rfc3339_ms(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|stamp| stamp.timestamp_millis())
}

fn xai_window(id: &str, percent: f64, resets_at_ms: i64, now_ms: i64) -> QuotaWindow {
    let used_percent = if resets_at_ms <= now_ms { 0.0 } else { percent };
    QuotaWindow {
        id: id.to_owned(),
        used_percent,
        resets_at_ms: Some(resets_at_ms),
    }
}

async fn xai_get(endpoints: &XaiEndpoints<'_>, url: &str, access_token: &str) -> Result<String> {
    let response = crate::endpoint::client()
        .get(url)
        .timeout(request_timeout())
        .bearer_auth(access_token)
        .header("X-XAI-Token-Auth", endpoints.token_auth)
        .header(ACCEPT, "application/json")
        .send()
        .await
        .context("xAI usage request failed")?;
    let status = response.status();
    if !status.is_success() {
        bail!("xAI usage failed: HTTP {status}");
    }
    response
        .text()
        .await
        .context("xAI usage response could not be read")
}

/// The weekly credits window if the credits endpoint reports one, else the monthly included quota.
pub async fn fetch_xai_usage(
    endpoints: &XaiEndpoints<'_>,
    access_token: &str,
    now_ms: i64,
) -> Result<Vec<QuotaWindow>> {
    let credits = xai_get(endpoints, endpoints.credits_url, access_token).await?;
    if let Some(window) = parse_xai_credits(&credits, now_ms) {
        return Ok(vec![window]);
    }
    let monthly = xai_get(endpoints, endpoints.monthly_url, access_token).await?;
    if let Some(window) = parse_xai_monthly(&monthly, now_ms) {
        return Ok(vec![window]);
    }
    bail!("xAI billing response has no usable usage")
}
