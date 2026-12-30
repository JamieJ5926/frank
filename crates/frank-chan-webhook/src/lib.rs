//! The HTTP webhook channel. Inbound: `POST <path>` with a bearer token becomes an `InboundMessage`.
//! Outbound: each `OutboundMessage` is one `POST` to `outboundUrl`.
//!
//! Inbound status codes, in the order the checks run:
//! - 431: the request head is over 16384 bytes.
//! - 400: the request line or a header is malformed.
//! - 401: the bearer is missing or wrong. Only headers are read; the body is not read.
//! - 404: the path before `?` is not `path`.
//! - 405: the method is not POST.
//! - 501: a `Transfer-Encoding` header is present.
//! - 400: `Content-Length` does not parse.
//! - 413: `Content-Length` is over `maxBodyBytes`. The body is not read.
//! - 400: the body is not the JSON shape of an inbound message (or the route's parse fails).
//! - 202: the request is complete and parsed. The 202 is written before `sink.deliver` runs; a deliver
//!   error is logged with `eprintln` and not answered to the peer. A crash before the turn ends loses
//!   the message.
//!
//! Outbound: a 2xx reply is success, anything else is an error. One try, no retry. The router keeps a
//! reply whose send failed and sends it again at the next start (docs/channels.md).
//!
//! Config, `WebhookConfig` (camelCase, unknown keys refused):
//! - `bind`: `127.0.0.1:8787`
//! - `path`: `/webhook`, must start with `/`
//! - `outboundUrl`: none; without it `send` fails with "no outboundUrl configured"
//! - `maxBodyBytes`: `65536`
//! - `maxLength`: `65536`, the channel's `Capabilities::max_length`
//! - `timeoutSecs`: `10`, the longest the inbound head and body reads may take, and the total for one outbound request. The turn itself is not bounded.
//! - `maxConnections`: `64`, the inbound connections served at once; the next one waits in the accept queue
//! - `maxResponseBytes` is an account setting (frank-chan-types, default `1048576`): an outbound reply over it is an error.
//! - `allowPlainHttp`: `false`. The listener is plain HTTP, so the bearer crosses the network unencrypted when `bind` is not loopback; `new` refuses such a `bind` unless this is `true`.
//! - `acceptBackoffMs`: `100`, the pause after an accept error before the next accept. The error is logged; the listener is not dropped and open connections keep running.
//!
//! `read_bearer` runs `frank-chan-store`'s credential runner (`read_credential`), the same one the
//! Telegram adapter uses, with `credentialTimeoutSecs` from the account.

use std::future::{Future, poll_fn};
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::Poll;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use frank_chan_types::{
    Account, Capabilities, ChanFuture, ChannelAdapter, ChannelId, ChatKind, InboundMessage,
    InboundSink, MarkdownFlavour, OutboundMessage, Receipt, Sender, Thread,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Sleep, timeout};

/// The request head, terminator included, may not be longer than this.
const HEAD_CAP: usize = 16_384;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct WebhookConfig {
    pub bind: SocketAddr,
    pub path: String,
    pub outbound_url: Option<String>,
    pub max_body_bytes: usize,
    pub max_length: usize,
    pub timeout_secs: u64,
    pub max_connections: u64,
    pub accept_backoff_ms: u64,
    pub allow_plain_http: bool,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 8787)),
            path: "/webhook".to_owned(),
            outbound_url: None,
            max_body_bytes: 65_536,
            max_length: 65_536,
            timeout_secs: 10,
            max_connections: 64,
            accept_backoff_ms: 100,
            allow_plain_http: false,
        }
    }
}

pub struct WebhookAdapter {
    id: ChannelId,
    capabilities: Capabilities,
    bind: SocketAddr,
    path: String,
    outbound_url: Option<reqwest::Url>,
    max_body_bytes: usize,
    timeout: Duration,
    max_connections: u64,
    accept_backoff: Duration,
    client: reqwest::Client,
}

