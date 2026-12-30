//! Lifetime CDP websocket transport.
//!
//! One spawned reader task owns the read half of the socket and forwards every frame; one actor
//! owns the write half and multiplexes outgoing commands, response routing by request id, and the
//! navigation guard. Splitting the socket into independent read/write halves keeps the reader
//! from being cancelled mid-frame by unrelated writes, and keeps exactly one task reading the
//! socket. The actor never reads, so `Fetch.requestPaused` handling cannot recursively re-enter
//! the frame parser.
//!
//! Source: old Frank b134a9536, crates/frank_browser/src/cdp_transport.rs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::time::timeout;

use crate::host::CdpTimeouts;
use crate::navigation::{LoopbackContext, NavigationPolicy, is_loopback_literal};

const MAX_REDIRECTS: u32 = 3;

type Reply = oneshot::Sender<Result<Value, String>>;

/// A command the client (or an event handler) sends the actor to serialize on the single writer.
enum Command {
    /// Write a caller message and route its id-tagged response back.
    Call {
        id: u64,
        message: Value,
        reply: Reply,
    },
    /// Resume a request the navigation guard checked and allowed.
    FetchContinue {
        session_id: Option<String>,
        request_id: String,
    },
    /// Fail a request the navigation guard rejected.
    FetchFail {
        session_id: Option<String>,
        request_id: String,
    },
    /// Reject an unexpected child target without ever resuming it: close it (works for pages) and
    /// terminate its own context (works for dedicated workers), both fail-closed. Addressed to the
    /// owning session and, for the terminate call, the child session.
    RejectTarget {
        owner_session: Option<String>,
        child_session: Option<String>,
        target_id: Option<String>,
    },
}

enum Inbound {
    Frame(u8, Vec<u8>, OwnedSemaphorePermit),
    Closed(String),
}

/// Clone-able handle to the actor: every mutating CDP operation flows through one writer task, so
/// callers never race on the socket.
pub(crate) struct CdpClient {
    tx: mpsc::UnboundedSender<Command>,
    next_id: Arc<AtomicU64>,
    epoch: Arc<AtomicU64>,
    timeouts: CdpTimeouts,
    /// Why the actor stopped, so a call issued after it stopped can say so.
    closed: Arc<OnceLock<String>>,
    /// The committed main-frame URL the actor last recorded; read by [`CdpClient::main_url`].
    committed_main: Arc<Mutex<Option<String>>>,
}

impl CdpClient {
    /// Attach to a live DevTools endpoint, waiting up to the startup budget for the handshake: the
    /// first connection races a cold Chrome launch.
    pub(crate) async fn connect(
        url: &str,
        policy: NavigationPolicy,
        cdp_queue_depth: usize,
        cdp_frame_max_bytes: usize,
        timeouts: CdpTimeouts,
    ) -> Result<Self, String> {
        let stream = timeout(timeouts.startup, handshake(url))
            .await
            .map_err(|_| "DevTools websocket startup handshake timed out".to_owned())??;
        Ok(Self::from_stream(
            stream,
            policy,
            cdp_queue_depth,
            cdp_frame_max_bytes,
            timeouts,
        ))
    }

    /// Split a live DevTools websocket and start the reader/actor pair. `cdp_queue_depth`
    /// (`browser.cdpQueueDepth`) is the size of the inbound channel. `cdp_frame_max_bytes`
    /// (`browser.cdpFrameMaxBytes`) is both the largest frame the reader accepts and the byte budget
    /// of frames queued for the actor.
    pub(crate) fn from_stream(
        stream: TcpStream,
        policy: NavigationPolicy,
        cdp_queue_depth: usize,
        cdp_frame_max_bytes: usize,
        timeouts: CdpTimeouts,
    ) -> Self {
        let (read_half, write_half) = tokio::io::split(stream);
        // Unbounded on purpose: its writers are Frank's own calls, already bounded by the call timeout,
        // and the actor re-sends here through a weak sender from inside its own loop, where an
        // awaited send could deadlock.
        let (tx, rx) = mpsc::unbounded_channel();
        let (inbound_tx, inbound_rx) = mpsc::channel(cdp_queue_depth.max(1));
        let budget = Arc::new(Semaphore::new(cdp_frame_max_bytes));
        let next_id = Arc::new(AtomicU64::new(1));
        let epoch = Arc::new(AtomicU64::new(0));
        let closed = Arc::new(OnceLock::new());
        let committed_main = Arc::new(Mutex::new(None));
        let reader = tokio::spawn(reader_loop(
            read_half,
            inbound_tx,
            budget,
            cdp_frame_max_bytes,
        ));
        tokio::spawn(actor_loop(
            write_half,
            rx,
            inbound_rx,
            Arc::clone(&next_id),
            Arc::clone(&epoch),
            policy,
            tx.downgrade(),
            reader,
            timeouts.call,
            Arc::clone(&closed),
            Arc::clone(&committed_main),
        ));
        Self {
            tx,
            next_id,
            epoch,
            timeouts,
            closed,
            committed_main,
        }
    }

