//! The live seam between one connection and the caller that drives it.
//!
//! A chat scene both writes commands and reads the session's events while a turn runs, and it
//! steers the turn from the same task that is drawing the events. One `&mut Client` cannot serve
//! both, so a [`Host`] owns the connection in a background task: a caller sends a request and
//! awaits its answer by id, and every event, turn notice and stream chunk the daemon broadcasts
//! arrives on one queue.
//!
//! Source: old Frank `crates/frank_chat/src/host.rs` (the seam between the loop and the scene) and
//! `host/wall_clock.rs`. Only the seam shape is lifted: replies are correlated by the id
//! `frank_rpc::protocol` already carries, not by old Frank's scene calls.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::bind::Silence;
use crate::client::{ClientError, decode_record};
use crate::commands::entries::Op;
use crate::commands::status;
use crate::protocol::{BtwOutcome, Request, ServerMsg};
use crate::transport::{
    BadRecord, TcpTransport, Transport, UnixTransport, is_bad_record, refusal_as_bad_record,
};
use frank_types::Question;

/// The text of a call that gave up waiting for the daemon. Chat tells this from a dead socket.
pub const CALL_TIMED_OUT: &str = "daemon call timed out";

/// Reader of the chat-call deadline (`rpc.callTimeoutSecs`). This crate does not read the settings
/// row. Absent, or a zero duration, means `Host::call` and the bind calls wait with no deadline.
/// `frank-chan` installs a constant one and `frank-runtime`'s `install_wire_cap` installs the
/// settings value.
static CALL_DEADLINE: OnceLock<fn() -> Duration> = OnceLock::new();

/// Installs the reader of the chat-call deadline. The first install wins. The binary that loads
/// the settings row installs it at startup, as it does for the record cap.
pub fn install_call_deadline(read: fn() -> Duration) {
    let _ = CALL_DEADLINE.set(read);
}

/// The installed deadline, or `None` when none was installed or the installed value is zero.
pub(crate) fn configured_call_deadline() -> Option<Duration> {
    let limit = CALL_DEADLINE.get().map(|read| read())?;
    if limit.is_zero() { None } else { Some(limit) }
}

/// True when `error` is a chat call that gave up at the installed deadline, not a socket that died.
pub fn is_call_timeout(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::TimedOut && error.to_string() == CALL_TIMED_OUT
}

/// The error a call returns when its deadline passes before the daemon answers.
pub(crate) fn call_timed_out() -> ClientError {
    ClientError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        CALL_TIMED_OUT,
    ))
}

/// A message the daemon broadcast to this connection rather than answering a request.
#[derive(Debug, Clone, PartialEq)]
pub enum Broadcast {
    /// One agent event of a running turn. Boxed because an event is more than twenty times the
    /// size of the notices beside it, and every queue slot would carry that size.
    Event(Box<frank_types::AgentEvent>),
    /// A turn began.
    TurnStarted,
    /// A turn ended, under the id the daemon gave it, with its error text when it ended on one.
    TurnEnded { turn: String, error: Option<String> },
    /// What the session is doing, and the generation of the conversation the client's copy was
    /// built from. A generation the client did not adopt means it reattaches.
    Status {
        session: String,
        status: crate::protocol::SessionStatus,
    },
    /// A submission this client sent with an id landed as `message`, with the id echoed back. It
    /// arrives before the `event` carrying the same user message. Boxed like an event, for the same
    /// reason: a message dwarfs the notices beside it.
    Submitted {
        client_id: String,
        message: Box<frank_types::Message>,
    },
    /// A chunk of a `!` bash run's output.
    Chunk(String),
    /// The daemon is waking the idle session with these background-job messages; the turn it runs
    /// follows as `TurnStarted`.
    Wake(Vec<frank_types::Message>),
    /// The daemon asks this chat to restart onto the installed build.
    RefreshBuild,
    /// The daemon tells this chat its look files moved, so it re-reads them now instead of at its
    /// next `chat.lookPollMs` tick.
    LookChanged,
    /// The daemon dropped `missed` events for this connection because its queue was full. The chat
    /// refetches its session snapshot; the connection stays open.
    Resync { missed: u64 },
    /// The daemon is about to exec onto `build`, the build it moves to.
    Reloading { build: String },
    /// The daemon asks the user a question the session's agent put through its `ask` tool. The
    /// client answers with `Op::Answer` carrying the same `ask` number.
    Ask {
        ask: u64,
        id: String,
        questions: Vec<Question>,
        other_label: String,
        preview: Option<String>,
    },
    /// The ask numbered `ask` was answered by another client or ended with its turn.
    AskClosed { ask: u64 },
    /// A `/btw` side question ended: its answer, a failure, or the user's Esc.
    Btw(BtwOutcome),
    /// Another client changed the session's queues: the steering messages and the follow-ups now
    /// waiting, oldest first. The receiver draws these as its own queued rows.
    Queue {
        steers: Vec<String>,
        follow_ups: Vec<String>,
    },
    /// A session-wide error the daemon sent with no request id, such as a push it refused for the
    /// record cap. No request waits on it.
    Warning(String),
}

