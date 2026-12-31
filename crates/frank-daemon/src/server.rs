//! The request loop: one `Request` line in, `ServerMsg` lines out, plus the turn events of every
//! session the connection is attached to.
//!
//! A connection is bound to one session at a time, by `Open` or by `Attach`, and receives that
//! session's turn events from the moment it is bound. The loop selects between the socket and the
//! session's event channel, so a turn started by another client reaches this one without this
//! connection having to ask. `Subscribe` registers the connection for the panel feed, and the
//! loop then writes each pushed document beside the replies and events it still owes.
//!
//! `Rpc` is the stdio command surface carried over the daemon wire: it parses one `RpcCommand`
//! line and runs it through `frank_rpc::session`, the same dispatcher `frank --mode rpc` uses, so
//! the daemon and the mode cannot drift apart in what a command means.
//!
//! Source: old Frank `crates/frank_daemon/src/server.rs` (674 lines) at b134a9536, the per-
//! connection read, dispatch and reply loop. Reshaped to the v2 wire and to one session per
//! connection; the roster, peer, host-tool and heartbeat dispatch is not DM2.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use frank_rpc::commands;
use frank_rpc::commands::entries::{Op, RpcCommand};
use frank_rpc::commands::open::OpenRequest;
use frank_rpc::jsonl;
use frank_rpc::protocol::{
    BtwOutcome, ErrorCode, LaneTarget, MsgReceipt, PROTOCOL_MINOR, PROTOCOL_VERSION, Request,
    RpcResponse, ServerMsg, StreamingBehavior,
};
use frank_rpc::session;
use frank_rpc::transport::{Transport, is_bad_record};
use frank_types::hook::PromptSource;
use frank_types::{AgentEvent, ImageContent, now_ms};
use serde::Serialize;
use serde_json::json;
use tokio::sync::mpsc::Receiver;
use tokio_util::sync::CancellationToken;
use frank_session::session::store::{message_unwritten, transcript_written};

use crate::Daemon;
use crate::feed::{FeedStream, Pushed};
use crate::registry::{OpenFailed, Registry, Resolved, Role, SessionEntry, subscriber_channel};
use crate::server_idle::{bash_stop_reply, held_reply, read_while};
use crate::server_steer::{changes_queue, steering_submission};
use crate::stall_sample;
use crate::steer;

/// The session one connection is bound to and the messages its turn sends here.
pub(crate) struct Bound {
    /// The session's id, shared with the subscription: a move of the subscribers rewrites it.
    session: Rc<RefCell<String>>,
    /// The subscription this connection holds on the session, which it gives back when it
    /// rebinds or ends.
    subscription: u64,
    events: Receiver<ServerMsg>,
    /// Events the subscriber queue dropped since this connection last resynced; see `send_resync`.
    missed: Arc<AtomicU64>,
    /// The `print` of the `Attach` that made this binding; false for any other bind.
    print: bool,
    /// Holds the bound session, whose transcript a `message_end` is checked against.
    registry: Rc<Registry>,
    /// A headless client's last prompt, which the `Status` it sends next acknowledges.
    unacked: Option<Unacked>,
}

/// Resolves once the accepted prompt is written; the error says it is not.
type Unacked = Pin<Box<dyn Future<Output = Result<(), &'static str>>>>;

impl Bound {
    /// The file the bound session is saved to, `None` for one that saves nothing.
    fn transcript(&self) -> Option<PathBuf> {
        let entry = self.registry.session(&self.session.borrow())?;
        match entry.chat() {
            Some(chat) => chat.session_file(),
            None => entry.descriptor().session_file.clone(),
        }
    }
}

/// The protocol minor that added `ServerMsg::Resync`. A peer at an older minor cannot decode the marker.
/// Minor 52 was reused by the trunk for a streamed tool-call name, so the merged head is 53 and this gate follows it.
const RESYNC_MINOR: u32 = 53;

/// A connection's hello state: whether it has been admitted, and how many hellos it has failed.
struct Gate {
    admitted: bool,
    failed: u64,
}

/// Count one line that was not an admitting hello, and send `refusal` when there is one.
/// At `daemon.maxFailedHellos` the connection closes after that send. A limit of 0 never closes.
async fn note_failed_hello<T: Transport>(
    daemon: &Daemon,
    gate: &mut Gate,
    transport: &mut T,
    refusal: Option<&ServerMsg>,
) -> io::Result<()> {
    gate.failed += 1;
    if let Some(refusal) = refusal {
        send(transport, refusal).await?;
    }
    let limit = daemon.max_failed_hellos();
    if limit != 0 && gate.failed >= limit {
        Err(io::Error::other("too many failed hellos"))
    } else {
        Ok(())
    }
}

/// Serve one connection until the peer closes it or the daemon stops. A connection on the local
/// Unix socket is admitted at once; any other must pass the host-token hello before it runs an op.
pub async fn handle<T: Transport>(daemon: Rc<Daemon>, mut transport: T) {
    // A peer that stops reading stalls any write, on the Unix socket as on TCP. `daemon.writeTimeoutSecs`
    // bounds each one, so the stalled write fails and the loop breaks; a TCP connection's slot frees in `tcp_closed`.
    transport.set_write_timeout(daemon.write_timeout());
    let mut bound: Option<Bound> = None;
    let mut feed: Option<FeedStream> = None;
    let mut role = Role::Interactive;
    let mut gate = Gate {
        admitted: transport.local_socket(),
        failed: 0,
    };
    // What was read while a command ran (lines, and the end or error of the stream), served before the
    // socket is read again.
    let mut held = VecDeque::new();
    loop {
        let receiving = bound.is_some();
        // A TCP connection that has not passed its hello has `daemon.helloTimeoutSecs` to send one.
        let hello_limit = (!gate.admitted && !transport.local_socket())
            .then(|| daemon.hello_timeout())
            .filter(|limit| !limit.is_zero());
        let line = match held.pop_front() {
            Some(line) => line,
            None => tokio::select! {
                line = recv_line(&mut transport, hello_limit) => match line {
                    Some(line) => line,
                    None => {
                        eprintln!("frank-daemon: no hello within {}s; closing the connection", daemon.hello_timeout().as_secs());
                        break;
                    }
                },
                message = recv_bound(&mut bound), if receiving => {
                    match message {
                        Some(message) => {
                            if send_owed(&mut transport, bound.as_ref(), &message).await.is_err() {
                                break;
                            }
                            // A drop after the queue's last queued message has no later message to ride on, so it goes out now.
                            if bound.as_ref().is_some_and(|bound| bound.events.is_empty())
                                && send_resync(&mut transport, bound.as_ref()).await.is_err()
                            {
                                break;
                            }
                        }
                        // The sender for this session was dropped: the session ended or this connection's
                        // subscription was removed. Either way the connection closes.
                        None => break,
                    }
                    continue;
                }
                Some(pushed) = recv_feed(&mut feed) => {
                    if send_fed(&mut transport, bound.as_ref(), &pushed).await.is_err() {
                        break;
                    }
                    continue;
                }
            },
        };
        let line = match line {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) => {
                eprintln!("frank-daemon: connection read failed: {error}");
                if is_bad_record(&error) {
                    // The reason goes to the client before the close, so it reads a refusal, not a cut.
                    let code = (transport.peer_minor() >= 11).then_some(ErrorCode::RecordTooLarge);
                    let reason = wire_error(None, code, error.to_string());
                    // The connection's last write: it closes at once, so a `Resync` owed to its queue would only delay the refusal.
                    if let Ok(line) = jsonl::to_line(&reason) {
                        let _ = transport.send_line("error", &line, false).await;
                    }
                    // The client writes before it reads, so drain its refused line or the close resets its write.
                    // A TCP peer that stops before its newline must not hold the slot, so its drain is bounded
                    // as the hello wait is. A local socket takes no slot and keeps the unbounded drain.
                    let limit = if transport.local_socket() {
                        std::time::Duration::ZERO
                    } else {
                        daemon.hello_timeout()
                    };
                    let _ = discard_bounded(&mut transport, limit).await;
                }
                break;
            }
        };
        let request = match serde_json::from_str::<Request>(&line) {
            Ok(request) => request,
            Err(error) => {
                let message = ServerMsg::Error {
                    id: None,
                    code: None,
                    message: format!("malformed request: {error}"),
                };
                if send_owed(&mut transport, bound.as_ref(), &message).await.is_err() {
                    break;
                }
                // A line that is not a request is not a hello. Counting it here is what
                // stops a peer from holding a connection slot by sending junk forever.
                if note_failed_hello(&daemon, &mut gate, &mut transport, None)
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };
        let mut in_flight = stall_sample::begin(&request.op);
        let _serving = crate::slow_step::serving(request.op.name());
        let served = serve(
            &daemon,
            &mut bound,
            &mut feed,
            &mut role,
            &mut gate,
            &mut transport,
            request,
            &mut in_flight,
            &mut held,
        )
        .await;
        if served.is_err() {
            break;
        }
    }
    // Dropped before the publish below, which samples only while a subscriber is left.
    drop(feed);
    release(daemon.registry(), &mut bound);
    if !transport.local_socket() {
        daemon.tcp_closed();
    }
    daemon.connection_closed();
}

/// The next line from the peer, or `None` when `limit` passes before one arrives.
async fn recv_line<T: Transport>(
    transport: &mut T,
    limit: Option<std::time::Duration>,
) -> Option<io::Result<Option<String>>> {
    match limit {
        Some(limit) => tokio::time::timeout(limit, transport.recv_line()).await.ok(),
        None => Some(transport.recv_line().await),
    }
}

/// Drains the rest of a refused line, waiting at most `limit` (zero waits forever, as the hello bound does).
async fn discard_bounded<T: Transport>(transport: &mut T, limit: std::time::Duration) -> io::Result<()> {
    if limit.is_zero() {
        return transport.discard_line().await;
    }
    tokio::time::timeout(limit, transport.discard_line()).await.unwrap_or(Ok(()))
}

/// The next document the daemon pushes to a subscribed connection, or a future that never
/// resolves on a connection that never subscribed.
async fn recv_feed(feed: &mut Option<FeedStream>) -> Option<Pushed> {
    match feed {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

/// The next message pushed to a connection while a request runs: an event of its bound session, or the next
/// panel document of its feed. `None` when the bound session's queue closed. It only receives, so the caller
/// writes the message in its own select arm, and no other arm cuts that write short.
async fn recv_pushed(bound: &mut Option<Bound>, feed: &mut Option<FeedStream>) -> Option<Pushed> {
    tokio::select! {
        biased;
        message = recv_bound(bound) => message.map(Pushed::Message),
        Some(pushed) = recv_feed(feed) => Some(pushed),
    }
}

/// One message from the bound session, or a future that never resolves when nothing is bound.
async fn recv_bound(bound: &mut Option<Bound>) -> Option<ServerMsg> {
    match bound {
        Some(bound) => bound.events.recv().await,
        None => std::future::pending().await,
    }
}

/// Writes one pushed message (the shared drain for bound requests and bash runs), then the `Resync` owed if the queue emptied during that write; `None` is the connection-closed error.
async fn send_pushed<T: Transport>(
    transport: &mut T,
    bound: Option<&Bound>,
    message: Option<Pushed>,
) -> io::Result<()> {
    let Some(message) = message else {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "connection closed while a request ran",
        ));
    };
    send_fed(transport, bound, &message).await?;
    if bound.is_some_and(|bound| bound.events.is_empty()) {
        send_resync(transport, bound).await?;
    }
    Ok(())
}

/// Polls `work` to its end while the bound connection's queue and panel feed drain into the transport.
/// A turn's events go into that queue, and a full queue drops the overflow, so a request that waits on the
/// blocking pool (a picker search) keeps the queue read, as a bash run does. A queue that closes first
/// ends the connection.
async fn drain_bound_while<T: Transport, F: std::future::Future>(
    transport: &mut T,
    bound: &mut Option<Bound>,
    feed: &mut Option<FeedStream>,
    work: F,
) -> io::Result<F::Output> {
    let mut work = std::pin::pin!(work);
    loop {
        tokio::select! {
            biased;
            output = &mut work => return Ok(output),
            message = recv_pushed(bound, feed) => send_pushed(transport, bound.as_ref(), message).await?,
        }
    }
}

/// Writes the `Resync` marker a connection is owed when its subscriber queue dropped events, whatever its
/// role. Taking the count makes the marker go out once. A peer older than `RESYNC_MINOR` cannot decode the
/// marker, so a dropped event closes its connection instead, and the client rejoins to read the snapshot.
async fn send_resync<T: Transport>(transport: &mut T, bound: Option<&Bound>) -> io::Result<()> {
    let Some(bound) = bound else {
        return Ok(());
    };
    // Read now, not at bind: a hello on this connection after the bind sets the minor the peer negotiated.
    if transport.peer_minor() < RESYNC_MINOR {
        return match bound.missed.load(Ordering::Relaxed) {
            0 => Ok(()),
            _ => Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "subscriber queue overflowed; the peer cannot decode Resync",
            )),
        };
    }
    match bound.missed.swap(0, Ordering::Relaxed) {
        0 => Ok(()),
        missed => send(transport, &ServerMsg::Resync { missed }).await,
    }
}