    /// Monotonic document-lifecycle counter the actor bumps on navigation and document replacement
    /// so observed refs can be invalidated.
    pub(crate) fn epoch(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.epoch)
    }

    /// The bound one CDP call waits for its reply (`browser.callTimeoutSecs`).
    pub(crate) fn call_timeout(&self) -> Duration {
        self.timeouts.call
    }

    /// The committed main-frame URL the actor last recorded from `Page.frameNavigated`. `None`
    /// before the first commit and after the actor has stopped.
    pub(crate) fn main_url(&self) -> Option<String> {
        self.committed_main
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn closed_error(&self, method: &str) -> String {
        match self.closed.get() {
            Some(reason) => format!("CDP {method} failed: {reason}"),
            None => format!("CDP {method} transport closed"),
        }
    }

    pub(crate) async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.call_message_with_timeout(
            json!({"id": id, "method": method, "params": params}),
            self.timeouts.call,
        )
        .await
    }

    pub(crate) async fn call_startup(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.call_message_with_timeout(
            json!({"id": id, "method": method, "params": params}),
            self.timeouts.startup,
        )
        .await
    }

    pub(crate) async fn call_session(
        &mut self,
        method: &str,
        params: Value,
        session_id: &str,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.call_message_with_timeout(
            json!({"id": id, "method": method, "params": params, "sessionId": session_id}),
            self.timeouts.call,
        )
        .await
    }

    pub(crate) async fn call_session_startup(
        &mut self,
        method: &str,
        params: Value,
        session_id: &str,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.call_message_with_timeout(
            json!({"id": id, "method": method, "params": params, "sessionId": session_id}),
            self.timeouts.startup,
        )
        .await
    }

    async fn call_message_with_timeout(
        &mut self,
        message: Value,
        timeout_duration: Duration,
    ) -> Result<Value, String> {
        let id = message
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| "CDP message missing id".to_owned())?;
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("CDP")
            .to_owned();
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Command::Call {
                id,
                message,
                reply: reply_tx,
            })
            .map_err(|_| self.closed_error(&method))?;
        timeout(timeout_duration, reply_rx)
            .await
            .map_err(|_| format!("CDP {method} timed out"))?
            .map_err(|_| self.closed_error(&method))?
    }
}

