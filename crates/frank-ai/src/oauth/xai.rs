//! The xAI (Grok) device-code login and its refresh: the device POST, the poll with `slow_down`, the expiry deadline,
//! the https-only verification URI check, and a refresh that keeps the previous refresh token when
//! the response omits one. The bodies are form-encoded, and a refresh carries no scope, because
//! xAI's refresh grant takes none. Error messages carry the HTTP status and never the response
//! body, because a body can hold a token.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::Url;
use reqwest::header::ACCEPT;
use serde_json::{Map, Value};

use super::claude::{Exchanged, Refreshed};
use super::config::LoginConfig;
use super::store::StoredLogin;

/// RFC 8628 names the device grant.
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// A token lives this long when its response carries no `expires_in`.
const DEFAULT_EXPIRES_IN: Duration = Duration::from_secs(3600);
/// RFC 8628's `slow_down`: every poll waits this much longer than the last.
const SLOW_DOWN_BUMP: Duration = Duration::from_secs(5);
/// The shortest wait between polls, whatever the response asks for.
const MIN_INTERVAL: Duration = Duration::from_secs(1);
const EXPIRED: &str = "xAI device code expired; sign in again";

/// What the user has to do at the device page: the page to open and the code to enter there.
pub struct DevicePrompt {
    pub url: String,
    pub user_code: String,
}

/// Runs the device flow: asks for a code, hands it to `on_prompt`, and polls until the token arrives
/// or the code expires. The account fields are `None`, because the device response names no account.
pub async fn login(
    client: &reqwest::Client,
    config: &LoginConfig,
    on_prompt: &mut (dyn FnMut(&DevicePrompt) + Send),
) -> Result<Exchanged> {
    let (poll_interval_secs, device_timeout_secs) = config.device()?;
    let device = post_form(
        client,
        &device_url(&config.token_url)?,
        &[
            ("client_id", config.client_id.as_str()),
            ("scope", config.scope.as_str()),
        ],
        "device authorization",
    )
    .await?;
    if !device.ok() {
        return Err(device.failed("device authorization"));
    }
    let body = device.body("device authorization")?;
    let device_code = required(body, "device_code")?;
    let user_code = required(body, "user_code")?;
    if !user_code
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        bail!("the xAI device response has a malformed user_code");
    }
    let url = verification_uri(&required(body, "verification_uri")?)?;
    let expiry = seconds(body.get("expires_in"), "expires_in")?;
    let mut wait =
        interval(body).unwrap_or_else(|| Duration::from_secs(poll_interval_secs).max(MIN_INTERVAL));
    let cap = Duration::from_secs(device_timeout_secs);
    let lifetime = if cap.is_zero() {
        expiry
    } else {
        expiry.min(cap)
    };
    let deadline = Instant::now()
        .checked_add(lifetime)
        .ok_or_else(|| anyhow!("the xAI response has an unusable expires_in"))?;
    on_prompt(&DevicePrompt { url, user_code });

    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("{EXPIRED}");
        }
        tokio::time::sleep(left.min(wait)).await;
        if Instant::now() >= deadline {
            bail!("{EXPIRED}");
        }
        let token = post_form(
            client,
            &config.token_url,
            &[
                ("grant_type", DEVICE_GRANT),
                ("client_id", config.client_id.as_str()),
                ("device_code", device_code.as_str()),
            ],
            "device token polling",
        )
        .await?;
        if token.ok() {
            return exchanged(token.body("device token polling")?);
        }
        let body = token.body("device token polling")?;
        match body.get("error").and_then(Value::as_str) {
            Some("authorization_pending") => {}
            Some("slow_down") => {
                wait += SLOW_DOWN_BUMP;
                if let Some(next) = interval(body) {
                    wait = wait.max(next);
                }
            }
            Some("access_denied" | "authorization_denied") => {
                bail!("xAI device authorization was denied");
            }
            Some("expired_token") => bail!("{EXPIRED}"),
            _ => return Err(token.failed("device token polling")),
        }
    }
}

/// Refreshes the login's access token. The request carries no scope, because xAI's refresh takes
/// none, and a response without a refresh token keeps the stored one.
pub async fn refresh(client: &reqwest::Client, login: &StoredLogin) -> Result<Refreshed> {
    let stored = login
        .refresh_token
        .as_deref()
        .with_context(|| format!("the login for {} has no refresh token", login.label))?;
    let reply = post_form(
        client,
        &login.token_url,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", login.client_id.as_str()),
            ("refresh_token", stored),
        ],
        "token refresh",
    )
    .await?;
    if !reply.ok() {
        let error = reply.failed("token refresh");
        // A refused login is an account failure; any other refresh failure stays a plain error.
        return Err(match reply.status.as_u16() {
            400 | 401 | 403 => crate::retry::credential_error(error),
            _ => error,
        });
    }
    let (access_token, refresh_token, expires_in) =
        tokens(reply.body("token refresh")?, Some(stored))?;
    Ok(Refreshed {
        access_token,
        refresh_token,
        expires_in,
        account_id: None,
    })
}