impl WebhookAdapter {
    pub fn new(cfg: WebhookConfig) -> Result<Self> {
        if !cfg.path.starts_with('/') {
            bail!("webhook path {:?} must start with '/'", cfg.path);
        }
        if cfg.accept_backoff_ms == 0 {
            bail!("webhook acceptBackoffMs must be at least 1");
        }
        if !cfg.bind.ip().is_loopback() && !cfg.allow_plain_http {
            bail!(
                "webhook bind {} is not loopback: the bearer would cross the network in plain HTTP; bind 127.0.0.1 or set allowPlainHttp to true",
                cfg.bind
            );
        }
        let outbound_url = cfg
            .outbound_url
            .as_deref()
            .map(reqwest::Url::parse)
            .transpose()
            .context("webhook outboundUrl is not a URL")?;
        if cfg.max_connections == 0 {
            bail!("webhook maxConnections must be at least 1");
        }
        let timeout = Duration::from_secs(cfg.timeout_secs);
        Ok(Self {
            id: ChannelId::new("webhook")?,
            capabilities: Capabilities {
                edit: false,
                threads: false,
                markdown: MarkdownFlavour::Plain,
                max_length: cfg.max_length,
                typing: false,
                attachments: false,
            },
            bind: cfg.bind,
            path: cfg.path,
            outbound_url,
            max_body_bytes: cfg.max_body_bytes,
            timeout,
            max_connections: cfg.max_connections,
            accept_backoff: Duration::from_millis(cfg.accept_backoff_ms),
            client: reqwest::Client::builder()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }
}

impl ChannelAdapter for WebhookAdapter {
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
            let listener = TcpListener::bind(self.bind).await?;
            serve(listener, self, account, sink).await
        })
    }

    fn send<'a>(
        &'a self,
        account: &'a Account,
        out: OutboundMessage,
    ) -> ChanFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let url = self
                .outbound_url
                .as_ref()
                .ok_or_else(|| anyhow!("no outboundUrl configured"))?;
            let wire = OutboundWire {
                chat: out.thread.chat,
                topic: out.thread.topic,
                text: out.text,
                reply_to: out.reply_to,
                edit_of: out.edit_of,
            };
            let reply = self
                .client
                .post(url.clone())
                .json(&wire)
                .send()
                .await
                .map_err(|e| anyhow!("webhook outbound POST failed: {}", e.without_url()))?;
            let status = reply.status();
            if !status.is_success() {
                bail!("webhook outbound POST answered {status}");
            }
            let body = read_capped(reply, account.max_response_bytes).await?;
            let message_id = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["messageId"].as_str().map(str::to_owned))
                .unwrap_or_default();
            Ok(Receipt { message_id })
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OutboundWire {
    chat: String,
    topic: Option<String>,
    text: String,
    reply_to: Option<String>,
    edit_of: Option<String>,
}