/// Reads frames forever and forwards them; owns the read half for its whole life so a frame read
/// is never cancelled mid-sequence by another task.
async fn reader_loop<R>(
    mut read: R,
    tx: mpsc::Sender<Inbound>,
    budget: Arc<Semaphore>,
    max_bytes: usize,
) where
    R: AsyncRead + Unpin,
{
    loop {
        match read_frame(&mut read, &budget, max_bytes).await {
            Ok((opcode, payload, permit)) => {
                // Waits while the actor is behind: backpressure, never a deadlock, because the
                // actor never waits on this task. A dropped actor fails the send and ends the loop.
                if tx
                    .send(Inbound::Frame(opcode, payload, permit))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Err(reason) => {
                // The actor never waits on this task, so this awaited send cannot deadlock. It
                // delivers the close reason after the frames already queued.
                let _ = tx.send(Inbound::Closed(reason)).await;
                break;
            }
        }
    }
}

/// Sole writer and sole dispatcher: routes call responses to their oneshot, services
/// navigation-guard events, and answers control frames.
#[allow(clippy::too_many_arguments)]
async fn actor_loop<W>(
    mut write: W,
    mut rx: mpsc::UnboundedReceiver<Command>,
    mut inbound: mpsc::Receiver<Inbound>,
    next_id: Arc<AtomicU64>,
    epoch: Arc<AtomicU64>,
    policy: NavigationPolicy,
    tx: mpsc::WeakUnboundedSender<Command>,
    reader: tokio::task::JoinHandle<()>,
    call_timeout: Duration,
    closed: Arc<OnceLock<String>>,
    committed_main: Arc<Mutex<Option<String>>>,
) where
    W: AsyncWrite + Unpin + Send,
{
    let mut pending: HashMap<u64, (String, Reply)> = HashMap::new();
    // Fetch interception id -> (redirect-chain depth, URL this hop requested).
    let mut chains: HashMap<String, (u32, String)> = HashMap::new();
    // Fetch id <-> Network id. Fetch ids are not Network ids, so terminal Network events can only
    // reclaim a chain entry through this mapping.
    let mut fetch_net: HashMap<String, String> = HashMap::new();
    let mut net_fetch: HashMap<String, String> = HashMap::new();
    let mut loopback = LoopbackContext::default();
    let mut closed_reason: Option<String> = None;
    loop {
        tokio::select! {
            command = rx.recv() => {
                let Some(command) = command else { break };
                match command {
                    Command::Call { id, message, reply } => {
                        // The caller may already have timed out while this sat queued; never
                        // dispatch a mutation nobody will see.
                        if reply.is_closed() {
                            continue;
                        }
                        let method = message.get("method").and_then(Value::as_str).unwrap_or("CDP").to_owned();
                        match timeout(call_timeout, write_frame(&mut write, message.to_string().as_bytes())).await {
                            Ok(Ok(())) => {
                                if method == "Page.navigate"
                                    && let Some(url) = message.get("params").and_then(|params| params.get("url")).and_then(Value::as_str)
                                {
                                    loopback.navigate(url);
                                }
                                pending.insert(id, (method, reply));
                            }
                            Ok(Err(_)) => {
                                let _ = reply.send(Err(format!("CDP {method} write failed")));
                                break;
                            }
                            Err(_) => {
                                let _ = reply.send(Err(format!("CDP {method} write timed out")));
                                break;
                            }
                        }
                    }
                    Command::FetchContinue { session_id, request_id } => {
                        write_command(&mut write, &next_id, "Fetch.continueRequest", json!({"requestId": request_id}), &session_id).await;
                    }
                    Command::FetchFail { session_id, request_id } => {
                        write_command(&mut write, &next_id, "Fetch.failRequest", json!({"requestId": request_id, "errorReason": "BlockedByClient"}), &session_id).await;
                    }
                    Command::RejectTarget { owner_session, child_session, target_id } => {
                        // Close on the owning session. Never detach and never
                        // runIfWaitingForDebugger: detaching a target held at the debugger
                        // resumes it, which would run the child unguarded. A kind that refuses
                        // closing stays parked.
                        if let Some(target_id) = target_id {
                            write_command(&mut write, &next_id, "Target.closeTarget", json!({"targetId": target_id}), &owner_session).await;
                        }
                        // Terminate the child's own context; a dedicated worker supports
                        // self.close() even while paused, so this is a real rejection.
                        if let Some(child_session) = child_session {
                            write_command(&mut write, &next_id, "Runtime.evaluate", json!({"expression": "self.close()", "returnByValue": true}), &Some(child_session)).await;
                        }
                    }
                }
            }
            frame = inbound.recv() => {
                let Some(frame) = frame else { break };
                match frame {
                    Inbound::Closed(reason) => {
                        closed_reason = Some(reason);
                        break;
                    }
                    // The permit returns the frame's bytes to the budget when the actor is done with it.
                    Inbound::Frame(opcode, payload, _permit) => match opcode {
                        1 => handle_text(&payload, &mut pending, &mut chains, &mut fetch_net, &mut net_fetch, &mut loopback, &policy, &epoch, &committed_main, &tx, call_timeout),
                        8 => break,
                        9 => { let _ = write_control(&mut write, 10, &payload).await; }
                        _ => {}
                    },
                }
            }
        }
    }
    reader.abort();
    let reason = closed_reason
        .as_deref()
        .unwrap_or("DevTools transport closed");
    // A closed page has no committed URL any more.
    *committed_main.lock().unwrap_or_else(PoisonError::into_inner) = None;
    // Set before the actor returns: a caller sees the closed channel only once `rx` drops.
    let _ = closed.set(reason.to_owned());
    fail_all(&mut pending, reason);
}

/// Route one text frame: responses to their pending call, everything else to the event handler.
#[allow(clippy::too_many_arguments)]
fn handle_text(
    payload: &[u8],
    pending: &mut HashMap<u64, (String, Reply)>,
    chains: &mut HashMap<String, (u32, String)>,
    fetch_net: &mut HashMap<String, String>,
    net_fetch: &mut HashMap<String, String>,
    loopback: &mut LoopbackContext,
    policy: &NavigationPolicy,
    epoch: &Arc<AtomicU64>,
    committed_main: &Arc<Mutex<Option<String>>>,
    tx: &mpsc::WeakUnboundedSender<Command>,
    call_timeout: Duration,
) {
    let Ok(text) = std::str::from_utf8(payload) else {
        return;
    };
    let Ok(message) = serde_json::from_str::<Value>(text) else {
        return;
    };
    if let Some(event) = message.get("method").and_then(Value::as_str) {
        handle_event(
            event,
            &message,
            chains,
            fetch_net,
            net_fetch,
            loopback,
            policy,
            epoch,
            committed_main,
            tx,
            call_timeout,
        );
        return;
    }
    let Some(id) = message.get("id").and_then(Value::as_u64) else {
        return;
    };
    let Some((method, reply)) = pending.remove(&id) else {
        return;
    };
    if method == "Page.navigate" {
        loopback.clear_grant();
    }
    let outcome = match message.get("error") {
        Some(error) => Err(format!("CDP {method} failed: {error}")),
        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
    };
    let _ = reply.send(outcome);
}

/// Navigation guard and lifecycle events. The address decision runs on a spawned task so the actor
/// keeps reading; the task re-enters through the command channel, keeping the actor the sole
/// socket writer.
#[allow(clippy::too_many_arguments)]
fn handle_event(
    event: &str,
    message: &Value,
    chains: &mut HashMap<String, (u32, String)>,
    fetch_net: &mut HashMap<String, String>,
    net_fetch: &mut HashMap<String, String>,
    loopback: &mut LoopbackContext,
    policy: &NavigationPolicy,
    epoch: &Arc<AtomicU64>,
    committed_main: &Arc<Mutex<Option<String>>>,
    tx: &mpsc::WeakUnboundedSender<Command>,
    call_timeout: Duration,
) {
    match event {
        "Fetch.requestPaused" => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            let session_id = message
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let Some(request_id) = params
                .get("requestId")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                return;
            };
            let url = params
                .get("request")
                .and_then(|request| request.get("url"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let (depth, redirected_from) = match params.get("redirectedRequestId").and_then(Value::as_str) {
                Some(previous) => {
                    // The predecessor is redirected, so it never reaches a terminal Network event;
                    // reclaim its correlation here.
                    if let Some(network_id) = fetch_net.remove(previous) {
                        net_fetch.remove(&network_id);
                    }
                    let (previous_depth, previous_url) =
                        chains.remove(previous).unwrap_or((0, String::new()));
                    (previous_depth + 1, Some(previous_url))
                }
                None => (0, None),
            };
            // A redirect hop reaches loopback only when the URL it was redirected from is a loopback
            // literal; a first hop asks the loopback context.
            let allow_loopback = match &redirected_from {
                Some(from) => is_loopback_literal(from),
                None => loopback.first_hop_allows(&params),
            };
            // Only track requests we can correlate with a Network id; one without a networkId is
            // never retained (its cleanup path).
            if let Some(network_id) = params
                .get("networkId")
                .and_then(Value::as_str)
                .map(str::to_owned)
            {
                fetch_net.insert(request_id.clone(), network_id.clone());
                net_fetch.insert(network_id, request_id.clone());
                chains.insert(request_id.clone(), (depth, url.clone()));
            }
            if depth > MAX_REDIRECTS {
                if let Some(tx) = tx.upgrade() {
                    let _ = tx.send(Command::FetchFail {
                        session_id,
                        request_id,
                    });
                }
                return;
            }
            let policy = policy.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                let command = match policy.check(&url, call_timeout, allow_loopback).await {
                    Ok(()) => Command::FetchContinue {
                        session_id,
                        request_id,
                    },
                    Err(_) => Command::FetchFail {
                        session_id,
                        request_id,
                    },
                };
                if let Some(tx) = tx.upgrade() {
                    let _ = tx.send(command);
                }
            });
        }
        "Page.frameAttached" => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            loopback.frame_attached(&params);
        }
        "Page.frameNavigated" => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            loopback.frame_navigated(&params);
            *committed_main.lock().unwrap_or_else(PoisonError::into_inner) = loopback.main_url();
            epoch.fetch_add(1, Ordering::Relaxed);
        }
        "Page.documentOpened"
        | "Page.navigatedWithinDocument"
        | "Runtime.executionContextsCleared" => {
            epoch.fetch_add(1, Ordering::Relaxed);
        }
        "Target.attachedToTarget" => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            // Chrome emits this event for our own explicit `Target.attachToTarget` as well as for
            // auto-attached children. Only the latter are held waiting at the debugger; an
            // explicitly attached page (ours) is reported with waitingForDebugger=false and must
            // never be touched.
            if params.get("waitingForDebugger").and_then(Value::as_bool) != Some(true) {
                return;
            }
            let target_id = params
                .get("targetInfo")
                .and_then(|info| info.get("targetId"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            // Fail closed for every auto-attached child, regardless of type: never resume it. The
            // event's top-level sessionId is the session that owns the auto-attach; params.sessionId
            // is the child session.
            let owner_session = message
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let child_session = params
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(tx) = tx.upgrade() {
                let _ = tx.send(Command::RejectTarget {
                    owner_session,
                    child_session,
                    target_id,
                });
            }
            epoch.fetch_add(1, Ordering::Relaxed);
        }
        // Fetch pauses every request; drop its redirect-chain entry once the request completes so
        // the map stays bounded to in-flight requests.
        "Network.loadingFinished" | "Network.loadingFailed" => {
            if let Some(network_id) = message
                .get("params")
                .and_then(|params| params.get("requestId"))
                .and_then(Value::as_str)
                && let Some(request_id) = net_fetch.remove(network_id)
            {
                fetch_net.remove(&request_id);
                chains.remove(&request_id);
            }
        }
        _ => {}
    }
}