/// Writes `message` after the `Resync` marker the connection is owed. Every message a connection writes goes
/// through here, so the client learns of a dropped event before the next message it does get.
/// A `message_end` acknowledges a transcript entry, so it waits for the queued line and is withheld when the
/// line is not in the file. The turn's end carries the error that tells the client.
pub(crate) async fn send_owed<T: Transport>(
    transport: &mut T,
    bound: Option<&Bound>,
    message: &ServerMsg,
) -> io::Result<()> {
    let unwritten = match message {
        ServerMsg::Event { event: AgentEvent::MessageEnd { message } } => {
            !transcript_written().await
                || bound
                    .and_then(Bound::transcript)
                    .is_some_and(|transcript| message_unwritten(&transcript, message))
        }
        _ => false,
    };
    send_resync(transport, bound).await?;
    if unwritten {
        eprintln!("frank-daemon: message_end withheld: its line is not in the transcript");
        return Ok(());
    }
    send(transport, message).await
}

/// Writes one message a feed stream pushed, as `send_owed` writes a message. A patch goes out as its shared
/// wire line, after the `Resync` the connection is owed, as `send` writes any `feed_patch`.
async fn send_fed<T: Transport>(transport: &mut T, bound: Option<&Bound>, pushed: &Pushed) -> io::Result<()> {
    match pushed {
        Pushed::Message(message) => send_owed(transport, bound, message).await,
        Pushed::Patch(entry) => {
            send_resync(transport, bound).await?;
            let line = entry.line().map_err(io::Error::other)?;
            transport.send_line(entry.message().op(), &line, false).await
        }
    }
}

/// Writes the events already queued for the bound connection, in order, so a reply written after them does not
/// overtake them. Each goes out through `send_owed`, as the select loop writes them.
async fn flush_bound<T: Transport>(transport: &mut T, bound: &mut Option<Bound>) -> io::Result<()> {
    while let Some(message) = bound.as_mut().and_then(|bound| bound.events.try_recv().ok()) {
        send_owed(transport, bound.as_ref(), &message).await?;
    }
    Ok(())
}

/// Holds the reply a running turn owes this connection until the turn ends, then writes it. The connection
/// reads the reply itself, so a full subscriber queue cannot drop it.
async fn await_settle<T: Transport>(
    transport: &mut T,
    bound: &mut Option<Bound>,
    feed: &mut Option<FeedStream>,
    entry: &SessionEntry,
    subscription: u64,
    id: u64,
) -> io::Result<()> {
    if let Some(response) =
        drain_bound_while(transport, bound, feed, entry.settled_reply(subscription, id)).await?
    {
        flush_bound(transport, bound).await?;
        send_owed(transport, bound.as_ref(), &ServerMsg::Rpc { id, response }).await?;
    }
    Ok(())
}

pub(crate) async fn send<T: Transport>(transport: &mut T, message: &ServerMsg) -> io::Result<()> {
    let line = jsonl::to_line(message).map_err(io::Error::other)?;
    // A journal reply is a whole session file, and `lane_client` reads it with no record cap.
    let exempt = matches!(message, ServerMsg::Journal { .. });
    match transport.send_line(message.op(), &line, exempt).await {
        Err(refusal) if is_bad_record(&refusal) => {
            // A feed push has no request id to refuse under, and acking it would advance a
            // document the client never got, misapplying every later index patch. Return
            // the refusal: the connection closes and reconnect resends the whole document.
            if matches!(message, ServerMsg::Feed { .. } | ServerMsg::FeedPatch { .. }) {
                return Err(refusal);
            }
            // The reason goes under the request id, so the client reads a refusal, not a transport failure.
            let code = (transport.peer_minor() >= 11).then_some(ErrorCode::RecordTooLarge);
            let reason = wire_error(reply_id(message), code, refusal.to_string());
            let line = jsonl::to_line(&reason).map_err(io::Error::other)?;
            transport.send_line("error", &line, false).await
        }
        sent => sent,
    }
}

/// The request id a reply answers, `None` for a reply no request asked for.
fn reply_id(message: &ServerMsg) -> Option<u64> {
    match message {
        ServerMsg::Hello { id, .. }
        | ServerMsg::Attached { id, .. }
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
        | ServerMsg::Awake { id, .. }
        | ServerMsg::Schedules { id, .. }
        | ServerMsg::Paused { id, .. }
        | ServerMsg::Resumed { id } => Some(*id),
        ServerMsg::Error { id, .. } => *id,
        ServerMsg::Event { .. }
        | ServerMsg::TurnStarted
        | ServerMsg::TurnEnded { .. }
        | ServerMsg::Status { .. }
        | ServerMsg::Submitted { .. }
        | ServerMsg::Queue { .. }
        | ServerMsg::Chunk { .. }
        | ServerMsg::Wake { .. }
        | ServerMsg::Ask { .. }
        | ServerMsg::AskClosed { .. }
        | ServerMsg::Btw { .. }
        | ServerMsg::RefreshBuild
        | ServerMsg::LookChanged
        | ServerMsg::Reloading { .. }
        | ServerMsg::Feed { .. }
        | ServerMsg::FeedPatch { .. }
        | ServerMsg::Resync { .. }
        | ServerMsg::Warning { .. } => None,
    }
}

/// The answer to a hello. Only a client of another major is refused: a client of the same major
/// and any minor is served, since an additive change names itself in the capabilities reply and
/// never reaches a peer that did not ask for it.
fn hello_reply(id: u64, protocol: u32, machine: Option<String>) -> ServerMsg {
    if protocol != PROTOCOL_VERSION {
        return wire_error(
            Some(id),
            Some(ErrorCode::VersionMismatch),
            format!(
                "protocol major {protocol} is not supported; this daemon speaks major {PROTOCOL_VERSION}"
            ),
        );
    }
    ServerMsg::Hello {
        id,
        protocol: PROTOCOL_VERSION,
        minor: PROTOCOL_MINOR,
        capabilities: frank_rpc::protocol::served(),
        machine,
    }
}

fn revival_refused(lane: String, reason: String) -> frank_rpc::protocol::RevivalOutcome {
    frank_rpc::protocol::RevivalOutcome {
        lane,
        row: None,
        refused: Some(reason),
    }
}

/// Whether an op can build or open a session chat, so it waits until the stored roots are open.
/// Each exempt op is read to build no chat: `Status`, `Sessions` and `Lanes` (`serve`'s arms), `Owner`
/// (`LaneRuntime::owned_by`, the orch roster), `Agents` (`LaneRuntime::hub_agents`, the mail hubs'
/// rosters), `Boards` and `Board` (`frank_lanes::board`), `Journal` (`LaneRuntime::journal`, the
/// transcript file), `Playbooks` (files of the folder asked), `LaneServices` (the job journals), and `Hello` (admission only). A new op defaults to waiting.
fn needs_roots_open(op: &Op) -> bool {
    match op {
        Op::Hello(_)
        | Op::Status(_)
        | Op::Sessions(_)
        | Op::Lanes(_)
        | Op::Owner(_)
        | Op::Agents(_)
        | Op::Boards(_)
        | Op::Playbooks(_)
        | Op::Board(_)
        | Op::Journal(_)
        | Op::LaneServices(_)
        | Op::PutLogin(_)
        | Op::PutRelayRows(_)
        | Op::PutKbMap(_)
        | Op::ShipRelays(_)
        // Builds no chat: it only wakes the attached ones.
        | Op::LookReload(_)
        | Op::Schedule(_)
        | Op::LaneLand(_)
        | Op::ShipLogins => false,
        Op::Open(_)
        | Op::StartChat(_)
        | Op::Attach(_)
        | Op::Prompt(_)
        | Op::Steer(_)
        | Op::Cancel(_)
        | Op::Close(_)
        | Op::Rpc(_)
        | Op::SessionsPrune(_)
        | Op::Subscribe(_)
        | Op::Stop(_)
        | Op::Handover(_)
        | Op::SpawnLane(_)
        | Op::Checkout(_)
        | Op::LaneFetch(_)
        | Op::LaneCancel(_)
        | Op::LaneForget(_)
        | Op::LaneFollow(_)
        | Op::LaneRevive(_)
        | Op::LaneSend(_)
        | Op::LaneAmend(_)
        | Op::LaneModel(_)
        | Op::LaneMove(_)
        | Op::LaneBudget(_)
        | Op::Msg(_)
        | Op::MailInbox(_)
        | Op::Answer(_)
        | Op::Approvals(_)
        | Op::Asks(_)
        | Op::Inbox(_)
        | Op::Refresh(_)
        | Op::Reload(_)
        | Op::Pause
        | Op::Resume
        | Op::Awake(_) => true,
    }
}

/// The `[[model]]` document `frank_settings::relay::write_relay_file` reads: the rows in order,
/// each a `models.toml` row.
#[derive(Serialize)]
struct RelayRows<'a> {
    model: &'a [frank_types::Model],
}

/// Serializes the rows the way `write_relay_file` reads them.
fn relay_rows_toml(rows: &[frank_types::Model]) -> Result<String, String> {
    frank_settings::toml::to_string(&RelayRows { model: rows })
        .map_err(|error| format!("encoding relay rows as TOML: {error}"))
}

/// One turn per `relay.toml` write. It is fair, so writes run in the order the requests arrived
/// and the later rows are the ones left on disk.
static RELAY_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Resolve the peer from the same global settings as the relay listener, not from the chat's project.
async fn ship_relays(daemon: &Daemon, name: &str, model: Option<String>) -> Result<(), String> {
    let lanes = daemon.lanes();
    let generation = lanes.live_generation().await?;
    let settings = &generation.setup.global_only.settings;
    let machine = settings
        .get::<frank_settings::remote::MachinesSettings>()
        .get(name)
        .ok_or_else(|| format!("no machine named {name} in the local daemon's settings"))?;
    if machine.relay_socket.is_none() {
        return Err(format!("machines.{name}.relaySocket is not set on the local daemon"));
    }
    frank_runtime::relay::ship_rows_for(
        lanes.agent_dir(),
        lanes.daemon_dir(),
        &machine,
        settings,
        model.as_deref(),
    )
    .await
    .map_err(|error| format!("cannot send relay rows to {name}: {error:#}"))
}

/// The lane store write mark, taken before a lane change that a reply will acknowledge.
fn write_mark(daemon: &Daemon) -> u64 {
    daemon.lanes().orch().write_mark()
}

/// Resolves once the queued lane rows are stored: `Err` when a write of one of `lanes` failed after
/// `mark`. A reply that acknowledges a lane change awaits it, so a kill after the answer keeps the row.
async fn stored(daemon: &Daemon, mark: u64, lanes: &[String]) -> Result<(), String> {
    let written = daemon.lanes().orch().persisted_since(mark, lanes);
    written.await
}

