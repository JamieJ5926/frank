//! Telegram Bot API adapter for the channel layer.
//!
//! Config (`TelegramConfig`, camelCase keys, unknown keys refused):
//! - `apiBase`: default is the Telegram production host (see `default_api_base`). Must parse as an http or https URL.
//! - `pollTimeoutSecs`: default 30, at least 1. Sent as getUpdates `timeout`.
//! - `requestTimeoutSecs`: default 30, at least 1. The HTTP timeout of getMe, sendMessage, editMessageText and sendChatAction.
//! - `retryDelayMs`: default 1000, at least 1. Pause after a failed start, poll or delivery.
//! - `offsetPath`: required. The wiring passes `<chan.dir>/telegram-<account>-offset.json`.
//!
//! Endpoints, all `POST {apiBase}/bot<token>/<method>` with a JSON body: getMe, getUpdates
//! (`allowed_updates: ["message"]`), sendMessage, editMessageText, sendChatAction.
//!
//! Limits: a message is at most 4096 UTF-16 code units and is sent with `parse_mode` HTML; a
//! longer reply is split into several messages. HTTP 429 is returned as an error and is not
//! waited on. Attachments are not sent, and inbound non-text messages are not delivered.
//!
//! The offset moves only after delivery, so a crash hands the update out again; the router skips its
//! turn when the reply was already kept (docs/channels.md).
//!
//! Responses: a body over the account's `maxResponseBytes` (frank-chan-types, default 1048576) is
//! refused before it is decoded.
//!
//! Credential: `Account::credential` is an argv; its trimmed stdout is the bot token. The token
//! is never read from the environment or from config, and every error that leaves this crate has
//! the token replaced by `<redacted>`.
//!
//! Tests point `apiBase` at a fake Bot API on 127.0.0.1.

mod offset;
mod wire;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use frank_chan_types::{
    Account, Capabilities, ChanFuture, ChannelAdapter, ChannelId, InboundSink, MarkdownFlavour,
    OutboundMessage, Receipt, Thread,
};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_LENGTH: usize = 4096;
const LONG_POLL_GRACE_SECS: u64 = 15;

fn default_api_base() -> String {
    "https://api.telegram.org".to_owned()
}

fn default_poll_timeout_secs() -> u64 {
    30
}

fn default_request_timeout_secs() -> u64 {
    30
}

