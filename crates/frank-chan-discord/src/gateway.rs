//! The Gateway v10 loop: HELLO, heartbeats, IDENTIFY or RESUME, dispatch. A dropped socket
//! reconnects and RESUMEs the stored session; without one it IDENTIFIES again.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use frank_chan_types::{Account, InboundSink};
use futures_util::{SinkExt, Stream, StreamExt};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::{self, Message};

use crate::DiscordAdapter;
use crate::parse;

const OP_DISPATCH: u64 = 0;
const OP_HEARTBEAT: u64 = 1;
const OP_IDENTIFY: u64 = 2;
const OP_RESUME: u64 = 6;
const OP_RECONNECT: u64 = 7;
const OP_INVALID_SESSION: u64 = 9;
const OP_HEARTBEAT_ACK: u64 = 11;

/// GUILDS | GUILD_MESSAGES | DIRECT_MESSAGES | MESSAGE_CONTENT
const INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 12) | (1 << 15);
const GATEWAY_QUERY: &str = "v=10&encoding=json";

/// What survives a dropped socket. `session_id`, `resume_url` and `seq` come from READY and each
/// dispatch; `bot_id` comes from READY too, and RESUME does not send READY again, so it is kept
/// here. A non-resumable invalid session clears all of it.
#[derive(Default)]
struct GatewayState {
    session_id: Option<String>,
    resume_url: Option<String>,
    seq: Option<u64>,
    bot_id: Option<String>,
}

/// Runs sessions until a deliver error, a failed discovery or a fatal close code. `threads` and `state` live for the
/// whole receive call, so each channel is looked up once and a session can be resumed across reconnects.
pub(crate) async fn run(
    adapter: &DiscordAdapter,
    token: &str,
    account: &Account,
    sink: &dyn InboundSink,
) -> Result<()> {
    let mut threads = HashMap::new();
    let mut state = GatewayState::default();
    loop {
        let url = match state.resume_url.clone() {
            Some(url) if state.session_id.is_some() => url,
            _ => discover(adapter, token).await?,
        };
        session(
            adapter,
            token,
            account,
            sink,
            &url,
            &mut state,
            &mut threads,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(adapter.config.reconnect_delay_ms)).await;
    }
}