/// One answer from the token endpoint: its status and, when the body was a JSON object, that object.
struct Reply {
    status: reqwest::StatusCode,
    body: Option<Map<String, Value>>,
}

impl Reply {
    fn ok(&self) -> bool {
        self.status.is_success()
    }

    /// The parsed body, or the status when the body is not the JSON object both grants answer with.
    fn body(&self, what: &str) -> Result<&Map<String, Value>> {
        self.body
            .as_ref()
            .with_context(|| format!("xAI {what} returned invalid JSON (HTTP {})", self.status))
    }

    /// The terminal failure for a status. The body is never quoted, because it can hold a token.
    fn failed(&self, what: &str) -> anyhow::Error {
        anyhow!("xAI {what} failed: HTTP {}", self.status)
    }
}

async fn post_form(
    client: &reqwest::Client,
    url: &str,
    fields: &[(&str, &str)],
    what: &str,
) -> Result<Reply> {
    let response = client
        .post(url)
        .header(ACCEPT, "application/json")
        .form(fields)
        .send()
        .await
        .map_err(crate::retry::transport_error)
        .with_context(|| format!("xAI {what} request failed"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .with_context(|| format!("xAI {what} response could not be read"))?;
    let body = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    };
    Ok(Reply { status, body })
}

fn exchanged(body: &Map<String, Value>) -> Result<Exchanged> {
    let (access_token, refresh_token, expires_in) = tokens(body, None)?;
    Ok(Exchanged {
        access_token,
        refresh_token,
        expires_in,
        account_email: None,
        account_uuid: None,
        account_id: None,
    })
}

/// The tokens both grants answer with. A first login must get a refresh token; a refresh keeps the
/// stored one when the response omits it, which xAI's does.
fn tokens(
    body: &Map<String, Value>,
    previous: Option<&str>,
) -> Result<(String, Option<String>, u64)> {
    let access_token = required(body, "access_token")?;
    let refresh_token = match body.get("refresh_token") {
        Some(_) => required(body, "refresh_token")?,
        None => match previous {
            Some(token) => token.to_owned(),
            None => bail!("the xAI response has no refresh_token"),
        },
    };
    let expires_in = match body.get("expires_in") {
        Some(value) => seconds(Some(value), "expires_in")?,
        None => DEFAULT_EXPIRES_IN,
    };
    Ok((access_token, Some(refresh_token), expires_in.as_secs()))
}

/// A field the flow cannot run without: a non-blank string.
fn required(body: &Map<String, Value>, field: &str) -> Result<String> {
    body.get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .with_context(|| format!("the xAI response has no {field}"))
}

/// A positive second count from a response. `expires_in` and `interval` are JSON numbers.
fn seconds(value: Option<&Value>, field: &str) -> Result<Duration> {
    let count =
        positive(value).with_context(|| format!("the xAI response has no positive {field}"))?;
    Duration::try_from_secs_f64(count)
        .map_err(|_| anyhow!("the xAI response has an unusable {field}"))
}

fn positive(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|count| count.is_finite() && *count > 0.0)
}

/// The response's poll interval, at least `MIN_INTERVAL`, when it carries one.
fn interval(body: &Map<String, Value>) -> Option<Duration> {
    positive(body.get("interval"))
        .and_then(|count| Duration::try_from_secs_f64(count).ok())
        .map(|wait| wait.max(MIN_INTERVAL))
}

/// The device page the user opens: https only, with no username, no password and no control
/// characters, so a hostile response cannot send the code somewhere else.
fn verification_uri(raw: &str) -> Result<String> {
    let url = Url::parse(raw)
        .with_context(|| "the xAI device response has an unusable verification_uri")?;
    let untrusted = url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || raw
            .chars()
            .any(|c| c <= '\u{20}' || ('\u{7f}'..='\u{9f}').contains(&c));
    if untrusted {
        bail!("the xAI device response has an untrusted verification_uri");
    }
    Ok(url.to_string())
}

/// The device endpoint sits beside the token endpoint: `…/token` becomes `…/device/code`.
fn device_url(token_url: &str) -> Result<String> {
    let base = token_url.strip_suffix("/token").with_context(|| {
        format!("the xAI setting login.xai.tokenUrl {token_url:?} must end in /token to find its device endpoint")
    })?;
    Ok(format!("{base}/device/code"))
}