impl Broadcast {
    /// True for a notice about the whole connection, not one session, so a session switch or a
    /// resync keeps it.
    fn is_connection_wide(&self) -> bool {
        matches!(self, Self::RefreshBuild | Self::LookChanged)
    }
}

/// The latest panel document a subscribed connection received.
pub type FeedDocument = Option<Box<frank_panel_wire::PanelState>>;

/// How many characters of a skipped daemon record the log line shows. A constant, not a setting:
/// frank-rpc has no config handle (its AGENTS.md layer row allows none).
const DECODE_PREVIEW_CHARS: usize = 120;

type Pending = (Request, oneshot::Sender<Result<ServerMsg, ClientError>>);

/// The sending end of one of the host's queues: bounded at the depth the caller passes, or
/// unbounded at 0.
enum QueueTx<T> {
    Bound(mpsc::Sender<T>),
    Unbound(mpsc::UnboundedSender<T>),
}

// Hand-written so that cloning a queue does not require its message to be `Clone`.
impl<T> Clone for QueueTx<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Bound(tx) => Self::Bound(tx.clone()),
            Self::Unbound(tx) => Self::Unbound(tx.clone()),
        }
    }
}

impl<T> QueueTx<T> {
    /// Queues `value` without waiting. A full bounded queue and a closed one both refuse it.
    fn try_send(&self, value: T) -> Result<(), mpsc::error::TrySendError<T>> {
        match self {
            Self::Bound(tx) => tx.try_send(value),
            Self::Unbound(tx) => tx
                .send(value)
                .map_err(|error| mpsc::error::TrySendError::Closed(error.0)),
        }
    }
}

/// The receiving end of one of the host's queues, matching its [`QueueTx`].
enum QueueRx<T> {
    Bound(mpsc::Receiver<T>),
    Unbound(mpsc::UnboundedReceiver<T>),
}

impl<T> QueueRx<T> {
    async fn recv(&mut self) -> Option<T> {
        match self {
            Self::Bound(rx) => rx.recv().await,
            Self::Unbound(rx) => rx.recv().await,
        }
    }

    fn try_recv(&mut self) -> Result<T, mpsc::error::TryRecvError> {
        match self {
            Self::Bound(rx) => rx.try_recv(),
            Self::Unbound(rx) => rx.try_recv(),
        }
    }
}

/// A queue of `depth` messages, or an unbounded one at 0. The only place either kind is made.
fn queue<T>(depth: usize) -> (QueueTx<T>, QueueRx<T>) {
    if depth == 0 {
        let (tx, rx) = mpsc::unbounded_channel();
        (QueueTx::Unbound(tx), QueueRx::Unbound(rx))
    } else {
        let (tx, rx) = mpsc::channel(depth);
        (QueueTx::Bound(tx), QueueRx::Bound(rx))
    }
}

/// The reading end of the broadcast queue, with how many broadcasts the reader has taken from it.
/// A resync marker carries the router's count, so `read` says where the marker falls in the queue.
struct Inbox {
    queue: QueueRx<Broadcast>,
    read: u64,
    /// The connection-wide notices a marker passed over, handed out before anything else.
    kept: VecDeque<Broadcast>,
}

/// A drop point the router sent. `before` counts the broadcasts the router had queued when it sent
/// this marker. `missed` is a resync: the daemon dropped that many events. `None` is silent: an
/// `Attached` reply moved the connection to another session, so what is queued belongs to the old one.
struct Marker {
    missed: Option<u64>,
    before: u64,
}

/// The reading end of the markers. `pending` counts the resync markers the router has sent and the
/// reader has not taken yet. A full broadcast queue drops the event and owes a resync marker when this
/// is zero; while it is above zero, the resync already owed covers the drop, so no second marker is sent.
/// The resync refetches the snapshot that covers the dropped event.
struct Markers {
    rx: mpsc::UnboundedReceiver<Marker>,
    pending: Arc<AtomicU64>,
}