/// Answer one request. An `io::Error` is the connection gone, and ends the loop.
#[expect(
    clippy::too_many_arguments,
    reason = "the connection's state is passed as it is; `in_flight` is the stall mark that the reply clears"
)]
async fn serve<T: Transport>(
    daemon: &Rc<Daemon>,
    bound: &mut Option<Bound>,
    feed: &mut Option<FeedStream>,
    role: &mut Role,
    gate: &mut Gate,
    transport: &mut T,
    request: Request,
    in_flight: &mut stall_sample::InFlight,
    held: &mut VecDeque<io::Result<Option<String>>>,
) -> io::Result<()> {
    let id = request.id;
    let registry = daemon.registry();
    let mut handover_committed = false;
    let mut reload_decision = None;
    // An admitted peer's op that can build a chat waits for the stored roots. An unadmitted peer is
    // refused by the arm below without waiting.
    if gate.admitted && needs_roots_open(&request.op) {
        registry.wait_roots_opened().await;
    }
    let reply = match request.op {
        Op::Hello(commands::hello::Hello {
            protocol,
            minor,
            machine,
            headless,
            observer,
            token,
            client_root: _,
        }) => {
            let presented = token.unwrap_or_default();
            let reply = if !transport.local_socket()
                && !frank_rpc::daemon::tokens_match(&presented, &daemon.host_token())
            {
                wire_error(Some(id), Some(ErrorCode::Unauthorized), "unauthorized")
            } else {
                let reply = hello_reply(id, protocol, machine);
                if matches!(reply, ServerMsg::Hello { .. }) {
                    gate.admitted = true;
                    transport.set_peer_minor(minor);
                    if let Some(bound) = bound.as_ref() {
                        let session = bound.session.borrow().clone();
                        if let Some(entry) = registry.session(&session) {
                            entry.set_subscriber_minor(bound.subscription, minor);
                        }
                    }
                    *role = if observer {
                        Role::Observer
                    } else if headless {
                        Role::Headless
                    } else {
                        Role::Interactive
                    };
                }
                reply
            };
            if !matches!(reply, ServerMsg::Hello { .. }) {
                return note_failed_hello(daemon, gate, transport, Some(&reply)).await;
            }
            reply
        }
        // Every op before an admitting hello is refused the same way, and none of them runs.
        // It counts as a failed hello, or a peer could hold the slot by sending ops forever.
        _ if !gate.admitted => {
            let reply = wire_error(Some(id), Some(ErrorCode::Unauthorized), "unauthorized");
            return note_failed_hello(daemon, gate, transport, Some(&reply)).await;
        }
        Op::Status(_) => {
            // After a `--no-wait` prompt this reply is its ack, so it leaves once the prompt is written.
            let written = match bound.as_mut().and_then(|bound| bound.unacked.take()) {
                Some(written) => drain_bound_while(transport, bound, feed, written).await?,
                None => Ok(()),
            };
            match written {
                Ok(()) => ServerMsg::DaemonStatus {
                    id,
                    status: daemon.status(),
                },
                Err(message) => wire_error(Some(id), None, message),
            }
        }
        Op::Awake(commands::awake::Awake { action }) => ServerMsg::Awake {
            id,
            state: daemon.awake(action),
        },
        Op::Schedule(commands::schedule::ScheduleCmd { action }) => match daemon
            .lanes()
            .schedules()
            .apply(action, now_ms(), daemon.lanes().schedule_min_interval_ms())
            .await
        {
            Ok(schedules) => ServerMsg::Schedules { id, schedules },
            Err(message) => wire_error(Some(id), None, message),
        },
        // A second `Subscribe` on one connection keeps the first place in the feed rather than
        // leaking it.
        Op::Subscribe(commands::subscribe::Subscribe {
            patches,
            inbox_rows,
            process_list: want_processes,
            viewed,
            reply_chars,
        }) => {
            drop(feed.take());
            *feed = Some(
                daemon
                    .subscribe(patches, inbox_rows, want_processes, viewed, reply_chars)
                    .await,
            );
            // The reply goes out before the document, so a client that reads its answer first
            // (the subscribed one) does not meet a feed message it did not ask for. `subscribe`
            // already queued the last document, or published one for a first subscriber.
            send_owed(transport, bound.as_ref(), &ServerMsg::Ok { id }).await?;
            return Ok(());
        }
        Op::Stop(_) => {
            match transport.peer_pid() {
                Some(pid) => eprintln!(
                    "frank-daemon: wire stop asked by pid {pid} {}",
                    frank_proc::signal_sender::describe(pid, 200)
                ),
                None => eprintln!("frank-daemon: wire stop asked by peer pid unknown"),
            }
            daemon.ask_drain();
            ServerMsg::Ok { id }
        }
        // `frank daemon pause` writes the marker before it sends this; running lanes keep running.
        Op::Pause => ServerMsg::Paused {
            id,
            held: u32::try_from(daemon.lanes().running_count()).unwrap_or(u32::MAX),
        },
        Op::Resume => ServerMsg::Resumed { id },
        Op::Handover(handover) => {
            // Only the installed binary may hand the daemon over: the ask must name the installed
            // build. Any other ask is refused and the daemon stays up (an earlier issue). With no installed
            // binary there is nothing to compare against, as in a scratch HOME.
            // Off the loop: it runs `frank --version`. A failed join refuses like a failed check.
            let installed = tokio::task::spawn_blocking(frank_update::update::installed_client_build);
            let refusal = match installed.await.map_err(|error| error.to_string()).and_then(|r| r) {
                Err(error) => Some(format!(
                    "handover refused: could not check the installed binary: {error}"
                )),
                Ok(Some(installed)) if handover.build.as_deref() != Some(installed.as_str()) => {
                    let asked = handover.build.as_deref().unwrap_or("no build");
                    Some(format!(
                        "handover refused: the asking client is {asked}, the installed binary is build {installed}; only the installed binary may hand the daemon over"
                    ))
                }
                Ok(_) => None,
            };
            match refusal {
                Some(message) => wire_error(Some(id), None, message),
                None => {
                    // The list has to be on disk before ok. The drain is asked only after this reply is
                    // sent, so a failed write is an error and the daemon stays up.
                    crate::inbox::settle(daemon, daemon.drain_cap).await;
                    // Deliberately on the loop, disk wait included. With no await between
                    // `begin_stop` and `hand_over`, a second handover, a stop signal's handover
                    // (`signal_drain::drive`) and a self-reload's `clear_stop` cannot run while
                    // the list is built and written. Moving the write off the loop needs one lock
                    // or state that all of those share.
                    match crate::signal_drain::commit_lane_list(daemon) {
                        Ok(_) => {
                            handover_committed = true;
                            ServerMsg::Ok { id }
                        }
                        Err(error) => wire_error(Some(id), None, format!("{error:#}")),
                    }
                }
            }
        }
        Op::Open(request) => {
            return open(daemon, bound, feed, transport, id, request, *role).await;
        }
        Op::Attach(request) => {
            return attach(transport, daemon, bound, feed, id, request, *role).await;
        }
        Op::Prompt(commands::prompt::Prompt { text, client_id }) => {
            daemon.follow_panel();
            let acks = *role == Role::Headless;
            match prompt(registry, bound.as_mut(), id, text, client_id, acks).await {
                Some(reply) => reply,
                None => return Ok(()),
            }
        }
        Op::Steer(commands::steer::Steer {
            session,
            text,
            client_id,
        }) => match registry.steer(
            session.as_deref(),
            bound.as_ref().map(|bound| bound.session.borrow().clone()).as_deref(),
            &text,
            client_id.as_deref(),
            false,
        ) {
            Ok(()) => ServerMsg::Ok { id },
            Err(error) => wire_error(Some(id), None, format!("{error:#}")),
        },
        Op::Close(commands::close::Close { session }) => match registry.close(&session) {
            Ok(()) => ServerMsg::Ok { id },
            Err(error) => wire_error(Some(id), None, format!("{error:#}")),
        },
        Op::Cancel(commands::cancel::Cancel { session }) => match registry.cancel(
            session.as_deref(),
            bound.as_ref().map(|bound| bound.session.borrow().clone()).as_deref(),
        ) {
            Ok(()) => ServerMsg::Ok { id },
            Err(error) => wire_error(Some(id), None, format!("{error:#}")),
        },
        Op::Sessions(_) => {
            let rows = daemon.lanes().session_rows(registry);
            let sources = crate::ps::build_sources(registry, &rows);
            // The lease reads run on their own thread, not a blocking pool turn, so lanes that fill
            // the pool cannot delay this answer.
            let (filled, rows_out) = tokio::sync::oneshot::channel();
            let spawned = std::thread::Builder::new()
                .name("frank-sessions-build".to_owned())
                .spawn(move || {
                    let mut rows = rows;
                    for (row, source) in rows.iter_mut().zip(sources) {
                        row.build = source.resolve();
                    }
                    let _ = filled.send(rows);
                });
            match spawned {
                Err(error) => wire_error(Some(id), None, format!("cannot start the sessions build reader: {error}")),
                Ok(_) => match rows_out.await {
                    Ok(sessions) => ServerMsg::Sessions { id, sessions },
                    Err(error) => wire_error(Some(id), None, format!("the sessions build reader stopped: {error}")),
                },
            }
        }
        Op::SessionsPrune(_) => match registry.prune_unloaded() {
            Ok(removed) => {
                let agent_dir = daemon.lanes().agent_dir().to_path_buf();
                let settings = daemon.lanes().settings().clone();
                let mut reclaim_refused = None;
                match tokio::task::spawn_blocking(move || {
                    crate::store_caps::prune_sessions_db(&agent_dir, &settings)
                })
                .await
                {
                    Ok(Ok(outcome)) => {
                        eprintln!("frank-daemon: sessions prune reclaim: {outcome}");
                        reclaim_refused = outcome.strip_prefix("refused: ").map(str::to_owned);
                    }
                    Ok(Err(error)) => {
                        eprintln!("frank-daemon: sessions prune reclaim failed: {error:#}")
                    }
                    Err(error) => {
                        eprintln!("frank-daemon: sessions prune reclaim panicked: {error}")
                    }
                }
                ServerMsg::SessionsPruned {
                    id,
                    removed,
                    reclaim_refused,
                }
            }
            Err(error) => wire_error(Some(id), None, format!("{error:#}")),
        },
        Op::Rpc(commands::rpc::Rpc { command }) => {
            daemon.follow_panel();
            return rpc(daemon, bound, feed, transport, id, &command, *role, held).await;
        }
        Op::SpawnLane(request) => {
            let mark = write_mark(daemon);
            // Only a machine placing a lane here names an agent, no parent and a repository. The mark
            // goes down before the lane runs, so its first message to `root` already knows.
            let placed = request.parent.is_none() && matches!(request.target, LaneTarget::Repo { .. });
            if let Some(agent) = request.agent.as_deref().filter(|_| placed)
                && daemon.lanes().mark_placed(agent).await.is_none()
            {
                eprintln!("frank-daemon: agent {agent} not marked placed: the lane files writer lost the write");
            }
            match daemon.lanes().spawn_with_warnings(*request).await {
                Ok((lane, mut warnings)) => {
                    // The lane is admitted, so a failed store write is a warning: an asking daemon reads an
                    // error as a spawn that started nothing and runs the lane itself.
                    if let Err(error) = stored(daemon, mark, std::slice::from_ref(&lane.lane)).await {
                        let warning = format!("lane {} was admitted, but {error}", lane.lane);
                        eprintln!("frank-daemon: {warning}");
                        warnings.push(warning);
                    }
                    ServerMsg::LaneSpawned { id, lane: Box::new(lane), warnings }
                }
                Err(failure) => wire_error(Some(id), failure.code, failure.message),
            }
        }
        Op::PutLogin(commands::put_login::PutLogin { json }) => {
            match frank_archive::accounts::login_ship::receive(daemon.lanes().agent_dir(), &json) {
                Ok(()) => ServerMsg::Ok { id },
                Err(error) => wire_error(Some(id), None, format!("{error:#}")),
            }
        }
        Op::ShipLogins => {
            frank_archive::accounts::login_ship::ship_stored(daemon.lanes().agent_dir()).await;
            ServerMsg::Ok { id }
        }
        Op::PutRelayRows(commands::put_relay_rows::PutRelayRows { relay_socket, rows }) => {
            match relay_rows_toml(&rows) {
                Err(message) => wire_error(Some(id), None, message),
                Ok(rows_toml) => {
                    let agent_dir = daemon.lanes().agent_dir().to_path_buf();
                    // The write waits for the disk, so it runs off the loop. It owns its turn, so
                    // a dropped connection does not let a later write overtake it.
                    let turn = RELAY_WRITE.lock().await;
                    let written = tokio::task::spawn_blocking(move || {
                        let _turn = turn;
                        frank_settings::relay::write_relay_file(&agent_dir, Path::new(&relay_socket), &rows_toml)
                    })
                    .await;
                    match written {
                        Ok(Ok(())) => ServerMsg::Ok { id },
                        Ok(Err(error)) => wire_error(Some(id), None, format!("{error:#}")),
                        Err(error) => wire_error(Some(id), None, format!("relay rows not written: {error}")),
                    }
                }
            }
        }
        Op::PutKbMap(commands::put_kb_map::PutKbMap { text }) => {
            let agent_dir = daemon.lanes().agent_dir().to_path_buf();
            // The write waits for the disk, so it runs off the loop.
            let written = tokio::task::spawn_blocking(move || {
                frank_runtime::kb_map::write_received(&agent_dir, &text)
            })
            .await;
            match written {
                Ok(Ok(())) => ServerMsg::Ok { id },
                Ok(Err(error)) => wire_error(Some(id), None, format!("{error:#}")),
                Err(error) => wire_error(Some(id), None, format!("knowledge base map not written: {error}")),
            }
        }
        Op::ShipRelays(commands::ship_relays::ShipRelays { machine, model }) => {
            match ship_relays(daemon, &machine, model).await {
                Ok(()) => ServerMsg::Ok { id },
                Err(message) => wire_error(Some(id), None, message),
            }
        }
        Op::Checkout(commands::checkout::Checkout { repo, models }) => {
            let credential = if models.is_empty() {
                Ok(())
            } else {
                daemon.lanes().credential_check(&models).await
            };
            match credential {
                Err(message) => wire_error(Some(id), None, message),
                Ok(()) => match daemon.lanes().checkout(&repo).await {
                    Ok(path) => ServerMsg::Checkout { id, path },
                    Err(failure) => wire_error(Some(id), failure.code, failure.message),
                },
            }
        }
        Op::LaneFetch(commands::lane_fetch::LaneFetch { lane }) => {
            let mark = write_mark(daemon);
            match daemon.lanes().fetch_lane(&lane).await {
                Ok((reference, head)) => match stored(daemon, mark, std::slice::from_ref(&lane)).await {
                    Ok(()) => ServerMsg::LaneFetched {
                        id,
                        lane,
                        reference,
                        head,
                    },
                    Err(error) => wire_error(Some(id), None, format!("{reference} was fetched, but {error}")),
                },
                Err(error) => wire_error(Some(id), None, error),
            }
        }
        Op::Journal(commands::journal::Journal {
            lane: Some(lane),
            after,
        }) => match daemon.lanes().journal(&lane, after).await {
            Ok((at, lines)) => ServerMsg::Journal { id, lines, at },
            Err(error) => wire_error(Some(id), Some(ErrorCode::UnknownLane), error),
        },
        Op::Lanes(commands::lanes::Lanes { lane, running_or_under }) => {
            let hold = match daemon.lanes().refill_verdict().borrow().as_ref() {
                Some(Err(reason)) => Some(reason.clone()),
                _ => None,
            };
            let lanes = match lane {
                // One lane: its roster row, else its archived row, else none.
                Some(lane) => daemon
                    .lanes()
                    .row(&lane)
                    .await
                    .or_else(|| daemon.lanes().archived_row(&lane))
                    .into_iter()
                    .collect(),
                None => {
                    // A peer older than minor 12 reads a job row as a lane, so it gets lane rows only.
                    // A cut reply holds no job row: none is top-level or under a caller's lane.
                    let job_sessions = (transport.peer_minor() >= 12 && running_or_under.is_none()).then(|| {
                        daemon
                            .registry()
                            .entries()
                            .iter()
                            .filter(|entry| entry.loaded())
                            .map(|entry| (entry.id().to_owned(), entry.job_summaries()))
                            .collect::<Vec<_>>()
                    });
                    daemon.apply_settings_edits().await;
                    let mut lanes = daemon
                        .lanes()
                        .rows(&crate::lanes::agent_tree::sessions(daemon.registry()))
                        .await;
                    if let Some(sessions) = job_sessions {
                        lanes.extend(crate::lanes::agent_tree::job_rows(
                            &sessions,
                            daemon.lanes().host(),
                        ));
                    }
                    if let Some(parents) = running_or_under {
                        // The rows `peer_lanes_of` and `peer_children_of` list, by their own rule:
                        // a parent precedes its children, so one pass finds every row under `parents`.
                        let mut under: std::collections::HashSet<String> = parents.into_iter().collect();
                        lanes.retain_mut(|row| {
                            if row.parent.as_ref().is_some_and(|parent| under.contains(parent)) {
                                under.insert(row.lane.clone());
                                if row.state.is_settled() {
                                    row.last_tool = None;
                                    row.data = None;
                                }
                                return true;
                            }
                            row.parent.is_none()
                                && row.state == frank_types::LaneState::Running
                                && row.remote.is_none()
                                && !row.lane.contains('/')
                        });
                    }
                    // Which settled lanes' results reached their launcher, by the ledgers, read off the serve thread.
                    let ledgers = daemon.lanes().ledger_dirs();
                    let delivered = crate::lanes::runtime::on_own_thread("frank-lanes-delivered", move || {
                        crate::panel_reads::delivered_lanes(&ledgers)
                    })
                    .await
                    .unwrap_or_default();
                    for row in &mut lanes {
                        row.delivered = row.state.is_settled() && delivered.contains(&row.lane);
                    }
                    lanes
                }
            };
            ServerMsg::Lanes { id, lanes, hold }
        }
        Op::Owner(commands::owner::Owner { parent }) => ServerMsg::Owner {
            id,
            lanes: daemon.lanes().owned_by(&parent),
        },
        Op::LaneFollow(commands::lane_follow::LaneFollow { lane: asked }) => {
            // The follow ends with its connection. A follow client sends nothing after its request, so its
            // next read is its close; the daemon stops waiting rather than hold the socket to the lane's end.
            let mark = write_mark(daemon);
            // A lane the daemon restarted after it failed answers with its restart's row.
            let settled = tokio::select! {
                restarted = daemon.lanes().settled_restart(&asked) => Some(restarted),
                _ = transport.recv_line() => None,
            };
            let Some(lane) = settled else {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "lane follow ended by its client",
                ));
            };
            if let Err(error) = stored(daemon, mark, &[asked.clone(), lane.clone()]).await {
                wire_error(Some(id), None, format!("lane {lane} settled, but {error}"))
            } else {
                daemon.apply_settings_edits().await;
                let mut lanes: Vec<_> = daemon
                    .lanes()
                    .rows(&crate::lanes::agent_tree::sessions(daemon.registry()))
                    .await
                    .into_iter()
                    .filter(|row| row.kind == frank_rpc::protocol::RowKind::Lane && row.lane == lane)
                    .collect();
                // A lane the roster has retired answers from the archive, as a settled roster lane does.
                if lanes.is_empty() {
                    lanes.extend(daemon.lanes().archived_row(&lane));
                }
                daemon.lanes().recover_yield_data(&mut lanes).await;
                ServerMsg::Lanes {
                    id,
                    lanes,
                    hold: None,
                }
            }
        }
        Op::LaneCancel(commands::lane_cancel::LaneCancel { lane, session }) => {
            let mark = write_mark(daemon);
            match daemon
                .lanes()
                .cancel(&lane, crate::orch::CANCELLED_BY_USER, session.as_deref())
            {
                Ok(()) => {
                    // The cancel cascades without yielding, so every write since the mark is its own.
                    let written = daemon.lanes().orch().persisted_span(mark);
                    match written.await {
                        Ok(()) => ServerMsg::Ok { id },
                        Err(error) => wire_error(Some(id), None, format!("lane {lane} was cancelled, but {error}")),
                    }
                }
                Err(error) => wire_error(Some(id), None, error),
            }
        }
        Op::LaneForget(commands::lane_forget::LaneForget { lane }) => {
            let mark = write_mark(daemon);
            match daemon.lanes().forget(&lane).await {
                Ok(()) => match stored(daemon, mark, std::slice::from_ref(&lane)).await {
                    Ok(()) => ServerMsg::Ok { id },
                    Err(error) => wire_error(Some(id), None, format!("{lane} was forgotten, but {error}")),
                },
                Err(error) => wire_error(Some(id), None, error),
            }
        }
        Op::LaneServices(commands::lane_services::LaneServices { stop }) => {
            match daemon.lanes().persist_services(stop.as_deref()) {
                Ok(services) => ServerMsg::LaneServices { id, services },
                Err(error) => wire_error(Some(id), None, error),
            }
        }
        Op::LaneRevive(commands::lane_revive::LaneRevive { lanes, text }) => {
            // Each launched lane's reply waits for its first run, so a resume that fails is refused here.
            let mark = write_mark(daemon);
            let launched = daemon.lanes().revive_stopped(&lanes, &text).await;
            let mut outcomes = Vec::with_capacity(launched.len());
            for (lane, result) in launched {
                outcomes.push(match result {
                    Ok((row, started)) => match started.await {
                        Ok(Ok(())) => match stored(daemon, mark, std::slice::from_ref(&lane)).await {
                            Ok(()) => frank_rpc::protocol::RevivalOutcome {
                                lane,
                                row: Some(Box::new(row)),
                                refused: None,
                            },
                            Err(error) => {
                                let reason = format!("lane {lane} is running, but {error}");
                                revival_refused(lane, reason)
                            }
                        },
                        Ok(Err(message)) => revival_refused(lane, format!("could not resume: {message}")),
                        Err(_) => revival_refused(
                            lane,
                            "could not resume: lane task dropped before it resumed".to_owned(),
                        ),
                    },
                    Err(reason) => revival_refused(lane, reason),
                });
            }
            ServerMsg::LanesRevived { id, outcomes }
        }
        Op::LaneSend(commands::lane_send::LaneSend { lane, text }) => {
            let mark = write_mark(daemon);
            match daemon.lanes().send(&lane, &text) {
                Ok(()) => match stored(daemon, mark, std::slice::from_ref(&lane)).await {
                    Ok(()) => ServerMsg::LaneSent { id },
                    Err(error) => wire_error(Some(id), None, format!("the message was sent to {lane}, but {error}")),
                },
                Err(error) => wire_error(Some(id), None, error),
            }
        }
        Op::LaneAmend(commands::lane_amend::LaneAmend { lane, heading, text }) => {
            match daemon.lanes().amend(&lane, &heading, &text) {
                Ok(_) => ServerMsg::LaneSent { id },
                Err(error) => wire_error(Some(id), None, error),
            }
        }
        Op::LaneModel(commands::lane_model::LaneModel {
            lane,
            model,
            thinking,
            role_off,
        }) => {
            let mark = write_mark(daemon);
            match daemon
                .lanes()
                .set_model(&lane, &model, thinking, role_off.as_deref())
                .await
            {
                Ok(row) => match stored(daemon, mark, std::slice::from_ref(&lane)).await {
                    Ok(()) => ServerMsg::LaneSpawned {
                        id,
                        lane: Box::new(row),
                        warnings: Vec::new(),
                    },
                    Err(error) => wire_error(Some(id), None, format!("lane {lane} switched model, but {error}")),
                },
                Err(error) => wire_error(Some(id), None, error),
            }
        }
        Op::LaneBudget(commands::lane_budget::SetLaneBudget { lane, budget, by }) => {
            let mark = write_mark(daemon);
            let (local, peer) = (transport.local_socket(), transport.peer_pid());
            match daemon.lanes().set_budget(&lane, &budget, by.as_deref(), local, peer).await {
                Ok(row) => match stored(daemon, mark, std::slice::from_ref(&lane)).await {
                    Ok(()) => ServerMsg::LaneSpawned {
                        id,
                        lane: Box::new(row),
                        warnings: Vec::new(),
                    },
                    Err(error) => wire_error(Some(id), None, format!("the budget of lane {lane} is set, but {error}")),
                },
                Err(error) => wire_error(Some(id), None, error),
            }
        }
        Op::LaneMove(commands::lane_move::LaneMove {
            lane,
            machine,
            session,
        }) => {
            let mark = write_mark(daemon);
            match daemon
                .lanes()
                .move_lane(&lane, &machine, session.as_deref())
                .await
            {
                Ok((row, warnings)) => match stored(daemon, mark, &[lane.clone(), row.lane.clone()]).await {
                    Ok(()) => ServerMsg::LaneSpawned {
                        id,
                        lane: Box::new(row),
                        warnings,
                    },
                    Err(error) => wire_error(Some(id), None, format!("lane {lane} moved to {}, but {error}", row.lane)),
                },
                Err(failure) => {
                    // A failed move can still have stopped the lane or restarted it here under a new id.
                    let mut changed = vec![lane.clone()];
                    changed.extend(daemon.lanes().orch().successor_of(&lane));
                    let message = match stored(daemon, mark, &changed).await {
                        Ok(()) => failure.message,
                        Err(error) => format!("{}; {error}", failure.message),
                    };
                    wire_error(Some(id), failure.code, message)
                }
            }
        }
        Op::Board(commands::board::Board { parent, lane, call }) => {
            match frank_lanes::board::shared().apply(&parent, &lane, call) {
                Ok(tasks) => ServerMsg::Board { id, tasks },
                Err(error) => wire_error(Some(id), None, error),
            }
        }
        Op::Boards(_) => ServerMsg::Boards {
            id,
            boards: frank_lanes::board::shared().snapshot(),
        },
        Op::Playbooks(request) => {
            match tokio::task::spawn_blocking(move || crate::playbooks::list(&request))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|listed| listed)
            {
                Ok(playbooks) => ServerMsg::Playbooks { id, playbooks },
                Err(error) => wire_error(Some(id), None, format!("{error:#}")),
            }
        }
        Op::Msg(commands::msg::Msg {
            to,
            text,
            urgent,
            lane,
            cwd,
        }) => {
            match mail(
                daemon,
                bound.as_ref(),
                lane.as_deref(),
                cwd.as_deref(),
                &to,
                &text,
                urgent,
            )
            .await
            {
                Ok(receipts) => ServerMsg::Receipts { id, receipts },
                Err(error) => wire_error(Some(id), None, error),
            }
        }
        Op::MailInbox(commands::msg::MailInbox { session, peek, after }) => {
            match daemon.lanes().read_mail(&session, peek, after).await {
                Ok(messages) => ServerMsg::MailInbox { id, messages },
                Err(error) => wire_error(Some(id), None, error),
            }
        }
        Op::Answer(commands::answer::AnswerOp {
            ask,
            answers,
            session,
        }) => match ask_target(registry, bound.as_ref(), session.as_deref(), Some(ask)) {
            Err(message) => wire_error(Some(id), None, message),
            Ok(entry) => {
                let call_id = entry.pending_question(ask);
                let settling = answers.clone();
                if entry.answer_ask(ask, answers) {
                    if let Some(call_id) = call_id {
                        crate::inbox::settle_ask(entry.id(), &call_id, &settling, now_ms()).await;
                    }
                    ServerMsg::Ok { id }
                } else {
                    wire_error(Some(id), None, "no ask is waiting".to_owned())
                }
            }
        },
        Op::Approvals(commands::approvals::Approvals { session, call }) => {
            match ask_target(registry, bound.as_ref(), session.as_deref(), None) {
                Err(message) => wire_error(Some(id), None, message),
                Ok(entry) => match entry.chat() {
                    None => wire_error(Some(id), None, "this session has no chat loaded".to_owned()),
                    Some(chat) => {
                        let dir = chat.approval_dir();
                        let root = chat.approval_session();
                        match tokio::task::spawn_blocking(move || crate::approvals::run(&dir, &root, &call))
                            .await
                            .map_err(anyhow::Error::from)
                        {
                            Ok(Ok(tickets)) => ServerMsg::Approvals { id, tickets },
                            Ok(Err(error)) => wire_error(Some(id), None, error),
                            Err(error) => wire_error(Some(id), None, format!("{error:#}")),
                        }
                    }
                },
            }
        }
        Op::Asks(commands::asks::Asks { session }) => {
            let minor = transport.peer_minor();
            match session {
                Some(name) => match ask_target(registry, None, Some(&name), None) {
                    Ok(entry) => ServerMsg::Asks {
                        id,
                        asks: entry.waiting_asks(minor),
                    },
                    Err(message) => wire_error(Some(id), None, message),
                },
                None => ServerMsg::Asks {
                    id,
                    asks: registry
                        .entries()
                        .iter()
                        .flat_map(|entry| entry.waiting_asks(minor))
                        .collect(),
                },
            }
        }
        Op::Inbox(commands::inbox::Inbox { call }) => {
            // An answer to a lane's item is sent to that lane, which can wake it and write its row.
            let answering = matches!(call, commands::inbox::InboxCall::Answer { .. });
            let mark = write_mark(daemon);
            match crate::inbox::apply(daemon, call).await {
                Ok(items) => {
                    let woken: Vec<String> = items
                        .iter()
                        .filter(|_| answering)
                        .filter_map(|item| match &item.from {
                            frank_types::inbox::Source::Lane(lane) => Some(lane.clone()),
                            _ => None,
                        })
                        .collect();
                    let written = if woken.is_empty() { Ok(()) } else { stored(daemon, mark, &woken).await };
                    match written {
                        Ok(()) => ServerMsg::Inbox { id, items },
                        Err(error) => wire_error(Some(id), None, format!("the answer was sent, but {error}")),
                    }
                }
                Err(error) => wire_error(Some(id), None, error),
            }
        }
        Op::Agents(_) => match daemon.lanes().hub_agents().await {
            Ok(agents) => ServerMsg::Agents { id, agents },
            Err(error) => wire_error(Some(id), None, error),
        },
        Op::StartChat(request) => {
            let profile = {
                let generation = daemon.lanes().generation();
                if generation
                    .setup
                    .profiles()
                    .names()
                    .any(|name| name == "project")
                {
                    "project"
                } else {
                    "default"
                }
            };
            match registry
                .start_project_chat(&request.cwd, profile)
                .await
            {
                Ok(session) => ServerMsg::ChatStarted { id, session },
                Err(error) => wire_error(Some(id), None, format!("{error:#}")),
            }
        }
        Op::Refresh(commands::refresh::Refresh { session, all, check }) => {
            let targets = match (session, all || check) {
                (Some(name), _) => ask_target(registry, None, Some(&name), None).map(|e| vec![e]),
                (None, true) => Ok(registry.entries()),
                (None, false) => Ok(Vec::new()),
            };
            match targets {
                Ok(entries) => ServerMsg::RefreshReport {
                    id,
                    chats: entries.iter().flat_map(|entry| entry.refresh(check)).collect(),
                },
                Err(message) => wire_error(Some(id), None, message),
            }
        }
        Op::LookReload(_) => {
            for entry in registry.entries() {
                entry.reload_look();
            }
            ServerMsg::Ok { id }
        }
        Op::Reload(commands::reload::Reload {
            force,
            installed,
            caller,
        }) => {
            match transport.peer_pid() {
                Some(pid) => eprintln!(
                    "frank-daemon: wire reload asked by pid {pid} {}",
                    frank_proc::signal_sender::describe(pid, 200)
                ),
                None => eprintln!("frank-daemon: wire reload asked by peer pid unknown"),
            }
            match crate::self_reload::request_reload(daemon, force, installed, caller).await {
                Ok((outcome, decision)) => {
                    reload_decision = decision;
                    ServerMsg::ReloadReport { id, outcome }
                }
                Err(message) => wire_error(Some(id), None, message),
            }
        }
        Op::LaneLand(_) => wire_error(
            Some(id),
            Some(ErrorCode::Unsupported),
            "lane land is not served by this daemon: land the branch with `frank-factory land <branch>`",
        ),
        op @ Op::Journal(commands::journal::Journal { lane: None, .. }) => wire_error(
            Some(id),
            Some(ErrorCode::Unsupported),
            format!("{} is not supported by this daemon yet", op.name()),
        ),
    };
    // The handler may have waited past the client's ask: a committed handover exits even when the
    // reply cannot be sent.
    let sent = send_owed(transport, bound.as_ref(), &reply).await;
    if handover_committed {
        daemon.ask_handover();
    }
    sent?;
    // A started reload's drain ends in its exec, closing this connection, or in an error when
    // cancelled or refused; the client waits on that decision, so its mark stays until it resolves.
    if let Some(decision) = reload_decision {
        let decision = decision.await;
        in_flight.answered();
        if let Ok(Err(message)) = decision {
            send_owed(transport, bound.as_ref(), &wire_error(Some(id), None, message)).await?;
        }
    } else {
        in_flight.answered();
    }
    Ok(())
}

