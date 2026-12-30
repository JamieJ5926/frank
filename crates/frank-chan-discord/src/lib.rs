//! Discord channel adapter: Gateway v10 for receive, REST v10 for send, edit and typing.
//!
//! Protocol from Discord's public API. No code is taken from another project's adapter: the
//! other copy holds no transport, only a plugin shell.
//!
//! Config (`DiscordConfig`, camelCase keys, unknown keys refused, every key optional):
//! - `apiBase`: default `https://discord.com/api/v10`.
//! - `gatewayUrl`: default unset. When unset, the URL comes from `GET {apiBase}/gateway/bot`.
//! - `reconnectDelayMs`: default 5000, the wait before a reconnect, and between tries of discovery.
//!   Must be at least 1: a zero wait would reconnect in a hot loop. `DiscordAdapter::new` refuses 0.
//! - `requestTimeoutMs`: default 15000, the timeout of every REST request.
//! - `gatewayAttempts`: default 5, how many times `GET {apiBase}/gateway/bot` is tried before the
//!   receive call fails. Must be at least 1; `DiscordAdapter::new` refuses 0. Ignored when
//!   `gatewayUrl` is set.
//!
//! Endpoints: `GET {apiBase}/gateway/bot`, the Gateway websocket at `<url>?v=10&encoding=json`
//! (the query is appended when the URL has none), `GET {apiBase}/channels/{id}` (thread lookup),
//! `POST {apiBase}/channels/{id}/messages`, `PATCH {apiBase}/channels/{id}/messages/{id}`,
//! `POST {apiBase}/channels/{id}/typing`.
//!
//! Limits: a message's content is at most 2000 characters (`MAX_LENGTH`). Longer sends are split
//! at the last newline in each window, else hard-split. Edits are refused above the limit.
//!
//! Resume: a dropped socket (close frame, stream end, socket error, op 7 or op 9) waits
//! `reconnectDelayMs`, connects again and sends RESUME for the stored session. Without a session,
//! or after a non-resumable op 9, it identifies again. Close codes follow the table in
//! `gateway::after_close`: 4007 and 4009 identify again, 4004 and 4010 to 4014 end the receive call
//! with an error, and the rest resume.
//!
//! Intents: GUILDS, GUILD_MESSAGES, DIRECT_MESSAGES and MESSAGE_CONTENT. MESSAGE_CONTENT is a
//! privileged intent: the bot must enable it in the Discord developer portal, or message text
//! arrives empty.
//!
//! A URL from discovery must be `wss://`: the token is sent on that connection. `gatewayUrl` is
//! taken as the operator wrote it.
//!
//! Token: `account.credential` is an argv. It is run for each receive or send call, must exit 0,
//! and its trimmed stdout is the bot token. The token is never stored in config, never printed,
//! and is replaced with `[redacted]` in any error text. `frank-chan-store::check_credential` has the
//! same rule, and `frank-ai::credentials::run_command` the same job; this crate copies it because
//! `frank-chan-store` is not an allowed edge for it.

mod gateway;
mod parse;
mod token;

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use frank_chan_types::{
    Account, Capabilities, ChanFuture, ChannelAdapter, ChannelId, InboundSink, MarkdownFlavour,
    OutboundMessage, Receipt, Thread,
};
use reqwest::Method;
use reqwest::header::AUTHORIZATION;
use serde::Deserialize;
use serde_json::{Value, json};

/// Discord's message content limit, in characters.
pub const MAX_LENGTH: usize = 2000;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct DiscordConfig {
    pub api_base: String,
    pub gateway_url: Option<String>,
    pub reconnect_delay_ms: u64,
    pub request_timeout_ms: u64,
    pub gateway_attempts: u32,
}

/// Default of `request_timeout_ms`: the bound on each Discord REST request, in milliseconds.
const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 15_000;

impl Default for DiscordConfig {
    fn default() -> Self {
        Self {
            api_base: "https://discord.com/api/v10".to_owned(),
            gateway_url: None,
            reconnect_delay_ms: 5000,
            request_timeout_ms: DEFAULT_REQUEST_TIMEOUT_MS,
            gateway_attempts: 5,
        }
    }
}