/// One connection. Returns `Ok` when the socket ends or cannot be opened (the caller reconnects),
/// and `Err` when the sink fails or the socket closed with a fatal code. A turn still running when the socket ends is finished
/// before this returns, so its message is not dropped.
async fn session(
    adapter: &DiscordAdapter,
    token: &str,
    account: &Account,
    sink: &dyn InboundSink,
    url: &str,
    state: &mut GatewayState,
    threads: &mut HashMap<String, Option<String>>,
) -> Result<()> {
    // Each network step is bounded by the request timeout: the upgrade and the HELLO frame.
    let timeout = Duration::from_millis(adapter.config.request_timeout_ms);
    let Ok(Ok((ws, _))) = tokio::time::timeout(timeout, connect_async(connect_url(url))).await
    else {
        return Ok(());
    };
    let (mut tx, mut rx) = futures_util::StreamExt::split(ws);
    let hello = match tokio::time::timeout(timeout, next_json(&mut rx)).await {
        Ok(Incoming::Json(hello)) => Some(hello),
        Ok(Incoming::End(code)) => {
            on_close(state, code)?;
            None
        }
        Err(_) => None,
    };
    let Some(period) = hello
        .and_then(|h| h["d"]["heartbeat_interval"].as_u64())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
    else {
        return Ok(());
    };
    let opening = match &state.session_id {
        Some(session_id) => resume(token, session_id, state.seq),
        None => identify(token),
    };
    if tx.send(frame(opening)).await.is_err() {
        return Ok(());
    }
    let mut ticker = tokio::time::interval_at(Instant::now() + period, period);
    let mut acked = true;
    // The turn being delivered, and the messages that arrived while it runs. The loop keeps
    // reading the socket and sending heartbeats meanwhile; the queue keeps delivery in order.
    let mut turn = None;
    let mut queue = VecDeque::new();
    // A fatal close ends the loop, but the turn still running is finished first, as on any close.
    let mut closed = None;
    loop {
        if turn.is_none() {
            turn = queue.pop_front().map(|msg| sink.deliver(msg));
        }
        tokio::select! {
            biased;
            frame_in = next_json(&mut rx) => {
                let event = match frame_in {
                    Incoming::Json(event) => event,
                    Incoming::End(code) => {
                        closed = on_close(state, code).err();
                        break;
                    }
                };
                match event["op"].as_u64() {
                    Some(OP_DISPATCH) => {
                        state.seq = event["s"].as_u64().or(state.seq);
                        match event["t"].as_str() {
                            Some("READY") => {
                                state.session_id = event["d"]["session_id"].as_str().map(str::to_owned);
                                state.resume_url = event["d"]["resume_gateway_url"]
                                    .as_str()
                                    .filter(|url| is_secure_gateway(url))
                                    .map(str::to_owned);
                                state.bot_id = event["d"]["user"]["id"].as_str().map(str::to_owned);
                            }
                            Some("MESSAGE_CREATE") => {
                                if let Some(me) = &state.bot_id {
                                    let d = &event["d"];
                                    if d["author"]["id"].as_str() != Some(me.as_str()) {
                                        let parent = thread_of(adapter, token, threads, d).await;
                                        if let Some(msg) = parse::message_create(
                                            d,
                                            me,
                                            account,
                                            parent.as_deref(),
                                            now_ms(),
                                        ) {
                                            queue.push_back(msg);
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(OP_HEARTBEAT) => {
                        if tx.send(frame(heartbeat(state.seq))).await.is_err() {
                            break;
                        }
                    }
                    Some(OP_HEARTBEAT_ACK) => acked = true,
                    Some(OP_RECONNECT) => break,
                    Some(OP_INVALID_SESSION) => {
                        if event["d"].as_bool() != Some(true) {
                            *state = GatewayState::default();
                        }
                        break;
                    }
                    _ => {}
                }
            }
            _ = ticker.tick() => {
                if !acked {
                    break;
                }
                acked = false;
                if tx.send(frame(heartbeat(state.seq))).await.is_err() {
                    break;
                }
            }
            result = async {
                match turn.as_mut() {
                    Some(running) => running.await,
                    None => std::future::pending::<Result<()>>().await,
                }
            } => {
                turn = None;
                result?;
            }
        }
    }
    while let Some(pending) = turn
        .take()
        .or_else(|| queue.pop_front().map(|msg| sink.deliver(msg)))
    {
        pending.await?;
    }
    match closed {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// The Gateway URL: `gatewayUrl` when set, else `GET /gateway/bot`, tried `gatewayAttempts` times.
async fn discover(adapter: &DiscordAdapter, token: &str) -> Result<String> {
    let mut attempt: u32 = 1;
    loop {
        match gateway_url(adapter, token).await {
            Ok(url) => return Ok(url),
            Err(err) if attempt >= adapter.config.gateway_attempts => {
                return Err(
                    err.context(format!("discord gateway discovery failed {attempt} times"))
                );
            }
            Err(_) => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(adapter.config.reconnect_delay_ms)).await;
            }
        }
    }
}

async fn gateway_url(adapter: &DiscordAdapter, token: &str) -> Result<String> {
    if let Some(url) = &adapter.config.gateway_url {
        return Ok(url.clone());
    }
    let reply: Value = adapter
        .request(token, Method::GET, "/gateway/bot", None)
        .await?
        .json()
        .await?;
    let url = reply["url"]
        .as_str()
        .ok_or_else(|| anyhow!("discord gateway/bot reply has no url"))?;
    // The bot token is sent on this connection, so a URL from discovery must be TLS.
    if !is_secure_gateway(url) {
        bail!("discord gateway/bot reply gave a url that is not a wss:// URL with a host");
    }
    Ok(url.to_owned())
}

/// True for a `wss://` URL with a host after the scheme. The bot token is sent on such a connection.
fn is_secure_gateway(url: &str) -> bool {
    url.strip_prefix("wss://")
        .and_then(|rest| rest.split(['/', '?']).next())
        .and_then(|authority| authority.split(':').next())
        .is_some_and(|host| !host.is_empty())
}

/// What the next connection does after a socket closes.
#[derive(Debug, PartialEq, Eq)]
enum AfterClose {
    /// The Gateway forbids a reconnect for this code: the receive call fails with it.
    Stop(u16),
    /// The session cannot be resumed: the next connection IDENTIFIES.
    Identify,
    /// Any other code, or none: the next connection RESUMEs the stored session.
    Resume,
}

/// The decision table for close codes, from Discord's Gateway close event codes
/// (https://discord.com/developers/docs/topics/opcodes-and-status-codes). 4004 (authentication
/// failed), 4010 (invalid shard), 4011 (sharding required), 4012 (invalid API version), 4013
/// (invalid intent) and 4014 (disallowed intent) are fatal. 4007 (invalid sequence) and 4009
/// (session timed out) force a fresh IDENTIFY. Everything else resumes.
fn after_close(code: Option<u16>) -> AfterClose {
    match code {
        Some(code @ (4004 | 4010..=4014)) => AfterClose::Stop(code),
        Some(4007 | 4009) => AfterClose::Identify,
        _ => AfterClose::Resume,
    }
}

/// Applies the close decision to the stored session. A fatal code is an error for the caller.
fn on_close(state: &mut GatewayState, code: Option<u16>) -> Result<()> {
    match after_close(code) {
        AfterClose::Stop(code) => {
            bail!("discord gateway closed with {code}, and the gateway forbids a reconnect for it")
        }
        AfterClose::Identify => {
            *state = GatewayState::default();
            Ok(())
        }
        AfterClose::Resume => Ok(()),
    }
}

fn connect_url(url: &str) -> String {
    if url.contains('?') {
        url.to_owned()
    } else {
        format!("{url}?{GATEWAY_QUERY}")
    }
}

/// The parent channel when the message's channel is a thread, else `None`. Only guild messages
/// look up; DMs never do.
async fn thread_of(
    adapter: &DiscordAdapter,
    token: &str,
    threads: &mut HashMap<String, Option<String>>,
    d: &Value,
) -> Option<String> {
    if d["guild_id"].is_null() {
        return None;
    }
    let channel = d["channel_id"].as_str()?;
    if let Some(known) = threads.get(channel) {
        return known.clone();
    }
    // A failed lookup is not cached, so the next message of this channel asks again. The reply
    // still lands: a thread's channel id is the thread, so the send target is right without it.
    let fetched = async {
        let reply = adapter
            .request(token, Method::GET, &format!("/channels/{channel}"), None)
            .await?;
        anyhow::Ok(reply.json::<Value>().await?)
    };
    let object = fetched.await.ok()?;
    let parent = parse::thread_parent(&object);
    threads.insert(channel.to_owned(), parent.clone());
    parent
}

/// What the socket gave next.
enum Incoming {
    /// A text frame that is JSON.
    Json(Value),
    /// The socket ended, with the close code it sent if it sent one.
    End(Option<u16>),
}

/// The next text frame as JSON, or the end of the socket. Other frame kinds, and text that is not
/// JSON, are skipped.
async fn next_json<S>(rx: &mut S) -> Incoming
where
    S: Stream<Item = Result<Message, tungstenite::Error>> + Unpin,
{
    loop {
        match rx.next().await {
            None | Some(Err(_)) => return Incoming::End(None),
            Some(Ok(Message::Text(text))) => {
                if let Ok(value) = serde_json::from_str(&text) {
                    return Incoming::Json(value);
                }
            }
            Some(Ok(Message::Close(frame))) => {
                return Incoming::End(frame.map(|frame| u16::from(frame.code)));
            }
            Some(Ok(_)) => {}
        }
    }
}

fn frame(value: Value) -> Message {
    Message::Text(value.to_string())
}

fn identify(token: &str) -> Value {
    json!({
        "op": OP_IDENTIFY,
        "d": {
            "token": token,
            "intents": INTENTS,
            "properties": {"os": "frank", "browser": "frank", "device": "frank"},
        },
    })
}

fn resume(token: &str, session_id: &str, seq: Option<u64>) -> Value {
    json!({
        "op": OP_RESUME,
        "d": {"token": token, "session_id": session_id, "seq": seq},
    })
}

fn heartbeat(seq: Option<u64>) -> Value {
    json!({"op": OP_HEARTBEAT, "d": seq})
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