/// Deliver `text` to `to`. A connection bound to a session speaks as the root agent on its session's
/// project. One bound to none speaks as the lane it names when it addresses a project root, so the
/// send is not the root's message to itself; every other target is looked for across every project
/// hub. A root-addressed send with no project to name is refused with the directory named, while a
/// session of that name still gets the message. Failing the hub, a session the daemon holds gets it
/// as a message ([`steer::deliver`]).
async fn mail(
    daemon: &Rc<Daemon>,
    bound: Option<&Bound>,
    lane: Option<&str>,
    sender_cwd: Option<&Path>,
    to: &str,
    text: &str,
    urgent: bool,
) -> Result<Vec<MsgReceipt>, String> {
    let registry = daemon.registry();
    let session = bound.and_then(|bound| registry.session(&bound.session.borrow()));
    let from = if session.is_some() { None } else { lane };
    // Which project's hub the send may use: a session speaks on its own project for every target, and
    // a caller with no session speaks on its project only to that project's root. Every other target
    // is looked for across every hub, as it was before this change.
    let mut stray = None;
    let project: Option<PathBuf> = match &session {
        Some(entry) => Some(entry.descriptor().cwd.clone()),
        None if daemon.lanes().names_a_root(to) => match sender_cwd {
            Some(cwd) => match daemon.lanes().project_of(cwd, from) {
                Ok(dir) => Some(dir),
                Err(reason) => {
                    stray = Some(reason);
                    None
                }
            },
            None => None,
        },
        None => None,
    };
    if stray.is_none()
        && let Some(receipts) = daemon
            .lanes()
            .send_mail(project.as_deref(), from, to, text, urgent)
            .await?
    {
        return Ok(receipts);
    }
    let entry = match registry.resolve(to) {
        Some(Resolved::Session(entry)) => entry,
        Some(Resolved::SharedTitle(shared)) => return Err(shared.to_string()),
        Some(Resolved::Root(_)) | None => {
            return Err(stray.unwrap_or_else(|| format!("unknown agent: {to}")));
        }
    };
    if session.as_ref().is_some_and(|from| from.id() == entry.id()) {
        return Err(format!("cannot message {to}: that is this agent"));
    }
    daemon.follow_panel();
    // A `frank msg` from a shell names its directory; a panel, lane-view or chat send names none, and
    // is the user's own words. Only the shell's message is wrapped as a notice, which the archive leaves
    // out of the asks.
    let notice;
    let text = if session.is_none() && sender_cwd.is_some() {
        notice = format!("<system-notice>\n{text}\n</system-notice>");
        notice.as_str()
    } else {
        text
    };
    steer::deliver(registry, &entry, text, urgent).await?;
    Ok(vec![MsgReceipt {
        to: entry.id().to_owned(),
        delivered: true,
        reason: None,
    }])
}

