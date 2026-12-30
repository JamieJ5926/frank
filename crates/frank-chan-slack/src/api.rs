//! Slack Web API calls: the connection URL for Socket Mode, and posting and editing messages.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::StatusCode;
use reqwest::header::RETRY_AFTER;
use serde_json::{Value, json};

/// A 429 reply that named how long to wait, in its `Retry-After` header (whole seconds).
#[derive(Debug)]
pub struct RateLimited(pub Duration);

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rate limited, retry after {}s", self.0.as_secs())
    }
}

impl std::error::Error for RateLimited {}

pub struct Api {
    base: String,
    http: reqwest::Client,
}

impl Api {
    /// `timeout` bounds each Web API request, so a Slack that never answers cannot hang a send.
    pub fn new(base: String, timeout: Duration) -> Result<Self> {
        Ok(Self {
            base,
            http: reqwest::Client::builder()
                .timeout(timeout)
                .build()
                .context("building the Slack HTTP client")?,
        })
    }

    /// Socket Mode's websocket URL, from `apps.connections.open` with the app token.
    pub async fn open_connection(&self, app_token: &str) -> Result<String> {
        let reply = self
            .call("apps.connections.open", app_token, json!({}))
            .await?;
        string_field("apps.connections.open", &reply, "url")
    }

    pub async fn post_message(
        &self,
        bot_token: &str,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String> {
        let mut body = json!({"channel": channel, "text": text});
        if let Some(ts) = thread_ts {
            body["thread_ts"] = json!(ts);
        }
        let reply = self.call("chat.postMessage", bot_token, body).await?;
        string_field("chat.postMessage", &reply, "ts")
    }

    pub async fn update(
        &self,
        bot_token: &str,
        channel: &str,
        ts: &str,
        text: &str,
    ) -> Result<String> {
        let reply = self
            .call(
                "chat.update",
                bot_token,
                json!({"channel": channel, "ts": ts, "text": text}),
            )
            .await?;
        string_field("chat.update", &reply, "ts")
    }

    /// Every error this returns passes through `redact`, whether it came from the transport, the
    /// reply body or Slack's error field: the bearer token is in the request URL on some transport
    /// errors, and in Slack's free text on others. `RateLimited` carries no text, so it is kept
    /// whole for the caller to downcast.
    async fn call(&self, method: &str, bearer: &str, body: Value) -> Result<Value> {
        self.exchange(method, bearer, body).await.map_err(|err| {
            match err.downcast::<RateLimited>() {
                Ok(limited) => limited.into(),
                Err(err) => anyhow!(redact(&format!("{err:#}"), bearer)),
            }
        })
    }

    /// Slack answers a failed call with HTTP 200 and `"ok": false`, so both the status and the
    /// `ok` flag are checked.
    async fn exchange(&self, method: &str, bearer: &str, body: Value) -> Result<Value> {
        let reply = self
            .http
            .post(format!("{}/{}", self.base, method))
            .bearer_auth(bearer)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("{method}: request failed"))?;
        let status = reply.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let seconds = reply
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok());
            if let Some(seconds) = seconds {
                return Err(RateLimited(Duration::from_secs(seconds)).into());
            }
        }
        if !status.is_success() {
            bail!("{method}: HTTP {status}");
        }
        let value: Value = reply
            .json()
            .await
            .with_context(|| format!("{method}: reply is not JSON"))?;
        if value["ok"] != true {
            let error = value["error"].as_str().unwrap_or("no error field");
            bail!("{method}: {error}");
        }
        Ok(value)
    }
}

/// Escapes `&`, `<` and `>` so that the model's text cannot form Slack control sequences such as
/// `<!channel>`, `<!everyone>` or `<@U…>`. Slack requires this escaping for mrkdwn text in
/// `chat.postMessage` and `chat.update`. `&` is escaped first so the entities added for `<` and `>`
/// are not escaped again.
pub(crate) fn escape_mrkdwn(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn redact(text: &str, token: &str) -> String {
    text.replace(token, "[redacted]")
}

fn string_field(method: &str, reply: &Value, key: &str) -> Result<String> {
    reply[key]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("{method}: reply has no {key} string"))
}