/// A handle to one connection that a task beside the loop's own can call on. It shares the request
/// queue and the id counter with its [`Host`], so a call made from another task is ordered with the
/// loop's calls and answered on the same connection.
#[derive(Clone)]
pub struct Caller {
    requests: QueueTx<Pending>,
    next_id: Arc<AtomicU64>,
}

impl Caller {
    /// Sends one op and awaits the daemon's answer to it. `NotRunning` means the request never left
    /// this process, because the connection had closed before it or its queue was full.
    pub async fn call(&self, op: Op) -> Result<ServerMsg, ClientError> {
        call(
            &self.requests,
            &self.next_id,
            op,
            configured_call_deadline(),
        )
        .await
    }

    /// [`Caller::call`], but gives up after `deadline` with an `Io` error of kind `TimedOut`.
    pub async fn call_within(&self, op: Op, deadline: Duration) -> Result<ServerMsg, ClientError> {
        call(&self.requests, &self.next_id, op, Some(deadline)).await
    }
}

/// How often a reattach redials a daemon that does not answer yet, and the pause before each redial.
pub const REATTACH_POLL: Duration = Duration::from_millis(100);

/// One connection, driven from a background task. [`Host::rejoin`] swaps in a new connection to
/// the same socket, so a reader of the feed or the broadcast queue keeps one handle across a
/// daemon replacement.
pub struct Host {
    requests: Mutex<QueueTx<Pending>>,
    broadcasts: tokio::sync::Mutex<Inbox>,
    /// The resync markers the router sends, each with the count of broadcasts it queued before it.
    /// Read ahead of `broadcasts`, and never refused by a full queue.
    resyncs: tokio::sync::Mutex<Markers>,
    feed: watch::Receiver<FeedDocument>,
    feed_tx: Arc<watch::Sender<FeedDocument>>,
    next_id: Arc<AtomicU64>,
    /// The depth each queue of a connection is bounded by, retained for [`Host::rejoin`].
    depth: usize,
    task: Mutex<JoinHandle<()>>,
    /// Held across a whole swap, so two swaps never interleave their abort and their install.
    swaps: tokio::sync::Mutex<()>,
}

impl Host {
    /// Connects to the daemon on `socket` and starts the task that drives the connection. `depth`
    /// bounds each queue: see [`Host::spawn`].
    pub async fn connect(socket: &Path, depth: usize) -> Result<Self, ClientError> {
        let transport = UnixTransport::connect(socket).await?;
        Ok(Self::spawn(transport, depth))
    }