/// The session an answer to `ask` belongs to: the one named, else the one this connection is bound
/// to, else the only session with that ask waiting.
fn ask_target(
    registry: &Registry,
    bound: Option<&Bound>,
    session: Option<&str>,
    ask: Option<u64>,
) -> Result<Rc<SessionEntry>, String> {
    if let Some(name) = session {
        return match registry.resolve(name) {
            Some(Resolved::Session(entry)) => Ok(entry),
            Some(Resolved::SharedTitle(shared)) => Err(shared.to_string()),
            Some(Resolved::Root(_)) | None => Err(format!("no session named {name}")),
        };
    }
    if let Some(entry) = bound.and_then(|bound| registry.session(&bound.session.borrow())) {
        return Ok(entry);
    }
    let Some(ask) = ask else {
        return Err("name a session: this connection is not attached to one".to_owned());
    };
    let mut waiting = registry
        .entries()
        .into_iter()
        .filter(|entry| entry.ask_waiting(ask));
    match (waiting.next(), waiting.next()) {
        (Some(entry), None) => Ok(entry),
        (None, _) => Err("no ask is waiting".to_owned()),
        (Some(_), Some(_)) => Err(format!(
            "ask {ask} is waiting in more than one session; name the session"
        )),
    }
}

/// Bind the connection to the session an `Open` names, answering `Attached`.
async fn open<T: Transport>(
    daemon: &Rc<Daemon>,
    bound: &mut Option<Bound>,
    feed: &mut Option<FeedStream>,
    transport: &mut T,
    id: u64,
    request: OpenRequest,
    role: Role,
) -> io::Result<()> {
    let registry = daemon.registry();
    let reply = match registry.open_request(&request).await {
        Ok(entry) => {
            attach_to(transport, daemon, bound, feed, &entry, id, role, request.build, request.max_bytes, false).await?
        }
        Err(OpenFailed::Unsupported(message)) => {
            wire_error(Some(id), Some(ErrorCode::Unsupported), message)
        }
        Err(OpenFailed::Refused(error)) => wire_error(Some(id), None, format!("{error:#}")),
    };
    send_owed(transport, bound.as_ref(), &reply).await?;
    Ok(())
}

/// Bind the connection to an existing session, loading it first.
async fn attach<T: Transport>(
    transport: &mut T,
    daemon: &Rc<Daemon>,
    bound: &mut Option<Bound>,
    feed: &mut Option<FeedStream>,
    id: u64,
    request: commands::attach::Attach,
    role: Role,
) -> io::Result<()> {
    let commands::attach::Attach { session: name, build, max_bytes, interactive, print } = request;
    let registry = daemon.registry();
    // A root whose session is held attaches as that session does by id.
    let resolved = registry.resolve(&name).map(|resolved| match resolved {
        Resolved::Root(root) => match root.session_id.as_deref().and_then(|id| registry.session(id)) {
            Some(entry) => Resolved::Session(entry),
            None => Resolved::Root(root),
        },
        other => other,
    });
    let reply = match resolved {
        Some(Resolved::Session(entry)) => {
            let entry = registry.joined_writer(entry);
            match registry.adopt_attached(&entry, interactive, print).await {
                Ok(()) => attach_to(transport, daemon, bound, feed, &entry, id, role, build, max_bytes, !interactive).await?,
                Err(error) => wire_error(Some(id), None, format!("{error:#}")),
            }
        }
        Some(Resolved::Root(root)) => match registry.open_root(&root.label, None).await {
            Ok(entry) => attach_to(transport, daemon, bound, feed, &entry, id, role, build, max_bytes, !interactive).await?,
            Err(error) => wire_error(Some(id), None, format!("{error:#}")),
        },
        Some(Resolved::SharedTitle(shared)) => wire_error(Some(id), None, shared.to_string()),
        None => wire_error(Some(id), None, format!("no session named {name}")),
    };
    if matches!(reply, ServerMsg::Attached { .. })
        && let Some(bound) = bound.as_mut()
    {
        bound.print = print;
    }
    send_owed(transport, bound.as_ref(), &reply).await?;
    Ok(())
}

/// Whether a queued message is for the connection rather than its session, so it survives a switch.
fn outlives_switch(message: &ServerMsg) -> bool {
    matches!(message, ServerMsg::RefreshBuild | ServerMsg::LookChanged)
}

/// Subscribe this connection to `entry`'s turns, giving back the subscription it held. A connection
/// is bound to one session at a time, so joining another session moves the subscription with it.
/// The old queue's connection-wide notices move to the new one; the rest of it is dropped.
fn bind(
    daemon: &Daemon,
    bound: &mut Option<Bound>,
    entry: &Rc<SessionEntry>,
    role: Role,
    build: Option<String>,
    minor: u32,
) {
    let registry = daemon.registry();
    // A drop the old subscription counted that no `Resync` has announced yet is still owed to the client:
    // it carries over to the new subscription rather than being zeroed away by the rebind.
    let owed = bound
        .as_ref()
        .map_or(0, |old| old.missed.swap(0, Ordering::Relaxed));
    // Nothing awaits from here to `release`, so no notice can land in the old queue after the drain.
    let notices: Vec<ServerMsg> = bound
        .as_mut()
        .map(|old| std::iter::from_fn(|| old.events.try_recv().ok()).filter(outlives_switch).collect())
        .unwrap_or_default();
    let left = release(registry, bound);
    let (sender, events) = subscriber_channel(daemon.subscriber_queue_depth());
    for notice in notices {
        // The new queue is empty and as deep as the old one, so every notice fits.
        let _ = sender.try_send(notice);
    }
    let missed = Arc::new(AtomicU64::new(owed));
    let (subscription, session) = entry.subscribe(sender, role, build, missed.clone());
    entry.set_subscriber_minor(subscription, minor);
    // Strictly later than the session just left, so the session a client moves to is the newest one
    // that `Registry::most_recent` finds, not a tie that hash order settles.
    entry.touch(now_ms().max(left.map_or(0, |at| at + 1)));
    *bound = Some(Bound {
        session,
        subscription,
        events,
        missed,
        print: false,
        registry: Rc::clone(registry),
        unacked: None,
    });
    registry.watch_wakes(entry);
}

/// Applies staged work before a command when the chat can be taken exclusively. A running turn
/// keeps the chat; its handback applies an explicit reload before announcing the turn's end.
pub(crate) async fn apply_reload(entry: &Rc<SessionEntry>, owed: bool) {
    if owed && let Some(chat) = entry.take_chat() {
        chat.apply_reload().await;
    }
}

/// Reloads an idle chat whose inputs moved on disk, so a session reached by attach or switch shows
/// what is installed now. The stored prompt stays: a resumed session keeps the bytes it was sent,
/// so the provider's cache still hits.
async fn reload_if_moved(entry: &Rc<SessionEntry>) {
    // A request the handback could not take still owes a fresh prompt, even with unchanged inputs.
    if entry.chat().is_some_and(|chat| chat.explicit_reload_pending()) {
        apply_reload(entry, true).await;
        return;
    }
    // The chat clone drops with this statement: one held across the walk would make a turn that
    // starts meanwhile find the chat unavailable.
    let Some(walk) = entry.chat().map(|chat| chat.inputs_moved()) else {
        return;
    };
    match walk.await {
        Ok(true) => {
            if let Some(mut chat) = entry.take_chat() {
                chat.reload_keep_prompt().await;
                chat.put_back();
            }
        }
        Ok(false) => {}
        Err(error) => eprintln!("frank-daemon: session {}: input walk: {error}", entry.id()),
    }
}