async fn write_command<W>(
    write: &mut W,
    next_id: &Arc<AtomicU64>,
    method: &str,
    params: Value,
    session_id: &Option<String>,
) where
    W: AsyncWrite + Unpin,
{
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    let mut message = json!({"id": id, "method": method, "params": params});
    if let Some(session_id) = session_id {
        message["sessionId"] = json!(session_id);
    }
    let _ = write_frame(write, message.to_string().as_bytes()).await;
}

fn fail_all(pending: &mut HashMap<u64, (String, Reply)>, message: &str) {
    for (_, (_, reply)) in pending.drain() {
        let _ = reply.send(Err(message.to_owned()));
    }
}

/// WebSocket handshake against the DevTools endpoint, returning the live stream once the `101`
/// response and accept token are verified.
async fn handshake(url: &str) -> Result<TcpStream, String> {
    let address = url
        .strip_prefix("ws://")
        .ok_or_else(|| "unsupported DevTools websocket URL".to_owned())?;
    let (host_port, path) = address
        .split_once('/')
        .ok_or_else(|| "invalid DevTools websocket URL".to_owned())?;
    let (host, port) = host_port
        .rsplit_once(':')
        .ok_or_else(|| "invalid DevTools websocket address".to_owned())?;
    let port = port.parse::<u16>().map_err(|err| err.to_string())?;
    let path = format!("/{path}");
    let mut stream = TcpStream::connect((host, port))
        .await
        .map_err(|err| err.to_string())?;
    let key = "ZnJhbmtfYnJvd3Nlcl9jZHBfa2V5";
    stream
        .write_all(
            format!(
                "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .map_err(|err| err.to_string())?;
    let mut headers = Vec::new();
    loop {
        let byte = stream.read_u8().await.map_err(|err| err.to_string())?;
        headers.push(byte);
        if headers.ends_with(b"\r\n\r\n") {
            break;
        }
        if headers.len() > 8192 {
            return Err("DevTools websocket handshake headers too large".to_owned());
        }
    }
    let text = String::from_utf8_lossy(&headers);
    if !text.starts_with("HTTP/1.1 101") {
        return Err(format!(
            "DevTools websocket handshake rejected: {}",
            text.lines().next().unwrap_or("")
        ));
    }
    let expected = websocket_accept(key);
    if !text
        .to_ascii_lowercase()
        .contains(&format!("sec-websocket-accept: {expected}").to_ascii_lowercase())
    {
        return Err("DevTools websocket handshake accept mismatch".to_owned());
    }
    Ok(stream)
}

async fn write_frame<W>(write: &mut W, payload: &[u8]) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    write_control(write, 1, payload).await
}

async fn write_control<W>(write: &mut W, opcode: u8, payload: &[u8]) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    let mask = [0x31, 0x72, 0x9a, 0xc4];
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | opcode);
    match payload.len() {
        0..=125 => frame.push(0x80 | payload.len() as u8),
        126..=65535 => {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        _ => {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(&mask);
    frame.extend(
        payload
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index % 4]),
    );
    write.write_all(&frame).await.map_err(|err| err.to_string())
}

