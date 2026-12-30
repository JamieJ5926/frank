//! Socket Mode: keeps a websocket open, hands each event to the sink, and acks it once delivered.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use anyhow::Result;
use frank_chan_types::{Account, ChanFuture, InboundMessage, InboundSink};
use futures_util::{Sink, SinkExt, StreamExt};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::SlackConfig;
use crate::api::{Api, RateLimited};
use crate::wire::{self, Envelope};

pub(crate) async fn run(
    api: &Api,
    config: &SlackConfig,
    account: &Account,
    sink: &dyn InboundSink,
) -> Result<()> {
    let reconnect = Duration::from_millis(config.reconnect_ms);
    let timeout = Duration::from_secs(config.request_timeout_secs);
    let idle = config.socket_idle_secs.map(Duration::from_secs);
    let mut seen = config.envelope_window.map(Seen::new);
    loop {
        let url = match api.open_connection(&config.app_token).await {
            Ok(url) => url,
            Err(err) if is_auth_failure(&err) => return Err(err),
            Err(err) => {
                let wait = match err.downcast_ref::<RateLimited>() {
                    Some(limited) => match config.retry_after_max_secs {
                        Some(max) => limited.0.min(Duration::from_secs(max)),
                        // No cap configured: the old program ignored Retry-After and waited the reconnect time.
                        None => reconnect,
                    },
                    None => reconnect,
                };
                tokio::time::sleep(wait).await;
                continue;
            }
        };
        session(&url, account, sink, timeout, idle, &mut seen).await?;
        tokio::time::sleep(reconnect).await;
    }
}

/// Envelope ids this receive call has seen, and whether each has been delivered. Slack resends an
/// envelope until it is acked, so a repeat is never queued twice: a delivered one is acked again,
/// and one still queued is left for its own ack. Past `cap`, the oldest delivered id is forgotten;
/// a pending one is kept, so its resend is still recognised.
struct Seen {
    cap: usize,
    order: VecDeque<String>,
    delivered: HashMap<String, bool>,
}

impl Seen {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            order: VecDeque::new(),
            delivered: HashMap::new(),
        }
    }

    fn get(&self, envelope_id: &str) -> Option<bool> {
        self.delivered.get(envelope_id).copied()
    }

    fn record(&mut self, envelope_id: &str, delivered: bool) {
        if let Some(state) = self.delivered.get_mut(envelope_id) {
            *state = delivered;
            return;
        }
        while self.order.len() >= self.cap {
            let Some(pos) = self
                .order
                .iter()
                .position(|id| self.delivered.get(id) == Some(&true))
            else {
                break;
            };
            if let Some(oldest) = self.order.remove(pos) {
                self.delivered.remove(&oldest);
            }
        }
        self.order.push_back(envelope_id.to_owned());
        self.delivered.insert(envelope_id.to_owned(), delivered);
    }
}

/// What the read loop woke for: an in-flight delivery finished, or the websocket produced a frame.
/// `Frame(None)` is the end of the socket, including a silent one past its idle deadline.
enum Wake {
    Delivered(Result<()>),
    Frame(Option<std::result::Result<Message, WsError>>),
}

/// Writes the ack for `envelope_id`. False when the socket is gone or takes no write within `idle`,
/// which is no bound when `idle` is `None`.
async fn send_ack<S>(ws: &mut S, envelope_id: &str, idle: Option<Duration>) -> bool
where
    S: Sink<Message> + Unpin,
{
    let write = ws.send(Message::Text(wire::ack(envelope_id)));
    match idle {
        Some(idle) => matches!(tokio::time::timeout(idle, write).await, Ok(Ok(()))),
        None => write.await.is_ok(),
    }
}

/// Remembers `delivered` for `envelope_id` when de-duplication is on; with it off nothing is kept.
fn record(seen: &mut Option<Seen>, envelope_id: &str, delivered: bool) {
    if let Some(seen) = seen {
        seen.record(envelope_id, delivered);
    }
}