/// Subscribe this connection to `entry`'s turns and answer `Attached` with its snapshot. An idle
/// chat whose inputs moved reloads first, so the snapshot shows what is installed now. With
/// `use_held` a chat a `!` run holds is answered from the hold's view; any other hold is waited
/// for, and an `io::Error` is the client gone during that wait.
#[expect(
    clippy::too_many_arguments,
    reason = "the connection's state and the attach request are passed as they are"
)]
async fn attach_to<T: Transport>(
    transport: &mut T,
    daemon: &Rc<Daemon>,
    bound: &mut Option<Bound>,
    feed: &mut Option<FeedStream>,
    entry: &Rc<SessionEntry>,
    id: u64,
    role: Role,
    build: Option<String>,
    max_bytes: Option<usize>,
    use_held: bool,
) -> io::Result<ServerMsg> {
    reload_if_moved(entry).await;
    let unloaded = || {
        wire_error(
            Some(id),
            None,
            format!("session {} could not be loaded", entry.id()),
        )
    };
    let unread = |error: anyhow::Error| {
        eprintln!("frank-daemon: session {} history not read: {error:#}", entry.id());
    };
    let (snapshot, header, held) = loop {
        let Some(chat) = entry.chat() else {
            if !entry.chat_out() {
                return Ok(unloaded());
            }
            if let Some(view) = entry.held_view().filter(|_| use_held) {
                let read = view.history_page(max_bytes).await;
                // The run ended, or another one began, under the read. Otherwise nothing awaits
                // from here to `follow`, so what the run appends reaches this subscriber once.
                if !entry.holds(&view) {
                    continue;
                }
                match read {
                    Ok(page) => break (entry.held_snapshot(&view, page), view.header(), Some(view)),
                    Err(error) => {
                        unread(error);
                        return Ok(unloaded());
                    }
                }
            }
            wait_for_chat(transport, daemon.registry(), bound, feed, entry).await?;
            continue;
        };
        let cap = chat.mirror_max_bytes();
        let budget = max_bytes.map_or(cap, |asked| asked.min(cap));
        let read = chat.history_page(budget);
        // No hold across the read: a command must be free to take the chat.
        drop(chat);
        let read = read.await;
        // The read is kept while a command holds the chat: reading again would lose to the next
        // command as well.
        let chat = loop {
            if let Some(chat) = entry.chat() {
                break chat;
            }
            if !entry.chat_out() {
                return Ok(unloaded());
            }
            wait_for_chat(transport, daemon.registry(), bound, feed, entry).await?;
        };
        // Nothing awaits from here to `bind`, so no event falls between the snapshot and the
        // subscribe. What was appended under the read is added to it; only a rewritten history is
        // read again.
        let snapshot = read
            .and_then(|(revision, page)| chat.catch_up_history_page(&revision, page, budget))
            .and_then(|page| page.map(|page| entry.snapshot(&chat, page)).transpose());
        match snapshot {
            Ok(Some(snapshot)) => {
                let header = serde_json::to_value(chat.session_header()).ok();
                break (snapshot, header, None);
            }
            Ok(None) => {}
            Err(error) => {
                unread(error);
                return Ok(unloaded());
            }
        }
    };
    bind(daemon, bound, entry, role, build, transport.peer_minor());
    if let Some(subscription) = bound.as_ref().map(|bound| bound.subscription) {
        if let Some(view) = held {
            view.follow(subscription);
        }
        raise_asks_on_attach(entry, subscription).await;
    }
    Ok(ServerMsg::Attached {
        id,
        session: Box::new(snapshot),
        header,
        warnings: entry.take_attach_warnings(),
    })
}

/// Waits until the command holding `entry`'s chat ends the hold. The request loop is not reading
/// meanwhile, so this reads the socket itself, as a `!` run does: the peer closing it ends the
/// wait, and a request it sends is answered as busy. A session this connection is still bound to
/// keeps draining into it.
async fn wait_for_chat<T: Transport>(
    transport: &mut T,
    registry: &Registry,
    bound: &mut Option<Bound>,
    feed: &mut Option<FeedStream>,
    entry: &SessionEntry,
) -> io::Result<()> {
    let mut returned = std::pin::pin!(entry.chat_returned());
    loop {
        tokio::select! {
            biased;
            () = &mut returned => return Ok(()),
            line = transport.recv_line() => {
                let Some(line) = line? else {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "connection closed while an attach waited",
                    ));
                };
                if let Some(reply) = held_reply(registry, &line) {
                    send_owed(transport, bound.as_ref(), &reply).await?;
                }
            }
            message = recv_pushed(bound, feed) => send_pushed(transport, bound.as_ref(), message).await?,
        }
    }
}

/// An idle attach re-raises transcript questions and retires the old waiter. A running turn
/// cannot do that: the tool is blocked on the live waiter, so the attaching client is shown
/// each ask still waiting, once, under the same number.
async fn raise_asks_on_attach(entry: &Rc<SessionEntry>, subscription: u64) {
    if entry.turn_active() {
        entry.reraise_pending_asks(subscription);
        return;
    }
    entry.restore_open_questions(subscription).await;
}

/// Give back the subscription a connection holds, so a session with no client attached is
/// evictable again. Detaching is the session's last use, so the idle count that evicts it starts
/// here, not at the attach. Answers the time it stamped the session with, or `None` when the
/// connection held no session.
fn release(registry: &Registry, bound: &mut Option<Bound>) -> Option<u64> {
    let bound = bound.take()?;
    let entry = registry.session(&bound.session.borrow())?;
    entry.unsubscribe(bound.subscription);
    let at = now_ms();
    entry.touch(at);
    Some(at)
}

/// Start a turn on the connection's session. The turn answers through `TurnStarted`, its events
/// and `TurnEnded`, so a `Prompt` that was accepted has no reply of its own; a refusal does.
async fn prompt(
    registry: &Rc<Registry>,
    bound: Option<&mut Bound>,
    id: u64,
    text: String,
    client_id: Option<String>,
    acks: bool,
) -> Option<ServerMsg> {
    let Some(bound) = bound else {
        return Some(wire_error(
            Some(id),
            None,
            "no session is open on this connection; send open or attach first",
        ));
    };
    let session = bound.session.borrow().clone();
    let entry = match registry.resolve(&session) {
        Some(Resolved::Session(entry)) => entry,
        Some(Resolved::SharedTitle(shared)) => {
            return Some(wire_error(Some(id), None, shared.to_string()));
        }
        Some(Resolved::Root(_)) | None => {
            return Some(wire_error(
                Some(id),
                None,
                format!("no session named {session}"),
            ));
        }
    };
    entry.wait_turn_reload().await;
    // The user's typed text, kept for the ask loop of a root chat once the prompt is accepted. A print client's is not his to ask.
    let asked = (!bound.print).then(|| text.clone());
    if entry.turn_active() {
        // A `/name` that names no template or skill of the chat's generation is refused here, as
        // an idle prompt is, so it never reaches the model.
        if let Some(chat) = entry.chat()
            && let Some(line) = chat.unknown_command(&text)
        {
            return Some(wire_error(Some(id), None, line));
        }
        let before_queue = (!bound.print)
            .then(|| entry.chat().map(|chat| chat.queued_texts()))
            .flatten();
        let reply = busy_prompt(registry, &entry, Some(bound.subscription), id, text, client_id).await;
        if reply.is_none() {
            if let Some(before) = before_queue {
                // A running turn takes it into its queue: noted as the queue holds it, expanded, so the
                // continuation matches it. A line withdrawn from the queue before the model sees it
                // makes no ask.
                if let Some(chat) = entry.chat() {
                    let (before_steers, before_follow_ups) = before;
                    let (after_steers, after_follow_ups) = chat.queued_texts();
                    for queued in added_texts(&before_steers, &after_steers)
                        .into_iter()
                        .chain(added_texts(&before_follow_ups, &after_follow_ups))
                    {
                        entry.note_unlanded(&queued);
                    }
                }
            }
            // A typed message sent during an ask round goes first: the round is cut and the turn
            // answers the queued message before it ends.
            registry.defer_for_typed(&entry);
        }
        if reply.is_none() && acks {
            let saved = registry.persist_queue_acked(&entry);
            bound.unacked = Some(Box::pin(async move {
                if saved.await { Ok(()) } else { Err("the queued prompt was not saved") }
            }));
        }
        return reply;
    }
    entry.yield_idle_compaction().await;
    match registry.prompt(&entry, text, Vec::new(), client_id, PromptSource::Interactive, bound.print) {
        Ok(()) => {
            if let Some(text) = asked {
                registry.record_user_ask(&entry, &text);
            }
            if acks {
                // No await since the turn was started, so its user line cannot precede this waiter.
                let landed = entry.prompt_landed();
                let transcript = bound.transcript();
                bound.unacked = Some(Box::pin(async move {
                    // A turn that ended without the line was refused: it keeps its reply.
                    let Ok(message) = landed.await else {
                        return Ok(());
                    };
                    if transcript_written().await
                        && !transcript.is_some_and(|transcript| message_unwritten(&transcript, &message))
                    {
                        Ok(())
                    } else {
                        Err("the prompt was not written to the transcript")
                    }
                }));
            }
            None
        }
        Err(message) => Some(wire_error(Some(id), None, message)),
    }
}

/// Queues `text` onto the turn that holds `entry` as a follow-up, through the dispatcher the stdio
/// `prompt` uses while a turn runs. A turn that a client's attach started, such as a wake for
/// mail that waited while the session was unloaded, holds the session when the client's prompt
/// arrives, so refusing it would fail the client. Success sends nothing: the turn's events
/// carry the answer, as they do for a prompt that starts a turn.
async fn busy_prompt(
    registry: &Registry,
    entry: &Rc<SessionEntry>,
    origin: Option<u64>,
    id: u64,
    text: String,
    client_id: Option<String>,
) -> Option<ServerMsg> {
    let Some(chat) = entry.chat() else {
        return Some(chat_held_out(entry, id, "prompt"));
    };
    let token = entry.cancel_token().unwrap_or_default();
    let line = json!({"type": "prompt", "message": text, "clientId": client_id}).to_string();
    let mut responses = Vec::new();
    if let Err(error) =
        session::busy_line(chat.as_ref(), &token, session::parse(&line), &mut |response| {
            responses.push(response)
        })
        .await
    {
        return Some(wire_error(Some(id), None, format!("{error:#}")));
    }
    // The other attached clients draw the queued row from the `Queue` broadcast, as they do for a
    // stdio prompt that queues (`changes_queue`).
    entry.announce_queue(origin);
    registry.persist_queue(entry);
    responses
        .into_iter()
        .find(|response| !response.success)
        .map(|response| {
            wire_error(
                Some(id),
                None,
                response
                    .error
                    .unwrap_or_else(|| "the prompt was refused".to_owned()),
            )
        })
}

/// Starts a side question on `entry` and answers `started` at once. The answer, the failure or
/// the Esc reaches every attached client as `ServerMsg::Btw`, because this connection must keep
/// serving while the question runs: the Esc that cancels it arrives on it.
fn start_btw(
    entry: &Rc<SessionEntry>,
    id: u64,
    parsed_id: Option<serde_json::Value>,
    kind: &str,
    question: &str,
) -> ServerMsg {
    let Some(chat) = entry.chat() else {
        return chat_held_out(entry, id, kind);
    };
    if entry.btw_running() {
        return wire_error(Some(id), None, "a side question is already running");
    }
    let ask = match chat.btw_ask(question) {
        Ok(ask) => ask,
        Err(error) => return wire_error(Some(id), None, format!("{error:#}")),
    };
    let token = CancellationToken::new();
    entry.begin_btw(token.clone());
    let sid = side_question_sid();
    let entry = entry.clone();
    let reply_sid = sid.clone();
    crate::slow_step::spawn_named("server_side_question", async move {
        // The question owns its snapshot and its own token, so it never touches the chat and a
        // cancelled answer is a cancelled token rather than a failure.
        let outcome = match ask
            .answer(&token, &mut |text| {
                entry.broadcast(ServerMsg::Btw {
                    outcome: BtwOutcome::Delta {
                        sid: sid.clone(),
                        text: text.to_owned(),
                    },
                });
            })
            .await
        {
            Ok(answer) => BtwOutcome::Answer {
                sid: sid.clone(),
                text: answer.text,
                cost_nano: answer.cost_nano,
            },
            Err(_) if token.is_cancelled() => BtwOutcome::Cancelled { sid: sid.clone() },
            Err(error) => BtwOutcome::Failed {
                sid: sid.clone(),
                error: format!("{error:#}"),
            },
        };
        entry.end_btw(outcome.clone());
        entry.broadcast(ServerMsg::Btw { outcome });
    });
    ServerMsg::Rpc {
        id,
        response: RpcResponse::ok(parsed_id, kind, Some(json!({"started": true, "sid": reply_sid}))),
    }
}

/// A side question's id: `sc-` and 4 lowercase hex. `uuid` and `rand` are not dependencies of
/// frank-daemon, so the hex is a per-process counter: consecutive questions never share an id, so a
/// late outcome of an earlier question cannot match the card of a later one.
fn side_question_sid() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("sc-{:04x}", count & 0xffff)
}