fn default_retry_delay_ms() -> u64 {
    1000
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TelegramConfig {
    #[serde(default = "default_api_base")]
    pub api_base: String,
    #[serde(default = "default_poll_timeout_secs")]
    pub poll_timeout_secs: u64,
    #[serde(default = "default_request_timeout_secs")]
    pub request_timeout_secs: u64,
    #[serde(default = "default_retry_delay_ms")]
    pub retry_delay_ms: u64,
    pub offset_path: PathBuf,
}

pub struct TelegramAdapter {
    id: ChannelId,
    caps: Capabilities,
    config: TelegramConfig,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct Envelope {
    ok: bool,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    description: Option<String>,
}

impl TelegramAdapter {
    pub fn new(mut config: TelegramConfig) -> Result<Self> {
        let base = reqwest::Url::parse(&config.api_base).context("apiBase is not a URL")?;
        if !matches!(base.scheme(), "http" | "https") {
            bail!("apiBase scheme must be http or https");
        }
        config.api_base = config.api_base.trim_end_matches('/').to_owned();
        if config.poll_timeout_secs < 1 {
            bail!("pollTimeoutSecs must be at least 1");
        }
        if config.request_timeout_secs < 1 {
            bail!("requestTimeoutSecs must be at least 1");
        }
        if config.retry_delay_ms < 1 {
            bail!("retryDelayMs must be at least 1");
        }
        Ok(Self {
            id: ChannelId::new("telegram")?,
            caps: Capabilities {
                edit: true,
                threads: true,
                markdown: MarkdownFlavour::TelegramHtml,
                max_length: MAX_LENGTH,
                typing: true,
                attachments: false,
            },
            config,
            // The token is in the URL path, so a redirect must not be followed: it would send the
            // token to the target host.
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }

    async fn call(
        &self,
        token: &str,
        max_response_bytes: usize,
        method: &str,
        body: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let url = format!("{}/bot{token}/{method}", self.config.api_base);
        let outcome: Result<Value> = async {
            let response = self
                .http
                .post(url)
                .json(&body)
                .timeout(timeout)
                .send()
                .await
                .map_err(|e| e.without_url())?;
            let status = response.status();
            let bytes = read_capped(response, max_response_bytes).await?;
            let envelope: Envelope =
                serde_json::from_slice(&bytes).context("telegram response is not an envelope")?;
            if !status.is_success() || !envelope.ok {
                let description = envelope.description.unwrap_or_else(|| status.to_string());
                bail!("telegram {method} failed: {description}");
            }
            Ok(envelope.result)
        }
        .await;
        outcome.map_err(|e| anyhow!(redact(token, format!("{e:#}"))))
    }

    async fn get_me(&self, token: &str, max_response_bytes: usize) -> Result<wire::BotIdentity> {
        let result = self
            .call(
                token,
                max_response_bytes,
                "getMe",
                json!({}),
                Duration::from_secs(self.config.request_timeout_secs),
            )
            .await?;
        serde_json::from_value(result).context("getMe result")
    }

    async fn get_updates(
        &self,
        token: &str,
        offset: i64,
        max_response_bytes: usize,
    ) -> Result<Vec<wire::Update>> {
        // One update per poll: a batch that passes maxResponseBytes is refused, and its offset never
        // advances, so a batch of several updates could wedge the poll. One update is far under the cap.
        let body = json!({
            "offset": offset,
            "timeout": self.config.poll_timeout_secs,
            "limit": 1,
            "allowed_updates": ["message"],
        });
        let timeout = Duration::from_secs(self.config.poll_timeout_secs + LONG_POLL_GRACE_SECS);
        let result = self.call(token, max_response_bytes, "getUpdates", body, timeout).await?;
        serde_json::from_value(result).context("getUpdates result")
    }

    async fn pause_after_error(&self, token: &str, err: anyhow::Error) {
        eprintln!("frank telegram: {}", redact(token, format!("{err:#}")));
        tokio::time::sleep(Duration::from_millis(self.config.retry_delay_ms)).await;
    }
}

impl ChannelAdapter for TelegramAdapter {
    fn id(&self) -> &ChannelId {
        &self.id
    }

    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    fn receive<'a>(
        &'a self,
        account: &'a Account,
        sink: &'a dyn InboundSink,
    ) -> ChanFuture<'a, Result<()>> {
        Box::pin(async move {
            let token = credential(account).await?;
            let token = token.as_str();
            let me = loop {
                match self.get_me(token, account.max_response_bytes).await {
                    Ok(me) => break me,
                    Err(e) => self.pause_after_error(token, e).await,
                }
            };
            let mut offset = offset::read(&self.config.offset_path)?;
            'poll: loop {
                let updates = match self.get_updates(token, offset, account.max_response_bytes).await {
                    Ok(updates) => updates,
                    Err(e) => {
                        self.pause_after_error(token, e).await;
                        continue 'poll;
                    }
                };
                for update in updates {
                    let next = update.update_id + 1;
                    if let Some(msg) = wire::to_inbound(update, &me, &self.id, &account.id)
                        && let Err(e) = sink.deliver(msg).await
                    {
                        self.pause_after_error(token, e).await;
                        continue 'poll;
                    }
                    while let Err(e) = offset::write(&self.config.offset_path, next) {
                        self.pause_after_error(token, e).await;
                    }
                    offset = next;
                }
            }
        })
    }

    fn send<'a>(
        &'a self,
        account: &'a Account,
        out: OutboundMessage,
    ) -> ChanFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let token = credential(account).await?;
            let chat = out.thread.chat;
            let topic = out
                .thread
                .topic
                .as_deref()
                .map(|t| parse_i64(t, "topic"))
                .transpose()?;
            if let (Some(id), true) = (&out.edit_of, self.caps.edit) {
                let escaped = wire::escape_html(&out.text);
                let units = escaped.encode_utf16().count();
                if units > self.caps.max_length {
                    bail!(
                        "edit text is {units} UTF-16 units, over {}",
                        self.caps.max_length
                    );
                }
                let body = json!({
                    "chat_id": chat,
                    "message_id": parse_i64(id, "edit message id")?,
                    "text": escaped,
                    "parse_mode": "HTML",
                });
                self.call(
                    &token,
                    account.max_response_bytes,
                    "editMessageText",
                    body,
                    Duration::from_secs(self.config.request_timeout_secs),
                )
                .await?;
                return Ok(Receipt {
                    message_id: id.clone(),
                });
            }
            let chunks = wire::chunk_utf16(&out.text, self.caps.max_length);
            if chunks.is_empty() {
                bail!("empty message");
            }
            let mut reply_to = out
                .reply_to
                .as_deref()
                .map(|r| parse_i64(r, "reply_to"))
                .transpose()?;
            let mut first_id = None;
            for chunk in &chunks {
                let text = wire::escape_html(chunk);
                let mut body = json!({"chat_id": chat, "text": text, "parse_mode": "HTML"});
                if let Some(topic) = topic {
                    body["message_thread_id"] = json!(topic);
                }
                if let Some(reply) = reply_to.take() {
                    body["reply_to_message_id"] = json!(reply);
                }
                let sent = self
                    .call(
                        &token,
                        account.max_response_bytes,
                        "sendMessage",
                        body,
                        Duration::from_secs(self.config.request_timeout_secs),
                    )
                    .await?;
                if first_id.is_none() {
                    first_id = Some(
                        sent["message_id"]
                            .as_i64()
                            .context("sendMessage result has no message_id")?,
                    );
                }
            }
            let message_id = first_id.context("no chunk was sent")?;
            Ok(Receipt {
                message_id: message_id.to_string(),
            })
        })
    }

    fn typing<'a>(
        &'a self,
        account: &'a Account,
        thread: &'a Thread,
    ) -> ChanFuture<'a, Result<()>> {
        Box::pin(async move {
            let token = credential(account).await?;
            let mut body = json!({"chat_id": thread.chat, "action": "typing"});
            if let Some(topic) = &thread.topic {
                body["message_thread_id"] = json!(parse_i64(topic, "topic")?);
            }
            self.call(
                &token,
                account.max_response_bytes,
                "sendChatAction",
                body,
                Duration::from_secs(self.config.request_timeout_secs),
            )
            .await?;
            Ok(())
        })
    }
}

/// Reads a response body, refusing it once it passes `max` bytes. The check comes before the body is
/// decoded, so an oversized reply is never buffered whole.
async fn read_capped(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.without_url())? {
        if body.len() + chunk.len() > max {
            bail!("response body is over maxResponseBytes ({max} bytes)");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The bot token: the stdout of the credential argv, run by frank-chan-store's runner on a blocking
/// thread so its timeout never stalls the runtime.
async fn credential(account: &Account) -> Result<String> {
    let argv = account.credential.clone();
    let secs = account.credential_timeout_secs;
    let stdout = tokio::task::spawn_blocking(move || frank_chan_store::read_credential(&argv, secs))
        .await
        .context("the credential task did not finish")??;
    let token = String::from_utf8_lossy(&stdout).trim().to_owned();
    if token.is_empty() {
        bail!("credential command printed no token");
    }
    Ok(token)
}

fn redact(token: &str, text: String) -> String {
    text.replace(token, "<redacted>")
}

fn parse_i64(raw: &str, what: &str) -> Result<i64> {
    raw.parse()
        .with_context(|| format!("{what} {raw:?} is not an integer"))
}