pub struct DiscordAdapter {
    config: DiscordConfig,
    client: reqwest::Client,
    id: ChannelId,
    capabilities: Capabilities,
}

impl DiscordAdapter {
    pub fn new(config: DiscordConfig) -> Result<Self> {
        if config.reconnect_delay_ms == 0 {
            bail!("discord config key reconnectDelayMs must be at least 1, got 0");
        }
        if config.gateway_attempts == 0 {
            bail!("discord config key gatewayAttempts must be at least 1, got 0");
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(config.request_timeout_ms))
            .user_agent(concat!("frank/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            config,
            client,
            id: ChannelId::new("discord")?,
            capabilities: Capabilities {
                edit: true,
                threads: true,
                markdown: MarkdownFlavour::DiscordMarkdown,
                max_length: MAX_LENGTH,
                typing: true,
                attachments: false,
            },
        })
    }

    /// One authenticated REST call. A non-2xx reply becomes an error carrying the status and
    /// Discord's `message`, with the token redacted.
    async fn request(
        &self,
        token: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<reqwest::Response> {
        let mut req = self
            .client
            .request(method, format!("{}{path}", self.config.api_base))
            .header(AUTHORIZATION, format!("Bot {token}"));
        if let Some(body) = body {
            req = req.json(&body);
        }
        let resp = req.send().await.map_err(|e| {
            anyhow!(
                "discord request failed: {}",
                token::redact(&e.to_string(), token)
            )
        })?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let text = resp.text().await.unwrap_or_default();
        let message = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_owned))
            .unwrap_or_default();
        bail!(
            "discord returned {status}: {}",
            token::redact(&message, token)
        )
    }
}

impl ChannelAdapter for DiscordAdapter {
    fn id(&self) -> &ChannelId {
        &self.id
    }

    fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    fn receive<'a>(
        &'a self,
        account: &'a Account,
        sink: &'a dyn InboundSink,
    ) -> ChanFuture<'a, Result<()>> {
        Box::pin(async move {
            let token = token::read(&account.credential).await?;
            gateway::run(self, &token, account, sink).await
        })
    }

    fn send<'a>(
        &'a self,
        account: &'a Account,
        out: OutboundMessage,
    ) -> ChanFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let token = token::read(&account.credential).await?;
            let target = out.thread.topic.as_deref().unwrap_or(&out.thread.chat);
            if let Some(edit_of) = &out.edit_of {
                let chars = out.text.chars().count();
                if chars > MAX_LENGTH {
                    bail!("edit is {chars} characters, over the {MAX_LENGTH} limit");
                }
                self.request(
                    &token,
                    Method::PATCH,
                    &format!("/channels/{target}/messages/{edit_of}"),
                    Some(json!({
                        "content": out.text,
                        "allowed_mentions": { "parse": [] },
                    })),
                )
                .await?;
                return Ok(Receipt {
                    message_id: edit_of.clone(),
                });
            }
            let chunks = parse::chunks(&out.text)?;
            let mut last = None;
            for (i, chunk) in chunks.iter().enumerate() {
                let mut body = json!({
                    "content": chunk,
                    "allowed_mentions": { "parse": [] },
                });
                if let (0, Some(reply_to)) = (i, &out.reply_to) {
                    body["message_reference"] = json!({ "message_id": reply_to });
                }
                let resp = self
                    .request(
                        &token,
                        Method::POST,
                        &format!("/channels/{target}/messages"),
                        Some(body),
                    )
                    .await?;
                let reply: Value = resp
                    .json()
                    .await
                    .context("reading the discord send reply")?;
                let id = reply["id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("discord send reply has no message id"))?;
                last = Some(id.to_owned());
            }
            let message_id = last.ok_or_else(|| anyhow!("no chunk was sent"))?;
            Ok(Receipt { message_id })
        })
    }

    fn typing<'a>(
        &'a self,
        account: &'a Account,
        thread: &'a Thread,
    ) -> ChanFuture<'a, Result<()>> {
        Box::pin(async move {
            let token = token::read(&account.credential).await?;
            let target = thread.topic.as_deref().unwrap_or(&thread.chat);
            self.request(
                &token,
                Method::POST,
                &format!("/channels/{target}/typing"),
                None,
            )
            .await?;
            Ok(())
        })
    }
}