/// Ends the running side question, if there is one. The `Btw` broadcast that follows reports it.
fn cancel_btw(
    entry: &Rc<SessionEntry>,
    id: u64,
    parsed_id: Option<serde_json::Value>,
    kind: &str,
) -> ServerMsg {
    let cancelled = entry.cancel_btw();
    ServerMsg::Rpc {
        id,
        response: RpcResponse::ok(parsed_id, kind, Some(json!({"cancelled": cancelled}))),
    }
}

/// Serve one stdio `RpcCommand` line against the connection's session.
#[expect(clippy::too_many_arguments, reason = "the connection's state is passed as it is")]
async fn rpc<T: Transport>(
    daemon: &Rc<Daemon>,
    bound: &mut Option<Bound>,
    feed: &mut Option<FeedStream>,
    transport: &mut T,
    id: u64,
    line: &str,
    role: Role,
    held: &mut VecDeque<io::Result<Option<String>>>,
) -> io::Result<()> {
    let registry = daemon.registry();
    let Some((session, subscription)) = bound
        .as_ref()
        .map(|bound| (bound.session.borrow().clone(), bound.subscription))
    else {
        return send_owed(
            transport,
            bound.as_ref(),
            &wire_error(
                Some(id),
                None,
                "no session is open on this connection; send open or attach first",
            ),
        )
        .await;
    };
    let entry = match registry.resolve(&session) {
        Some(Resolved::Session(entry)) => entry,
        Some(Resolved::SharedTitle(shared)) => {
            return send_owed(
                transport,
                bound.as_ref(),
                &wire_error(Some(id), None, shared.to_string()),
            )
            .await;
        }
        Some(Resolved::Root(_)) | None => {
            return send_owed(
                transport,
                bound.as_ref(),
                &wire_error(Some(id), None, format!("no session named {session}")),
            )
            .await;
        }
    };
    drain_bound_while(transport, bound, feed, entry.wait_turn_reload()).await?;
    let parsed = session::parse(line);
    // A staged mode/profile or an explicit reload the turn could not take is applied before the
    // command reads the chat. A still-running reply keeps its clone, so the exclusive take fails.
    let owed = entry.chat().is_some_and(|chat| chat.reload_pending());
    apply_reload(&entry, owed).await;
    // A `/btw` side question runs beside whatever the session is doing and answers through the
    // session's broadcast, so this request's reply only says it started. The line is parsed once
    // here, and the two commands pulled out here need the entry the shared dispatchers do not take.
    if let Ok((parsed_id, kind, command)) = &parsed {
        match command {
            RpcCommand::Btw(commands::stdio::btw::Btw { question }) => {
                let reply = start_btw(&entry, id, parsed_id.clone(), kind, question);
                return send_owed(transport, bound.as_ref(), &reply).await;
            }
            RpcCommand::CancelBtw(_) => {
                let reply = cancel_btw(&entry, id, parsed_id.clone(), kind);
                return send_owed(transport, bound.as_ref(), &reply).await;
            }
            _ => {}
        }
    }
    // A switch to a session the daemon already holds is accepted even while this session's turn runs:
    // that turn keeps running in the registry. The connection's subscription moves to the target here,
    // or with `resolve_only` at the sender's attach.
    // A switch to a session that is not held meets the busy refusal below.
    let held_switch = match &parsed {
        Ok((parsed_id, kind, RpcCommand::SwitchSession(switch))) => {
            match registry.held_named(&switch.session) {
                Ok(held) => held,
                // A `SharedTitle` names no one session, so the switch is refused here.
                Err(shared) => {
                    let response = RpcResponse::failed(
                        parsed_id.clone(),
                        kind.as_str(),
                        shared.to_string(),
                    );
                    return send_owed(transport, bound.as_ref(), &ServerMsg::Rpc { id, response })
                        .await;
                }
            }
        }
        _ => None,
    };
    // A session file the daemon holds open belongs to its chat, which writes that file, so a rename or
    // delete of it is refused here, before the busy branch below could queue it.
    if let Ok((parsed_id, kind, command)) = &parsed
        && let Some(path) = match command {
            RpcCommand::RenameSessionFile(rename) => Some(&rename.path),
            RpcCommand::DeleteSessionFile(delete) => Some(&delete.path),
            _ => None,
        }
        && registry.open_at_file(Path::new(path)).is_some()
    {
        let response = RpcResponse::failed(
            parsed_id.clone(),
            kind.as_str(),
            "session is open in a chat and cannot be renamed or deleted".to_owned(),
        );
        return send_owed(transport, bound.as_ref(), &ServerMsg::Rpc { id, response }).await;
    }
    // `get_state`, idle or beside a turn, is the chat as of this request. The chat is given up before
    // the transcript count is read, so a command sent meanwhile, or the turn's end, can take it. A
    // chat another holder has out meets the refusals below.
    if let Ok((parsed_id, kind, RpcCommand::GetState(_))) = &parsed
        && let Some(chat) = entry.chat()
    {
        let reading = session::state(chat.as_ref(), entry.turn_active());
        drop(chat);
        let data = drain_bound_while(transport, bound, feed, reading)
            .await?
            .and_then(|state| Ok(serde_json::to_value(state)?));
        let response = match data {
            Ok(data) => RpcResponse::ok(parsed_id.clone(), kind.as_str(), Some(data)),
            Err(error) => {
                RpcResponse::failed(parsed_id.clone(), kind.as_str(), format!("{error:#}"))
            }
        };
        return send_owed(transport, bound.as_ref(), &ServerMsg::Rpc { id, response }).await;
    }
    if entry.turn_active() && held_switch.is_none() {
        // `abort` is the user's stop. `abort_bash` is not: a client also sends it when it drops a `!` run.
        if matches!(&parsed, Ok((_, _, RpcCommand::Abort(_)))) {
            entry.user_stop();
        }
        let Some(chat) = entry.chat() else {
            // A `!` run holds the chat out of the entry. Abort still reaches the token the run
            // began its turn with; the reply waits for that run's `end_turn`, as a turn's abort does.
            if let Ok((parsed_id, kind, command)) = &parsed
                && matches!(command, RpcCommand::Abort(_) | RpcCommand::AbortBash(_))
            {
                if let Some(token) = entry.cancel_token() {
                    token.cancel();
                }
                entry.defer_reply(
                    subscription,
                    id,
                    RpcResponse::ok(parsed_id.clone(), kind.as_str(), None),
                );
                return await_settle(transport, bound, feed, &entry, subscription, id).await;
            }
            // An unparseable line gets the parse error an idle connection gets, not an unloaded answer:
            // a `!` run holds the chat, and the session is not unloaded.
            let (_, kind, _) = match parsed {
                Ok(parsed) => parsed,
                Err(response) => {
                    return send_owed(
                        transport,
                        bound.as_ref(),
                        &ServerMsg::Rpc {
                            id,
                            response: *response,
                        },
                    )
                    .await;
                }
            };
            return send_owed(
                transport,
                bound.as_ref(),
                &chat_held_out(&entry, id, kind.as_str()),
            )
            .await;
        };
        let token = entry.cancel_token().unwrap_or_else(CancellationToken::new);
        let steer = parsed
            .as_ref()
            .ok()
            .and_then(|(_, _, command)| steering_submission(command));
        let changes = parsed
            .as_ref()
            .ok()
            .is_some_and(|(_, _, command)| changes_queue(command));
        let deleted = match &parsed {
            Ok((_, _, RpcCommand::DeleteSessionFile(delete))) => Some(delete.path.clone()),
            _ => None,
        };
        // The user's typed prompt, asked once the chat accepts it. A print client's is not his to ask.
        let print = bound.as_ref().is_some_and(|bound| bound.print);
        let typed = parsed
            .as_ref()
            .ok()
            .and_then(|(_, _, command)| typed_ask_text(command, print));
        // A queue clear drops the queued texts `only` names (all when absent): the unlanded typed
        // messages it drops leave the pen before the model sees them, so they make no ask.
        let clearing = parsed
            .as_ref()
            .ok()
            .is_some_and(|(_, _, command)| matches!(command, RpcCommand::ClearQueue(_)));
        let queued_before = clearing.then(|| chat.queued_texts());
        let typed_before = typed.is_some().then(|| chat.queued_texts());
        // A typed message naming a `/name` the chat's generation has no template or skill for is
        // refused here, as an idle prompt is, so it never reaches the model.
        if let Some((message, ..)) = parsed
            .as_ref()
            .ok()
            .and_then(|(_, _, command)| busy_typed_prompt(command))
            && let Some(line) = chat.unknown_command(&message)
            && let Ok((parsed_id, kind, _)) = &parsed
        {
            let response = RpcResponse::failed(parsed_id.clone(), kind.as_str(), line);
            return send_owed(
                transport,
                bound.as_ref(),
                &ServerMsg::Rpc { id, response },
            )
            .await;
        }
        let typed_busy = parsed
            .as_ref()
            .ok()
            .is_some_and(|(_, _, command)| busy_typed_prompt(command).is_some());
        if !print
            && parsed
                .as_ref()
                .ok()
                .is_some_and(|(_, _, command)| busy_typed_note(command))
            && registry.is_registered_root(&entry)
            && let Some(note) = crate::inbox::open_questions_note(registry, &entry)
        {
            chat.queue_typed_note(note);
        }
        let mut replies: Vec<RpcResponse> = Vec::new();
        let answered = drain_bound_while(
            transport,
            bound,
            feed,
            session::busy_line(chat.as_ref(), &token, parsed, &mut |response| {
                replies.push(response)
            }),
        )
        .await?;
        let deferred = match answered {
            Ok(deferred) => deferred,
            Err(error) => {
                // The line may have queued before it failed, so the queue is saved on this return too.
                if changes {
                    registry.persist_queue(&entry);
                }
                return send_owed(
                    transport,
                    bound.as_ref(),
                    &wire_error(Some(id), None, format!("{error:#}")),
                )
                .await;
            }
        };
        // busy_line answers a steer with exactly one response: a success when the chat accepted it,
        // else a failed response for the refusal. Only an accepted steer records its id. The turn
        // drains a steer only on its own task, so it cannot have taken this one yet.
        let accepted = replies.first().is_some_and(|response| response.success);
        if !accepted {
            chat.clear_typed_notes();
        }
        if let Some(path) = deleted
            && accepted
        {
            registry.forget_unloaded_at_file(Path::new(&path));
        }
        if accepted
            && !print
            && let Some((before_steers, before_follow_ups)) = typed_before
        {
            // A running turn takes it into its queue: noted as the queue holds it, expanded, so the
            // continuation matches it. A line withdrawn before the model sees it makes no ask.
            let (after_steers, after_follow_ups) = chat.queued_texts();
            for queued in added_texts(&before_steers, &after_steers)
                .into_iter()
                .chain(added_texts(&before_follow_ups, &after_follow_ups))
            {
                entry.note_unlanded(&queued);
            }
        }
        if accepted
            && let Some((before_steers, before_follow_ups)) = queued_before
        {
            let (after_steers, after_follow_ups) = chat.queued_texts();
            let dropped = dropped_texts(&before_steers, &after_steers)
                .into_iter()
                .chain(dropped_texts(&before_follow_ups, &after_follow_ups));
            for text in dropped {
                entry.withdraw_unlanded(&text);
            }
        }
        if accepted && let Some((client_id, text)) = steer {
            entry.queue_steer(client_id.as_deref(), &text, chat.queued_steer_count());
        }
        // A queued reply names the running turn the message joins: the message is answered inside that
        // turn, and a held client (`frank -p`, `--mode json`) follows that turn to its end.
        if let Some(turn) = entry.status().turn {
            for response in &mut replies {
                if let Some(data) = response.data.as_mut().and_then(|data| data.as_object_mut())
                    && data.get("disposition").and_then(serde_json::Value::as_str) == Some("queued")
                {
                    data.insert("turn".to_owned(), serde_json::Value::String(turn.clone()));
                }
            }
        }
        // A typed message sent while an ask round ran goes first: the round is cut and the turn
        // answers the queued message before it ends, before the round resumes.
        if accepted && typed_busy {
            registry.defer_for_typed(&entry);
        }
        let awaiting = deferred.is_some();
        if let Some(response) = deferred {
            entry.defer_reply(subscription, id, response);
        }
        drop(chat);
        if changes {
            entry.announce_queue(bound.as_ref().map(|bound| bound.subscription));
            // A reply that acknowledges a queued message leaves once the queue is written.
            if !accepted {
                registry.persist_queue(&entry);
            } else if !registry.persist_queue_acked(&entry).await {
                let refusal = wire_error(Some(id), None, "the queued message was not saved");
                return send_owed(transport, bound.as_ref(), &refusal).await;
            }
        }
        for response in replies {
            send_owed(transport, bound.as_ref(), &ServerMsg::Rpc { id, response }).await?;
        }
        if awaiting {
            return await_settle(transport, bound, feed, &entry, subscription, id).await;
        }
        return Ok(());
    }
    let (parsed_id, kind, command) = match parsed {
        Ok(parsed) => parsed,
        Err(response) => {
            return send_owed(
                transport,
                bound.as_ref(),
                &ServerMsg::Rpc {
                    id,
                    response: *response,
                },
            )
            .await;
        }
    };
    // A session's file has one writer, so switching onto a file the daemon already runs joins that
    // session instead of building a chat over it: a second chat would append its own profile and
    // model rows to a live transcript and run a second model in one session.
    // With `resolve_only` the sender's attach is what joins, so a refused attach leaves it where it was.
    if let Some(held) = held_switch {
        reload_if_moved(&held).await;
        // Binding a session whose file was deleted would strand the connection on it.
        if held.transcript_gone() {
            let error = format!("no session with id {}", held.id());
            let response = RpcResponse::failed(parsed_id, kind.as_str(), error);
            return send_owed(transport, bound.as_ref(), &ServerMsg::Rpc { id, response }).await;
        }
        if !matches!(&command, RpcCommand::SwitchSession(switch) if switch.resolve_only) {
            bind(daemon, bound, &held, role, None, transport.peer_minor());
        }
        let data = Some(json!({"session": held.id()}));
        return send_owed(
            transport,
            bound.as_ref(),
            &ServerMsg::Rpc {
                id,
                response: RpcResponse::ok(parsed_id, kind.as_str(), data),
            },
        )
        .await;
    }
    // A steer or follow-up that reaches an idle session means its turn ended after the client's busy
    // probe. Queued onto the chat, no turn would drain it, so it starts a turn like a plain prompt.
    if let Some((message, images, client_id, source)) = idle_turn_prompt(&command) {
        // Refused here, before the turn starts, as steer::deliver refuses it: a refusal after the reply
        // said `started` would reach no client and drop the text.
        entry.yield_idle_compaction().await;
        // The user's typed prompt, asked once it starts. A print client's is not theirs to ask.
        let print = bound.as_ref().is_some_and(|bound| bound.print);
        let typed = typed_ask_text(&command, print);
        let started = if entry.chat_out() {
            Err("session is busy: a command holds its chat".to_owned())
        } else if let Some(refused) = registry.admission().would_refuse() {
            Err(refused.to_string())
        } else {
            registry.prompt(&entry, message, images, client_id, source, print)
        };
        let response = match started {
            Ok(()) => {
                if let Some(text) = typed {
                    registry.record_user_ask(&entry, &text);
                }
                RpcResponse::ok(
                    parsed_id,
                    kind.as_str(),
                    Some(json!({"disposition": "started", "turn": entry.status().turn})),
                )
            }
            Err(error) => RpcResponse::failed(parsed_id, kind.as_str(), error),
        };
        return send_owed(transport, bound.as_ref(), &ServerMsg::Rpc { id, response }).await;
    }
    if let RpcCommand::Bash(commands::stdio::bash::Bash {
        command,
        exclude_from_context,
    }) = &command
    {
        // The same token Abort and Cancel already signal. A private token left this run running
        // and the chat held, so the session stayed busy after Escape.
        let token = CancellationToken::new();
        let Some(chat) = entry.take_turn_chat(token.clone()) else {
            return send_owed(
                transport,
                bound.as_ref(),
                &wire_error(
                    Some(id),
                    None,
                    format!("session is busy: {} needs an idle session", kind.as_str()),
                ),
            )
            .await;
        };
        let mut stop_reply = None;
        let mut closed = false;
        let run = {
            let mut on_chunk = |chunk: &str| {
                entry.broadcast(ServerMsg::Chunk {
                    text: chunk.to_owned(),
                });
            };
            let mut running = std::pin::pin!(chat.run_bash(
                command,
                exclude_from_context.unwrap_or(false),
                &mut on_chunk,
                &token,
            ));
            let finished = loop {
                tokio::select! {
                    biased;
                    run = &mut running => break Some(run),
                    // The socket before the chunk queue: a chatty command keeps `recv_bound` ready,
                    // and a biased arm after it would never read Escape.
                    line = transport.recv_line() => {
                        match line {
                            Ok(Some(line)) => {
                                if let Some(reply) = bash_stop_reply(&line, entry.id()) {
                                    token.cancel();
                                    stop_reply.get_or_insert(reply);
                                } else if let Some(reply) = held_reply(daemon.registry(), &line) {
                                    if send_owed(transport, bound.as_ref(), &reply).await.is_err() {
                                        token.cancel();
                                        closed = true;
                                        break None;
                                    }
                                }
                            }
                            Ok(None) | Err(_) => {
                                token.cancel();
                                closed = true;
                                break None;
                            }
                        }
                    }
                    message = recv_pushed(bound, feed) => {
                        if send_pushed(transport, bound.as_ref(), message).await.is_err() {
                            token.cancel();
                            closed = true;
                            break None;
                        }
                    }
                }
            };
            match finished {
                Some(run) => run,
                None => running.await,
            }
        };
        chat.put_back();
        entry.end_turn();
        if let Some(reply) = stop_reply {
            send_owed(transport, bound.as_ref(), &reply).await?;
        }
        if closed {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed during a bash run",
            ));
        }
        let response = match run {
            Ok(run) => match serde_json::to_value(&run) {
                Ok(data) => RpcResponse::ok(parsed_id, kind.as_str(), Some(data)),
                Err(error) => RpcResponse::failed(parsed_id, kind.as_str(), error.to_string()),
            },
            Err(error) => RpcResponse::failed(parsed_id, kind.as_str(), format!("{error:#}")),
        };
        return send_owed(transport, bound.as_ref(), &ServerMsg::Rpc { id, response }).await;
    }
    if session::is_read_only(&command)
        && let Some(chat) = entry.chat()
    {
        let served = drain_bound_while(
            transport,
            bound,
            feed,
            session::read_only(chat.as_ref(), kind.as_str(), command),
        )
        .await?;
        let response = match served {
            Ok(data) => RpcResponse::ok(parsed_id, kind.as_str(), data),
            Err(error) => RpcResponse::failed(parsed_id, kind.as_str(), format!("{error:#}")),
        };
        return send_owed(transport, bound.as_ref(), &ServerMsg::Rpc { id, response }).await;
    }
    // An idle compaction gives the chat up for a command, which then runs as it would on an idle chat.
    entry.yield_idle_compaction().await;
    let Some(mut chat) = entry.take_chat() else {
        let _ = crate::log::write_line(&format!(
            "command {} refused: session {} is held by a holder other than this client, so it needs the chat idle",
            kind.as_str(),
            entry.id()
        ));
        return send_owed(
            transport,
            bound.as_ref(),
            &wire_error(
                Some(id),
                None,
                format!("session is busy: {} needs an idle session", kind.as_str()),
            ),
        )
        .await;
    };
    let token = CancellationToken::new();
    // A compaction or handoff outside a turn is long enough to cancel, so the entry holds its token.
    // The chat is held out, so no turn can be using that slot.
    let cancellable = matches!(command, RpcCommand::Compact(_) | RpcCommand::Handoff(_));
    if cancellable {
        entry.hold_cancel(token.clone());
    }
    // A compact run outside a turn is the one compaction a client can see as its own state.
    let compacting = matches!(command, RpcCommand::Compact(_));
    if compacting {
        entry.begin_compacting();
    }
    let deleted = match &command {
        RpcCommand::DeleteSessionFile(delete) => Some(delete.path.clone()),
        _ => None,
    };
    let new_session = matches!(&command, RpcCommand::NewSession(_));
    let work = session::idle_mut(&mut *chat, &kind, command, &token);
    let outcome = read_while(transport, registry, bound.as_ref(), entry.id(), held, work).await;
    if cancellable {
        entry.release_cancel();
    }
    if let (Some(path), Ok(_)) = (&deleted, &outcome) {
        registry.forget_unloaded_at_file(Path::new(path));
    }
    if compacting {
        entry.end_compacting();
    }
    // `/new` builds a chat whose warnings (a broken rule file among them) ride the attach reply its
    // reattaching client asks for, rather than being printed on the daemon's own stderr.
    let attach_warnings = if new_session && outcome.is_ok() {
        chat.take_warnings()
    } else {
        Vec::new()
    };
    chat.put_back();
    let adopted = registry.adopt_identity(&entry);
    // An adopt onto a file another entry owns moves no subscribers, so this connection moves alone.
    if let Some(bound) = bound.as_mut()
        && *bound.session.borrow() != adopted.id()
    {
        bound.subscription = entry.move_subscriber(bound.subscription, &adopted);
    }
    let entry = adopted;
    entry.put_attach_warnings(attach_warnings);
    // `/resume` and `/new` replace the chat, so the wake must watch the new chat's children.
    registry.watch_wakes(&entry);
    // A command that cancelled an idle compaction sends the steers held during it.
    if entry.take_idle_yield() || compacting {
        steer::deliver_held(registry, &entry);
    }
    let response = match outcome {
        Ok(data) => RpcResponse::ok(parsed_id, kind.as_str(), data),
        Err(error) => RpcResponse::failed(parsed_id, kind.as_str(), format!("{error:#}")),
    };
    send_owed(transport, bound.as_ref(), &ServerMsg::Rpc { id, response }).await
}

