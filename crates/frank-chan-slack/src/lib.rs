//! Slack adapter over Socket Mode: inbound events arrive on a websocket and are acked once delivered.
//!
//! Config (`SlackConfig`, set by the caller): `socket_idle_secs` abandons a socket that has gone
//! silent, `retry_after_max_secs` caps a `Retry-After` wait on `apps.connections.open`, and
//! `envelope_window` is how many recent envelope ids are remembered for de-duplication. Each is
//! optional: `None` means the bound is off (no idle deadline, a `Retry-After` answer waits the
//! reconnect time, no de-duplication), which is what the old program did. A `Some(0)` is refused by
//! `SlackAdapter::new`, naming the key (camelCase, as `socketIdleSecs`, `retryAfterMaxSecs`,
//! `envelopeWindow`).
//! A reply stays in its thread: `thread_ts` is the topic, or the message being replied to when there is none.

mod api;
mod socket;
mod tokens;
mod wire;

pub use tokens::{Tokens, pick};

use std::time::Duration;

use anyhow::{Result, bail};
use api::escape_mrkdwn;
use frank_chan_types::{
    Account, Capabilities, ChanFuture, ChannelAdapter, ChannelId, InboundSink, MarkdownFlavour,
    OutboundMessage, Receipt,
};

/// Slack's documented limit for the `text` of a message: 40000 characters. Not checked against the live API.
pub const TEXT_LIMIT: usize = 40000;

pub struct SlackConfig {
    pub api_base: String,
    pub app_token: String,
    pub bot_token: String,
    pub reconnect_ms: u64,
    /// Bounds the websocket connect and each Web API request.
    pub request_timeout_secs: u64,
    /// Seconds with no frame on the socket before it is abandoned and opened again. `None`: no deadline.
    pub socket_idle_secs: Option<u64>,
    /// The longest wait honoured from a `Retry-After` header on `apps.connections.open`. `None`: the reconnect wait applies.
    pub retry_after_max_secs: Option<u64>,
    /// How many recent envelope ids are remembered, so a resent envelope is not delivered twice. `None`: none.
    pub envelope_window: Option<usize>,
}

pub struct SlackAdapter {
    id: ChannelId,
    caps: Capabilities,
    api: api::Api,
    config: SlackConfig,
}

impl SlackAdapter {
    pub fn new(config: SlackConfig) -> anyhow::Result<Self> {
        refuse_zero("socketIdleSecs", config.socket_idle_secs)?;
        refuse_zero("retryAfterMaxSecs", config.retry_after_max_secs)?;
        refuse_zero("envelopeWindow", config.envelope_window.map(|n| n as u64))?;
        Ok(Self {
            id: ChannelId::new("slack")?,
            caps: Capabilities {
                edit: true,
                threads: true,
                markdown: MarkdownFlavour::SlackMrkdwn,
                max_length: TEXT_LIMIT,
                typing: false,
                attachments: false,
            },
            api: api::Api::new(
                config.api_base.clone(),
                Duration::from_secs(config.request_timeout_secs),
            )?,
            config,
        })
    }
}

/// A zero for a bound would switch that bound off or make it fire at once, so it is refused.
fn refuse_zero(key: &str, value: Option<u64>) -> Result<()> {
    if value == Some(0) {
        bail!("slack config key {key} must be at least 1, got 0");
    }
    Ok(())
}

impl ChannelAdapter for SlackAdapter {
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
        Box::pin(async move { socket::run(&self.api, &self.config, account, sink).await })
    }

    fn send<'a>(
        &'a self,
        _account: &'a Account,
        out: OutboundMessage,
    ) -> ChanFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let text = escape_mrkdwn(&out.text);
            if text.chars().count() > TEXT_LIMIT {
                bail!("text is longer than TEXT_LIMIT ({TEXT_LIMIT} characters)");
            }
            if !out.attachments.is_empty() {
                bail!("the Slack adapter does not send attachments");
            }
            let bot = &self.config.bot_token;
            let message_id = match &out.edit_of {
                Some(ts) => self.api.update(bot, &out.thread.chat, ts, &text).await?,
                None => {
                    let thread_ts = out.thread.topic.clone().or(out.reply_to.clone());
                    self.api
                        .post_message(bot, &out.thread.chat, &text, thread_ts.as_deref())
                        .await?
                }
            };
            Ok(Receipt { message_id })
        })
    }
}