/// Reads one frame. Refuses a frame longer than `max_bytes`, then waits for the queued-bytes budget
/// to fit the frame before reading its payload. The returned permit holds those bytes until the
/// actor drops it.
async fn read_frame<R>(
    read: &mut R,
    budget: &Arc<Semaphore>,
    max_bytes: usize,
) -> Result<(u8, Vec<u8>, OwnedSemaphorePermit), String>
where
    R: AsyncRead + Unpin,
{
    let closed = |_| "DevTools transport closed".to_owned();
    let first = read.read_u8().await.map_err(closed)?;
    let second = read.read_u8().await.map_err(closed)?;
    let mut len = u64::from(second & 0x7f);
    if len == 126 {
        len = u64::from(read.read_u16().await.map_err(closed)?);
    } else if len == 127 {
        len = read.read_u64().await.map_err(closed)?;
    }
    if len > max_bytes as u64 {
        return Err(format!(
            "DevTools websocket frame of {len} bytes exceeds browser.cdpFrameMaxBytes ({max_bytes})"
        ));
    }
    let permits = u32::try_from(len).map_err(|_| {
        format!("DevTools websocket frame of {len} bytes does not fit browser.cdpFrameMaxBytes")
    })?;
    let permit = Arc::clone(budget)
        .acquire_many_owned(permits)
        .await
        .map_err(|_| "DevTools transport closed".to_owned())?;
    let mut mask = [0; 4];
    if second & 0x80 != 0 {
        read.read_exact(&mut mask).await.map_err(closed)?;
    }
    let mut payload = vec![0; len as usize];
    read.read_exact(&mut payload).await.map_err(closed)?;
    if second & 0x80 != 0 {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    Ok((first & 0x0f, payload, permit))
}

fn websocket_accept(key: &str) -> String {
    let mut bytes = key.as_bytes().to_vec();
    bytes.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64(&sha1(&bytes))
}

fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let value = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        output.push(TABLE[((value >> 18) & 63) as usize] as char);
        output.push(TABLE[((value >> 12) & 63) as usize] as char);
        output.push(if chunk.len() > 1 {
            TABLE[((value >> 6) & 63) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            TABLE[(value & 63) as usize] as char
        } else {
            '='
        });
    }
    output
}

fn sha1(input: &[u8]) -> [u8; 20] {
    let bit_len = (input.len() as u64) * 8;
    let mut data = input.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    let mut h = [
        0x67452301u32,
        0xefcdab89,
        0x98badcfe,
        0x10325476,
        0xc3d2e1f0,
    ];
    for block in data.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, word) in w.into_iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5a827999),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            (a, b, c, d, e) = (temp, a, b.rotate_left(30), c, d);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0; 20];
    for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        *chunk = word.to_be_bytes();
    }
    out
}