/// The answer for a request that needs the chat while it is held out of the entry. A `!` run holds
/// the chat out while `turn_active` is true (`take_turn_chat` queues the run), so a held chat is
/// busy, not unloaded: it answers `session is busy: <kind> needs an idle session`, the prefix
/// connection.rs `refresh_on_attach` retries on. The not-loaded text stays for an unloaded session.
fn chat_held_out(entry: &SessionEntry, id: u64, kind: &str) -> ServerMsg {
    let error = if entry.chat_out() {
        format!("session is busy: {kind} needs an idle session")
    } else {
        "the session is not loaded".to_owned()
    };
    wire_error(Some(id), None, error)
}

/// The message an idle session starts as a turn: a prompt, or a steer or follow_up that reached a
/// session whose turn had ended.
fn idle_turn_prompt(
    command: &RpcCommand,
) -> Option<(
    String,
    Vec<frank_types::ImageContent>,
    Option<String>,
    frank_types::hook::PromptSource,
)> {
    match command {
        RpcCommand::Prompt(commands::stdio::prompt::Prompt {
            message,
            images,
            client_id,
            source,
            ..
        }) => Some((message.clone(), images.clone(), client_id.clone(), *source)),
        RpcCommand::Steer(commands::stdio::steer::Steer {
            message,
            images,
            client_id,
            ..
        }) => Some((
            message.clone(),
            images.clone(),
            client_id.clone(),
            frank_types::hook::PromptSource::Interactive,
        )),
        RpcCommand::FollowUp(commands::stdio::follow_up::FollowUp { message, images }) => Some((
            message.clone(),
            images.clone(),
            None,
            frank_types::hook::PromptSource::Interactive,
        )),
        _ => None,
    }
}

/// The texts `after` no longer holds from `before`, counting copies: one per copy the queue lost.
fn dropped_texts(before: &[String], after: &[String]) -> Vec<String> {
    let mut left: Vec<&String> = after.iter().collect();
    let mut dropped = Vec::new();
    for text in before {
        if let Some(at) = left.iter().position(|held| *held == text) {
            left.remove(at);
        } else {
            dropped.push(text.clone());
        }
    }
    dropped
}

/// The texts `after` holds beyond `before`, in order: what a queue took on one accepted message.
fn added_texts(before: &[String], after: &[String]) -> Vec<String> {
    dropped_texts(after, before)
}

/// Whether a busy `RpcCommand` is a message the operator typed, so a root chat's open-question
/// note belongs with it. A daemon notice is not.
fn busy_typed_note(command: &RpcCommand) -> bool {
    match command {
        RpcCommand::Steer(_) | RpcCommand::FollowUp(_) => true,
        RpcCommand::Prompt(prompt) => {
            prompt.source == PromptSource::Interactive
                && !crate::inbox::daemon_notice(&prompt.message)
        }
        _ => false,
    }
}

/// The typed message a busy `RpcCommand` sends: its text, images, client id, prompt source, and
/// whether it queued as a steering message (else a follow-up).
fn busy_typed_prompt(
    command: &RpcCommand,
) -> Option<(String, Vec<ImageContent>, Option<String>, PromptSource, bool)> {
    match command {
        RpcCommand::Prompt(prompt) if prompt.source == PromptSource::Interactive => Some((
            prompt.message.clone(),
            prompt.images.clone(),
            prompt.client_id.clone(),
            prompt.source,
            matches!(prompt.streaming_behavior, Some(StreamingBehavior::Steer)),
        )),
        RpcCommand::Steer(steer) => Some((
            steer.message.clone(),
            steer.images.clone(),
            steer.client_id.clone(),
            PromptSource::Interactive,
            true,
        )),
        RpcCommand::FollowUp(follow_up) => Some((
            follow_up.message.clone(),
            follow_up.images.clone(),
            None,
            PromptSource::Interactive,
            false,
        )),
        _ => None,
    }
}

/// The text the user typed into a chat from a client, when the command is one they sent: an interactive
/// prompt, a steer, or a follow-up. The chat TUI sends a message typed while a turn runs as `Steer`
/// and a queued one as `FollowUp`; a print client's prompt is not his to ask, and a command's own
/// prompt (an extension command or a `/loop` run) is not the user's text.
fn typed_ask_text(command: &RpcCommand, print: bool) -> Option<String> {
    if print {
        return None;
    }
    match command {
        RpcCommand::Prompt(prompt) if prompt.source == PromptSource::Interactive => {
            Some(prompt.message.clone())
        }
        RpcCommand::Steer(steer) => Some(steer.message.clone()),
        RpcCommand::FollowUp(follow_up) => Some(follow_up.message.clone()),
        _ => None,
    }
}

pub(crate) fn wire_error(
    id: Option<u64>,
    code: Option<ErrorCode>,
    message: impl Into<String>,
) -> ServerMsg {
    ServerMsg::Error {
        id,
        code,
        message: message.into(),
    }
}