/// Reads a response body, refusing it once it passes `max` bytes. The check comes before the body is
/// decoded, so an oversized reply is never buffered whole.
async fn read_capped(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.without_url())? {
        if body.len() + chunk.len() > max {
            bail!("webhook outbound response is over maxResponseBytes ({max} bytes)");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Runs a credential argv, on a blocking thread, and returns its stdout as the bearer token.
/// frank-chan-store's runner enforces `timeout_secs` and kills the command when it passes.
pub async fn read_bearer(argv: &[String], timeout_secs: u64) -> Result<String> {
    let argv = argv.to_vec();
    let stdout =
        tokio::task::spawn_blocking(move || frank_chan_store::read_credential(&argv, timeout_secs))
            .await
            .context("the webhook credential task did not finish")??;
    let stdout =
        String::from_utf8(stdout).context("webhook credential stdout is not UTF-8")?;
    let token = stdout.trim();
    // The token may be stored with its scheme, as an Authorization header value is.
    let token = match token.split_once(' ') {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("bearer") => rest.trim(),
        _ => token,
    };
    if token.is_empty() {
        bail!("webhook credential command printed no token");
    }
    Ok(token.to_owned())
}

/// One inbound route: its listen address and limits.
pub struct Route {
    pub bind: SocketAddr,
    pub path: String,
    pub max_body_bytes: usize,
    pub timeout: Duration,
    pub accept_backoff: Duration,
}

/// Turns one request body into the message to deliver. `Err` answers 400.
pub type ParseFn = fn(&[u8], &Account) -> Result<InboundMessage>;

/// Accepts connections forever. Connections are served concurrently, up to `maxConnections`; the
/// reads of each are bounded by `timeoutSecs`, and a failed connection is logged. An accept error is
/// logged and followed by a pause of `acceptBackoffMs`; it never ends the loop.
pub async fn serve(
    listener: TcpListener,
    adapter: &WebhookAdapter,
    account: &Account,
    sink: &dyn InboundSink,
) -> Result<()> {
    let token = read_bearer(&account.credential, account.credential_timeout_secs).await?;
    let route = Route {
        bind: adapter.bind,
        path: adapter.path.clone(),
        max_body_bytes: adapter.max_body_bytes,
        timeout: adapter.timeout,
        accept_backoff: adapter.accept_backoff,
    };
    accept_loop(
        listener,
        &route,
        adapter.max_connections,
        &token,
        parse_wire,
        sink,
        account,
    )
    .await
}

/// The accept step of `accept_loop`: a `TcpListener` in production, a stub in tests.
trait Accept {
    fn poll_accept(
        &self,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<(TcpStream, SocketAddr)>>;
}

impl Accept for TcpListener {
    fn poll_accept(
        &self,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<(TcpStream, SocketAddr)>> {
        TcpListener::poll_accept(self, cx)
    }
}

/// Serves connections as one future: `poll_fn` accepts while under `max_connections` and polls every
/// open connection, so an idle connection holds up neither accept nor the others. A poll that frees
/// a slot by completing connections accepts again before it returns `Pending`, so `Pending` always
/// leaves a waker registered by the listener, by an open connection or by the accept backoff.
/// An accept error starts the backoff: no accept happens until it ends, and open connections run on.
async fn accept_loop<L: Accept>(
    listener: L,
    route: &Route,
    max_connections: u64,
    secret: &str,
    parse: ParseFn,
    sink: &dyn InboundSink,
    account: &Account,
) -> Result<()> {
    let max = usize::try_from(max_connections).unwrap_or(usize::MAX);
    let mut connections = Vec::new();
    let mut backoff: Option<Pin<Box<Sleep>>> = None;
    // No arm returns Ready: the loop runs for as long as the server does.
    poll_fn::<(), _>(|cx| {
        loop {
            if let Some(pause) = backoff.as_mut()
                && pause.as_mut().poll(cx).is_ready()
            {
                backoff = None;
            }
            let mut accept_failed = false;
            while backoff.is_none() && connections.len() < max {
                match listener.poll_accept(cx) {
                    Poll::Ready(Ok((stream, _))) => connections.push(Box::pin(async move {
                        if let Err(e) = handle(stream, route, parse, account, sink, secret).await {
                            eprintln!("webhook: connection failed: {e:#}");
                        }
                    })),
                    Poll::Ready(Err(e)) => {
                        eprintln!(
                            "webhook: accept failed, retrying after {:?}: {e:#}",
                            route.accept_backoff
                        );
                        backoff = Some(Box::pin(tokio::time::sleep(route.accept_backoff)));
                        accept_failed = true;
                        break;
                    }
                    Poll::Pending => break,
                }
            }
            let open = connections.len();
            connections.retain_mut(|conn| conn.as_mut().poll(cx).is_pending());
            if connections.len() == open && !accept_failed {
                return Poll::Pending;
            }
        }
    })
    .await;
    Ok(())
}

fn parse_wire(body: &[u8], account: &Account) -> Result<InboundMessage> {
    Ok(to_inbound(
        serde_json::from_slice::<InboundWire>(body)?,
        account,
    ))
}

/// What the read phase decided: an answer to write, or a message to deliver after the 202.
enum Read {
    Reply((u16, &'static str), &'static str),
    Deliver(InboundMessage),
}

/// Serves one connection. Only the reads are bounded by `timeoutSecs`; the accepted reply is written before the
/// message is delivered, so the turn runs outside the timeout.
async fn handle(
    mut stream: TcpStream,
    route: &Route,
    parse: ParseFn,
    account: &Account,
    sink: &dyn InboundSink,
    token: &str,
) -> Result<()> {
    let read = timeout(
        route.timeout,
        read_request(&mut stream, route, parse, account, token),
    )
    .await
    .map_err(|_| anyhow!("request not read within {:?}", route.timeout))??;
    match read {
        Read::Reply(status, body) => respond(&mut stream, status, body).await?,
        Read::Deliver(msg) => {
            respond(&mut stream, (202, "Accepted"), "accepted").await?;
            if let Err(e) = sink.deliver(msg).await {
                eprintln!("webhook: delivery failed: {e:#}");
            }
        }
    }
    drain(&mut stream, route.timeout).await;
    Ok(())
}

async fn read_request(
    stream: &mut TcpStream,
    route: &Route,
    parse: ParseFn,
    account: &Account,
    token: &str,
) -> Result<Read> {
    let mut buf = Vec::new();
    loop {
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
        if buf.len() >= HEAD_CAP {
            return Ok(Read::Reply(
                (431, "Request Header Fields Too Large"),
                "header too large",
            ));
        }
        // One byte at a time: a larger read could take body bytes off the socket before the bearer check.
        let mut byte = [0u8; 1];
        if stream.read(&mut byte).await? == 0 {
            bail!("connection closed before the request head ended");
        }
        buf.push(byte[0]);
    }
    let mut body = Vec::new();
    let Ok(head) = parse_head(&buf) else {
        return Ok(Read::Reply((400, "Bad Request"), "bad request"));
    };
    if !bearer_ok(head.header("authorization"), token) {
        return Ok(Read::Reply((401, "Unauthorized"), "unauthorized"));
    }
    let path = head
        .target
        .split_once('?')
        .map_or(head.target.as_str(), |(path, _)| path);
    if path != route.path {
        return Ok(Read::Reply((404, "Not Found"), "not found"));
    }
    if head.method != "POST" {
        return Ok(Read::Reply(
            (405, "Method Not Allowed"),
            "method not allowed",
        ));
    }
    if head.header("transfer-encoding").is_some() {
        return Ok(Read::Reply(
            (501, "Not Implemented"),
            "transfer-encoding is not supported",
        ));
    }
    let Ok(len) = head
        .header("content-length")
        .map_or(Ok(0), str::parse::<usize>)
    else {
        return Ok(Read::Reply((400, "Bad Request"), "bad request"));
    };
    if len > route.max_body_bytes {
        return Ok(Read::Reply((413, "Payload Too Large"), "payload too large"));
    }
    while body.len() < len {
        if stream.read_buf(&mut body).await? == 0 {
            bail!("connection closed inside the request body");
        }
    }
    body.truncate(len);
    Ok(match parse(&body, account) {
        Ok(msg) => Read::Deliver(msg),
        Err(_) => Read::Reply((400, "Bad Request"), "bad request"),
    })
}

async fn respond(stream: &mut TcpStream, (code, reason): (u16, &str), body: &str) -> Result<()> {
    let response = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}

/// Reads what the peer still sends, so that closing does not reset the connection and drop the
/// response before the client reads it. Bounded by `limit`.
async fn drain(stream: &mut TcpStream, limit: Duration) {
    let _ = timeout(limit, tokio::io::copy(stream, &mut tokio::io::sink())).await;
}

/// True when `authorization` is `Bearer <token>` (scheme in any case) and the token equals `expected`.
fn bearer_ok(authorization: Option<&str>, expected: &str) -> bool {
    let Some((scheme, token)) = authorization.and_then(|value| value.split_once(' ')) else {
        return false;
    };
    let token = token.trim();
    scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() && same_token(token, expected)
}

/// Compares two tokens in constant time, length included. Both sides are hashed with SHA-256 first, so
/// the digests always have the same length and `ct_eq` never returns early on a length mismatch.
fn same_token(a: &str, b: &str) -> bool {
    let a = Sha256::digest(a.as_bytes());
    let b = Sha256::digest(b.as_bytes());
    bool::from(a.as_slice().ct_eq(b.as_slice()))
}

struct Head {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// `raw` is the head as read, terminator included.
fn parse_head(raw: &[u8]) -> Result<Head> {
    let text = std::str::from_utf8(raw).context("request head is not UTF-8")?;
    let mut lines = text.trim_end_matches("\r\n").split("\r\n");
    let Some(request_line) = lines.next() else {
        bail!("request head is empty");
    };
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        bail!("request line is not METHOD TARGET VERSION");
    };
    if !version.starts_with("HTTP/") {
        bail!("request line has no HTTP version");
    }
    let headers = lines
        .map(|line| -> Result<(String, String)> {
            let (name, value) = line
                .split_once(':')
                .ok_or_else(|| anyhow!("header line has no colon"))?;
            Ok((name.to_owned(), value.trim().to_owned()))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Head {
        method: method.to_owned(),
        target: target.to_owned(),
        headers,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InboundWire {
    text: String,
    sender: String,
    chat: String,
    sender_name: Option<String>,
    topic: Option<String>,
    kind: Option<WireKind>,
    message_id: Option<String>,
    mentioned: Option<bool>,
    at_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum WireKind {
    Direct,
    Group,
    Channel,
}

/// Reads the clock only when the body has no `atMs`.
fn to_inbound(wire: InboundWire, account: &Account) -> InboundMessage {
    InboundMessage {
        sender: Sender {
            channel: account.channel.clone(),
            account: account.id.clone(),
            id: wire.sender,
            name: wire.sender_name,
        },
        thread: Thread {
            chat: wire.chat,
            topic: wire.topic,
        },
        kind: match wire.kind.unwrap_or(WireKind::Direct) {
            WireKind::Direct => ChatKind::Direct,
            WireKind::Group => ChatKind::Group,
            WireKind::Channel => ChatKind::Channel,
        },
        message_id: wire.message_id.unwrap_or_default(),
        text: wire.text,
        mentioned: wire.mentioned.unwrap_or(false),
        attachments: Vec::new(),
        at_ms: wire.at_ms.unwrap_or_else(now_ms),
    }
}

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