    /// Starts the driving task on an open transport. `depth` bounds the request and the broadcast
    /// queues at that many messages each, and 0 leaves them unbounded. A call on a full request
    /// queue fails with `NotRunning`; a full broadcast queue drops the event and owes a resync, and
    /// the connection ends only when the queues are closed.
    pub fn spawn<T: Transport + 'static>(transport: T, depth: usize) -> Self {
        let (feed_tx, feed) = watch::channel(None);
        let feed_tx = Arc::new(feed_tx);
        let (requests, broadcasts, resyncs, task) = start(transport, &feed_tx, depth);
        Self {
            requests: Mutex::new(requests),
            broadcasts: tokio::sync::Mutex::new(Inbox {
                queue: broadcasts,
                read: 0,
                kept: VecDeque::new(),
            }),
            resyncs: tokio::sync::Mutex::new(resyncs),
            feed,
            feed_tx,
            next_id: Arc::new(AtomicU64::new(1)),
            depth,
            task: Mutex::new(task),
            swaps: tokio::sync::Mutex::new(()),
        }
    }

    /// True once the connection has closed: a request now fails with `NotRunning` without being
    /// sent, and the broadcast queue ends.
    pub fn is_closed(&self) -> bool {
        self.task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_finished()
    }

    /// Replaces the connection with a new one to `socket`. Requests still waiting on the old
    /// connection fail, and broadcasts the old one queued and nobody read are dropped, because
    /// the caller refetches its state from the daemon it rejoined. The feed keeps its last
    /// document until the new daemon pushes one.
    pub async fn rejoin(&self, socket: &Path) -> Result<(), ClientError> {
        let transport = UnixTransport::connect(socket).await?;
        self.swap(transport).await
    }

    /// Replaces the connection with a new one to `addr` (`ip:port`), a daemon's TCP listener. The
    /// hello this connection's caller sends must present the host token, which the daemon checks
    /// because this transport is not the local socket. Requests still waiting on the old connection
    /// fail, and unread broadcasts are dropped, exactly as [`Host::rejoin`] does.
    pub async fn rejoin_tcp(&self, addr: &str) -> Result<(), ClientError> {
        let transport = TcpTransport::connect(addr).await?;
        self.swap(transport).await
    }

    /// Swaps `transport` in as the connection this host drives, and aborts the task that drove the
    /// old one. The old task is aborted before the broadcast lock is taken: a reader parked on the
    /// old queue holds that lock until the old task drops its sender. The new channels and task are
    /// installed under that lock, so a reader or caller never sees one swap's channels beside
    /// another swap's task. A swap dropped while it waits on the lock leaves the host closed, not
    /// half-swapped: the old task is gone and nothing new was installed.
    async fn swap<T: Transport + 'static>(&self, transport: T) -> Result<(), ClientError> {
        let _serial = self.swaps.lock().await;
        self.task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .abort();
        let mut inbox = self.broadcasts.lock().await;
        let mut markers = self.resyncs.lock().await;
        let (requests, broadcasts, resyncs, task) = start(transport, &self.feed_tx, self.depth);
        *inbox = Inbox {
            queue: broadcasts,
            read: 0,
            kept: VecDeque::new(),
        };
        *markers = resyncs;
        *self.requests.lock().unwrap_or_else(PoisonError::into_inner) = requests;
        *self.task.lock().unwrap_or_else(PoisonError::into_inner) = task;
        Ok(())
    }

    /// The latest panel document the daemon pushed, or `None` before the first one. Borrowed, so
    /// a reader never copies the document; drop the guard before awaiting.
    pub fn feed(&self) -> watch::Ref<'_, FeedDocument> {
        self.feed.borrow()
    }

    /// Sends one op and awaits the daemon's answer to it. `NotRunning` means the request never
    /// left this process, because the connection had closed before it or its queue was full.
    pub async fn call(&self, op: Op) -> Result<ServerMsg, ClientError> {
        let requests = self
            .requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        call(&requests, &self.next_id, op, configured_call_deadline()).await
    }

    /// [`Host::call`], but gives up after `deadline` with an `Io` error of kind `TimedOut`. The
    /// request stays queued on the daemon; its late answer is dropped.
    pub async fn call_within(&self, op: Op, deadline: Duration) -> Result<ServerMsg, ClientError> {
        let requests = self
            .requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        call(&requests, &self.next_id, op, Some(deadline)).await
    }

    /// A handle another task can call on: the same connection, without the broadcast queue.
    pub fn caller(&self) -> Caller {
        Caller {
            requests: self
                .requests
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            next_id: Arc::clone(&self.next_id),
        }
    }

    /// The next message the daemon broadcast, or `None` once the connection closed. One consumer at
    /// a time: a chat reads this from the turn it runs, and never from two turns at once.
    pub async fn next_broadcast(&self) -> Option<Broadcast> {
        let mut inbox = self.broadcasts.lock().await;
        let mut markers = self.resyncs.lock().await;
        // Markers go first. A resync means the daemon dropped events, so the client refetches its
        // snapshot. Only the broadcasts queued before the marker are dropped: `before` counts them and
        // `read` counts what the reader already took. Everything the daemon sent after the marker stays
        // queued and is read next. A connection-wide notice the marker passed over is read before both.
        loop {
            if let Some(broadcast) = inbox.kept.pop_front() {
                return Some(broadcast);
            }
            tokio::select! {
                biased;
                Some(marker) = markers.rx.recv() => {
                    drop_before(&mut inbox, marker.before);
                    if let Some(missed) = marker.missed {
                        markers.pending.fetch_sub(1, Ordering::Relaxed);
                        return Some(Broadcast::Resync { missed });
                    }
                }
                broadcast = inbox.queue.recv() => {
                    // The queue is closed and empty: the connection is over.
                    let Some(broadcast) = broadcast else {
                        return None;
                    };
                    inbox.read += 1;
                    return Some(broadcast);
                }
            }
        }
    }

    /// Drops the broadcasts queued and not read yet, so a follow that starts after this call sees only
    /// what the daemon sends from now on.
    pub async fn discard_broadcasts(&self) {
        let mut inbox = self.broadcasts.lock().await;
        let mut markers = self.resyncs.lock().await;
        clear_queue(&mut inbox);
        inbox.kept.clear();
        while let Ok(marker) = markers.rx.try_recv() {
            if marker.missed.is_some() {
                markers.pending.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
}

/// Drops the broadcasts the router queued before the marker that counts `before`, and no later one,
/// except the connection-wide notices, which move to `kept`. The caller holds the inbox's lock.
fn drop_before(inbox: &mut Inbox, before: u64) {
    while inbox.read < before {
        let Ok(broadcast) = inbox.queue.try_recv() else {
            break;
        };
        inbox.read += 1;
        if broadcast.is_connection_wide() {
            inbox.kept.push_back(broadcast);
        }
    }
}

/// Drops every broadcast queued and not read yet, counting each as read. The caller holds the inbox's lock.
fn clear_queue(inbox: &mut Inbox) {
    while inbox.queue.try_recv().is_ok() {
        inbox.read += 1;
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.task
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .abort();
    }
}

/// Sends one op on `requests` and awaits its answer, or gives up after `deadline` when one is
/// given. For an attach or open the deadline bounds the daemon's silence, not the wait: see
/// [`Silence`]. The id comes from the host's counter, so a caller beside the loop's own never reuses one.
async fn call(
    requests: &QueueTx<Pending>,
    next_id: &AtomicU64,
    op: Op,
    deadline: Option<Duration>,
) -> Result<ServerMsg, ClientError> {
    let (tx, rx) = oneshot::channel();
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    let deadline = if waits_for_its_work(&op) {
        None
    } else {
        deadline
    };
    let binds = matches!(op, Op::Attach(_) | Op::Open(_));
    requests
        .try_send((Request { id, op }, tx))
        .map_err(|_| ClientError::NotRunning)?;
    let reply = match deadline {
        Some(limit) if binds => reply_while_heard(requests, next_id, rx, limit).await?,
        Some(limit) => tokio::time::timeout(limit, rx)
            .await
            .map_err(|_| call_timed_out())?,
        None => rx.await,
    };
    reply.map_err(|_| ClientError::NotRunning)?
}

/// Waits for a bind's `reply`, probing the daemon with `status` through the same queue while it
/// stays quiet, and gives up after `limit` with no probe answered: see [`Silence`]. A probe
/// answer that comes after the bind's reply finds its waiter gone and is dropped.
async fn reply_while_heard(
    requests: &QueueTx<Pending>,
    next_id: &AtomicU64,
    mut reply: oneshot::Receiver<Result<ServerMsg, ClientError>>,
    limit: Duration,
) -> Result<Result<Result<ServerMsg, ClientError>, oneshot::error::RecvError>, ClientError> {
    let mut silence = Silence::new(limit);
    let mut probe: Option<oneshot::Receiver<Result<ServerMsg, ClientError>>> = None;
    loop {
        // Read before the select, whose probe arm borrows `probe` mutably.
        let wake = silence.wake(probe.is_some());
        tokio::select! {
            biased;
            answer = &mut reply => return Ok(answer),
            answered = async {
                match probe.as_mut() {
                    Some(probe) => probe.await,
                    None => std::future::pending().await,
                }
            } => {
                probe = None;
                // An error here is still the daemon's answer; a dropped channel is not one.
                match answered {
                    Ok(_) => silence.heard(),
                    Err(_) => silence.defer(),
                }
            }
            () = tokio::time::sleep_until(wake) => {
                if silence.expired() {
                    return Err(call_timed_out());
                }
                let (tx, rx) = oneshot::channel();
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                let op = Op::Status(status::Status {});
                // A full or closed queue drops `tx`, which reads above as a probe not answered.
                let _ = requests.try_send((Request { id, op }, tx));
                probe = Some(rx);
            }
        }
    }
}

/// A reply that is the finished work, not a control answer. Bounding these at the chat-call
/// deadline would report failure while the daemon went on running the command.
pub fn waits_for_its_work(op: &Op) -> bool {
    let Op::Rpc(rpc) = op else {
        return false;
    };
    matches!(
        serde_json::from_str::<crate::commands::entries::RpcCommand>(&rpc.command),
        Ok(crate::commands::entries::RpcCommand::Bash(_)
            | crate::commands::entries::RpcCommand::Compact(_)
            | crate::commands::entries::RpcCommand::Handoff(_))
    )
}

/// Starts the task that drives `transport`, and returns the handles that reach it.
fn start<T: Transport + 'static>(
    transport: T,
    feed: &Arc<watch::Sender<FeedDocument>>,
    depth: usize,
) -> (
    QueueTx<Pending>,
    QueueRx<Broadcast>,
    Markers,
    JoinHandle<()>,
) {
    let (requests, request_rx) = queue(depth);
    let (broadcast_tx, broadcast_rx) = queue(depth);
    let (resync_tx, resync_rx) = mpsc::unbounded_channel();
    let resync_pending = Arc::new(AtomicU64::new(0));
    let task = tokio::spawn(drive(
        transport,
        request_rx,
        broadcast_tx,
        resync_tx,
        Arc::clone(&resync_pending),
        Arc::clone(feed),
    ));
    let markers = Markers {
        rx: resync_rx,
        pending: resync_pending,
    };
    (requests, broadcast_rx, markers, task)
}

/// Reads one line at a time and routes it: a reply to the request waiting on its id, a broadcast to
/// the queue. The reply map is the only state, so a late answer to a cancelled request is dropped
/// rather than mistaken for another request's.
async fn drive<T: Transport>(
    mut transport: T,
    mut requests: QueueRx<Pending>,
    broadcasts: QueueTx<Broadcast>,
    resyncs: mpsc::UnboundedSender<Marker>,
    resync_pending: Arc<AtomicU64>,
    feed: Arc<watch::Sender<FeedDocument>>,
) {
    let mut pending: HashMap<u64, oneshot::Sender<Result<ServerMsg, ClientError>>> = HashMap::new();
    let mut logged = false;
    let mut unknown_logged = false;
    let mut routed = Routed::default();
    loop {
        tokio::select! {
            Some((request, reply)) = requests.recv() => {
                pending.insert(request.id, reply);
                match serde_json::to_string(&request) {
                    Ok(line) => {
                        if let Err(error) = transport.send_line(request.op.name(), &line, false).await {
                            // A refused request wrote nothing, so only its own waiter fails.
                            if is_bad_record(&error) {
                                if let Some(reply) = pending.remove(&request.id) {
                                    let _ = reply.send(Err(ClientError::Io(error)));
                                }
                            } else {
                                fail(&mut pending, error);
                            }
                        }
                    }
                    Err(error) => {
                        if let Some(reply) = pending.remove(&request.id) {
                            let _ = reply.send(Err(ClientError::Protocol(format!("encode request: {error}"))));
                        }
                    }
                }
            }
            line = transport.recv_line() => {
                let message = match line {
                    Ok(Some(line)) => match decode_record(&line, &mut unknown_logged) {
                        Ok(Some(message)) => message,
                        Ok(None) => continue,
                        Err(error) => {
                            if !std::mem::replace(&mut logged, true) {
                                let preview: String = line.chars().take(DECODE_PREVIEW_CHARS).collect();
                                eprintln!("frank: skipped a daemon record this client cannot decode ({error}): {preview}");
                            }
                            // The line is already consumed, so the next record still reads in step.
                            let named = serde_json::from_str::<serde_json::Value>(&line)
                                .ok()
                                .and_then(|value| value.get("id")?.as_u64());
                            if let Some(reply) = named.and_then(|id| pending.remove(&id)) {
                                let _ = reply.send(Err(ClientError::Protocol(format!("decode reply: {error}"))));
                            }
                            continue;
                        }
                    },
                    Ok(None) => {
                        fail(&mut pending, std::io::Error::from(std::io::ErrorKind::BrokenPipe));
                        return;
                    }
                    Err(error) => {
                        fail(&mut pending, error);
                        return;
                    }
                };
                if let ServerMsg::FeedPatch { patch } = message {
                    let mut failure = None;
                    feed.send_if_modified(|current| match current.as_mut().map(|state| patch.apply(state)) {
                        Some(Ok(())) => true,
                        Some(Err(error)) => {
                            failure = Some(error.to_string());
                            false
                        }
                        None => {
                            failure = Some("a panel patch arrived before a panel document".to_owned());
                            false
                        }
                    });
                    // A patch that does not apply leaves a document the daemon no longer
                    // describes, so the connection ends rather than keep serving it.
                    if let Some(reason) = failure {
                        fail(&mut pending, std::io::Error::new(std::io::ErrorKind::InvalidData, reason));
                        return;
                    }
                    continue;
                }
                if !route(
                    message,
                    &mut pending,
                    &broadcasts,
                    &resyncs,
                    &resync_pending,
                    &feed,
                    &mut routed,
                ) {
                    fail(&mut pending, std::io::Error::other("the broadcast queue is closed"));
                    return;
                }
            }
            else => return,
        }
    }
}

/// What the router remembers of one connection's records.
#[derive(Default)]
struct Routed {
    /// Broadcasts queued so far.
    queued: u64,
    /// The session the last `Attached` reply or `Status` message named.
    attached: Option<String>,
}

/// Hands `message` to the request waiting on its id, or to the broadcast queue when it answers no
/// request. Returns false only when a queue is closed, which ends the connection. A full broadcast
/// queue drops the event and owes a resync marker, so the next read refetches the snapshot that covers
/// it. A resync marker goes to its own unbounded queue, so it is never refused; it carries `queued`, the
/// broadcasts this router has queued so far, which the reader compares with what it has taken. An
/// `Attached` naming another session than the last one sends a silent marker ahead of its reply.
fn route(
    message: ServerMsg,
    pending: &mut HashMap<u64, oneshot::Sender<Result<ServerMsg, ClientError>>>,
    broadcasts: &QueueTx<Broadcast>,
    resyncs: &mpsc::UnboundedSender<Marker>,
    resync_pending: &AtomicU64,
    feed: &watch::Sender<FeedDocument>,
    routed: &mut Routed,
) -> bool {
    let mut deliver = |broadcast: Broadcast| match broadcasts.try_send(broadcast) {
        Ok(()) => {
            routed.queued += 1;
            true
        }
        // A full queue drops the event. It owes a resync unless one is already pending, which covers this
        // drop too: the snapshot that resync refetches includes it. Only a closed queue ends the connection.
        Err(mpsc::error::TrySendError::Full(_)) => {
            if resync_pending.load(Ordering::Relaxed) == 0 {
                resync_pending.fetch_add(1, Ordering::Relaxed);
                let marker = Marker {
                    missed: Some(1),
                    before: routed.queued,
                };
                if resyncs.send(marker).is_err() {
                    resync_pending.fetch_sub(1, Ordering::Relaxed);
                    return false;
                }
            }
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    };
    // A panel document answers no request: the latest one is stored for `Host::feed`.
    let message = match message {
        ServerMsg::Feed { state } => {
            feed.send_replace(Some(state));
            return true;
        }
        other => other,
    };
    let answer = match &message {
        ServerMsg::Event { event } => {
            return deliver(Broadcast::Event(Box::new(event.clone())));
        }
        ServerMsg::Queue { steers, follow_ups } => {
            return deliver(Broadcast::Queue {
                steers: steers.clone(),
                follow_ups: follow_ups.clone(),
            });
        }
        ServerMsg::TurnStarted => return deliver(Broadcast::TurnStarted),
        ServerMsg::Status { session, status } => {
            routed.attached = Some(session.clone());
            return deliver(Broadcast::Status {
                session: session.clone(),
                status: status.clone(),
            });
        }
        ServerMsg::TurnEnded { turn, error } => {
            return deliver(Broadcast::TurnEnded {
                turn: turn.clone(),
                error: error.clone(),
            });
        }
        ServerMsg::Submitted { client_id, message } => {
            return deliver(Broadcast::Submitted {
                client_id: client_id.clone(),
                message: Box::new(message.clone()),
            });
        }
        ServerMsg::Chunk { text } => return deliver(Broadcast::Chunk(text.clone())),
        ServerMsg::Wake { messages } => {
            return deliver(Broadcast::Wake(messages.clone()));
        }
        ServerMsg::RefreshBuild => return deliver(Broadcast::RefreshBuild),
        ServerMsg::LookChanged => return deliver(Broadcast::LookChanged),
        ServerMsg::Resync { missed } => {
            // One pending resync already covers every event the daemon dropped; a flood of output
            // sends a resync before each message, and each extra marker would cost a reattach.
            if resync_pending.load(Ordering::Relaxed) > 0 {
                return true;
            }
            resync_pending.fetch_add(1, Ordering::Relaxed);
            let marker = Marker {
                missed: Some(*missed),
                before: routed.queued,
            };
            if resyncs.send(marker).is_err() {
                resync_pending.fetch_sub(1, Ordering::Relaxed);
                return false;
            }
            return true;
        }
        ServerMsg::Reloading { build } => {
            return deliver(Broadcast::Reloading {
                build: build.clone(),
            });
        }
        ServerMsg::Ask {
            ask,
            id,
            questions,
            other_label,
            preview,
        } => {
            return deliver(Broadcast::Ask {
                ask: *ask,
                id: id.clone(),
                questions: questions.clone(),
                other_label: other_label.clone(),
                preview: preview.clone(),
            });
        }
        ServerMsg::AskClosed { ask } => {
            return deliver(Broadcast::AskClosed { ask: *ask });
        }
        ServerMsg::Btw { outcome } => {
            return deliver(Broadcast::Btw(outcome.clone()));
        }
        // The daemon gives up the old session's subscription before it writes this reply, so the
        // session broadcasts queued now are the old session's and are dropped; the two
        // connection-wide notices are kept. The marker goes before the caller learns of the
        // move. It is not counted in `resync_pending`: no refetch would cover a later drop.
        ServerMsg::Attached { id, session, .. } => {
            if routed.attached.as_deref() != Some(session.id.as_str())
                && routed.attached.replace(session.id.clone()).is_some()
            {
                let marker = Marker {
                    missed: None,
                    before: routed.queued,
                };
                if resyncs.send(marker).is_err() {
                    return false;
                }
            }
            Some(*id)
        }
        ServerMsg::Hello { id, .. }
        | ServerMsg::Ok { id }
        | ServerMsg::Sessions { id, .. }
        | ServerMsg::SessionsPruned { id, .. }
        | ServerMsg::Rpc { id, .. }
        | ServerMsg::Journal { id, .. }
        | ServerMsg::Checkout { id, .. }
        | ServerMsg::LaneFetched { id, .. }
        | ServerMsg::LaneLanded { id, .. }
        | ServerMsg::LaneSpawned { id, .. }
        | ServerMsg::LanesRevived { id, .. }
        | ServerMsg::Lanes { id, .. }
        | ServerMsg::Owner { id, .. }
        | ServerMsg::LaneSent { id }
        | ServerMsg::LaneServices { id, .. }
        | ServerMsg::Board { id, .. }
        | ServerMsg::Boards { id, .. }
        | ServerMsg::Playbooks { id, .. }
        | ServerMsg::Approvals { id, .. }
        | ServerMsg::Receipts { id, .. }
        | ServerMsg::MailInbox { id, .. }
        | ServerMsg::Asks { id, .. }
        | ServerMsg::Inbox { id, .. }
        | ServerMsg::Agents { id, .. }
        | ServerMsg::ChatStarted { id, .. }
        | ServerMsg::RefreshReport { id, .. }
        | ServerMsg::ReloadReport { id, .. }
        | ServerMsg::DaemonStatus { id, .. }
        | ServerMsg::Paused { id, .. }
        | ServerMsg::Resumed { id }
        | ServerMsg::Awake { id, .. }
        | ServerMsg::Schedules { id, .. } => Some(*id),
        // Taken above, and a patch in `drive`; the arm keeps the match exhaustive.
        ServerMsg::Feed { .. } | ServerMsg::FeedPatch { .. } => return true,
        ServerMsg::Warning { message } => return deliver(Broadcast::Warning(message.clone())),
        ServerMsg::Error { id: Some(id), .. } => Some(*id),
        // A session-wide error answers no request: it goes to the broadcast queue as a warning.
        ServerMsg::Error {
            id: None, message, ..
        } => {
            return deliver(Broadcast::Warning(message.clone()));
        }
    };
    if let Some(id) = answer
        && let Some(reply) = pending.remove(&id)
    {
        let refusal = match &message {
            ServerMsg::Error { code, message, .. } => refusal_as_bad_record(code.clone(), message),
            _ => None,
        };
        let delivered = match refusal {
            Some(error) => Err(ClientError::Io(error)),
            None => Ok(message),
        };
        let _ = reply.send(delivered);
    }
    true
}

/// Fails every request still waiting, when the connection died.
fn fail(
    pending: &mut HashMap<u64, oneshot::Sender<Result<ServerMsg, ClientError>>>,
    error: std::io::Error,
) {
    let kind = error.kind();
    let message = error.to_string();
    let bad_record = is_bad_record(&error);
    for (_, reply) in pending.drain() {
        let copy = if bad_record {
            std::io::Error::new(kind, BadRecord(message.clone()))
        } else {
            std::io::Error::new(kind, message.clone())
        };
        let _ = reply.send(Err(ClientError::Io(copy)));
    }
}