/// Reads one websocket until it ends. A transport failure, a silent socket or a Disconnect envelope
/// stops reading; the caller then reconnects once the messages already received have been delivered
/// and acked. A deliver error is returned as `Err`, and that envelope stays unacked, so Slack resends it.
///
/// An envelope is acked only after its message has been delivered, so Slack believes only what the
/// sink has taken. Its message waits in `queue` behind any turn still running, so deliveries keep
/// their order while the socket keeps being read.
async fn session(
    url: &str,
    account: &Account,
    sink: &dyn InboundSink,
    timeout: Duration,
    idle: Option<Duration>,
    seen: &mut Option<Seen>,
) -> Result<()> {
    let connected = tokio::time::timeout(timeout, tokio_tungstenite::connect_async(url)).await;
    let Ok(Ok((mut ws, _))) = connected else {
        return Ok(());
    };
    let mut queue: VecDeque<(String, InboundMessage)> = VecDeque::new();
    let mut inflight: Option<(String, ChanFuture<'_, Result<()>>)> = None;
    let mut open = true;
    // Acks stop once the socket has ended, gone silent or refused a write: the envelopes stay unacked
    // and Slack resends them to the next connection, where they are acked without a second delivery.
    let mut writable = true;
    // The socket is abandoned once no frame has arrived for `idle`, however many deliveries ran meanwhile.
    let mut deadline = idle.map(|idle| Instant::now() + idle);
    while open || inflight.is_some() || !queue.is_empty() {
        if inflight.is_none()
            && let Some((envelope_id, msg)) = queue.pop_front()
        {
            inflight = Some((envelope_id, sink.deliver(msg)));
        }
        let wake = tokio::select! {
            done = async { (&mut inflight.as_mut().expect("guarded by the arm condition").1).await },
                if inflight.is_some() => Wake::Delivered(done),
            frame = ws.next(), if open => Wake::Frame(frame),
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if open && deadline.is_some() => Wake::Frame(None),
        };
        match wake {
            Wake::Delivered(done) => {
                let (envelope_id, _) = inflight.take().expect("a delivery was in flight");
                done?;
                record(seen, &envelope_id, true);
                if writable && !send_ack(&mut ws, &envelope_id, idle).await {
                    open = false;
                    writable = false;
                }
            }
            Wake::Frame(frame) => {
                deadline = idle.map(|idle| Instant::now() + idle);
                let frame = match frame {
                    Some(Ok(frame)) => frame,
                    _ => {
                        open = false;
                        writable = false;
                        continue;
                    }
                };
                if !matches!(frame, Message::Text(_)) {
                    continue;
                }
                let Ok(raw) = frame.to_text() else {
                    open = false;
                    continue;
                };
                // A frame with no parsable envelope has no envelope_id to ack, so it is skipped, not fatal.
                let Ok(envelope) = wire::parse(raw) else {
                    continue;
                };
                match envelope {
                    Envelope::Hello | Envelope::Other => {}
                    Envelope::Disconnect => open = false,
                    Envelope::EventsApi {
                        envelope_id,
                        payload,
                    } => {
                        let known = seen.as_ref().and_then(|seen| seen.get(&envelope_id));
                        let ack_now = match known {
                            // Delivered before: Slack resent it, so the earlier ack did not arrive.
                            Some(true) => true,
                            // Still queued or in flight: its own ack follows the delivery.
                            Some(false) => false,
                            None => match wire::to_inbound(&payload, account) {
                                Some(msg) => {
                                    record(seen, &envelope_id, false);
                                    queue.push_back((envelope_id.clone(), msg));
                                    false
                                }
                                // An event with no message to deliver is done once it is read.
                                None => {
                                    record(seen, &envelope_id, true);
                                    true
                                }
                            },
                        };
                        if ack_now && !send_ack(&mut ws, &envelope_id, idle).await {
                            open = false;
                            writable = false;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn is_auth_failure(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    [
        "invalid_auth",
        "not_authed",
        "token_revoked",
        "not_allowed_token_type",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}
