//! The one client every daemon consumer uses: `frank daemon start|status|stop|ps|send|steer|`
//! `cancel|attach` and the five `frank lane` ops now, and chat, the task tool and the panel in
//! later PRs.
//!
//! Source: old Frank `crates/frank_daemon/src/client.rs` (539 lines) for the request-and-reply
//! loop and the op names; reshaped onto the v2 `Request`/`ServerMsg` wire and the [`Transport`]
//! trait so a TCP or SSH client is a new transport, not a new client.

use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::path::Path;
use std::time::Duration;

use frank_types::{AgentEvent, Answer};

use crate::commands::entries::Op;
use crate::commands::inbox::{self, InboxCall};
use crate::commands::open::OpenRequest;
use crate::commands::{
    answer, asks, attach, awake, boards, cancel, hello, lane_cancel, lane_send, lanes, owner,
    prompt, rpc, sessions, status, steer, stop, subscribe,
};
use crate::bind::{Silence, bind_within_deadline};
use crate::daemon::{DaemonPaths, StateWord, read_record};
use crate::host::{REATTACH_POLL, call_timed_out, configured_call_deadline, is_call_timeout};
use crate::port::CompactionFailed;
use crate::protocol::{
    AWAKE, AskRow, AwakeState, Capabilities, ClientRoot, DaemonStatus, ErrorCode, HANDOVER, INBOX,
    INBOX_REMIND, INBOX_REOPEN, LaneRow, PANEL_PATCH, PROTOCOL_MINOR, PROTOCOL_VERSION, Request,
    RpcResponse, ServerMsg, SessionSnapshot,
};
use crate::transport::{TcpTransport, Transport, UnixTransport, refusal_as_bad_record};
use frank_ext_wire::ext::EventName;
use frank_types::inbox::InboxItem;
use frank_panel_wire::{PanelState, SessionRowView};

/// The error for a refusal the daemon sent: a `record_too_large` is the bad-record failure, any
/// other is the daemon's own code and message.
pub(crate) fn daemon_refusal(code: Option<ErrorCode>, message: String) -> ClientError {
    match refusal_as_bad_record(code.clone(), &message) {
        Some(error) => ClientError::Io(error),
        None => ClientError::Daemon { code, message },
    }
}

/// A client over any [`Transport`]. Ids are per client and start at 1.
pub struct Client<T: Transport> {
    transport: T,
    next_id: u64,
    headless: bool,
    /// Set by [`Client::observer`]: the daemon is told this client only follows the session and
    /// never answers an ask, so it is sent none and is not counted as attached.
    observer: bool,
    /// The panel document the daemon last sent this client, kept while the client takes patches so
    /// the next patch has a document to apply to.
    feed: Option<PanelState>,
    patched: bool,
    /// What the next subscribe asks for as `reply_chars`, set by [`Client::set_reply_chars`].
    reply_chars: usize,
    /// The host token the hello presents. Only a daemon's non-local listener checks it.
    token: Option<String>,
    /// The session this connection last attached or opened, which [`Client::snapshot`] refetches.
    session: Option<String>,
    /// Set when a bind (open or attach) gave up at the deadline: its reply is still on the wire, so the next reply read is not this client's answer. Every later request fails until the caller reconnects.
    abandoned: bool,
    /// The id of the `status` probe a bind sent and has no answer to yet. Its answer can come after
    /// the bind's own reply, so [`Client::next_msg`] drops it.
    probe: Option<u64>,
    /// Set once this connection has named a skipped event's tag on stderr, so it names one per connection.
    logged_unknown: bool,
}

/// Decodes one record a daemon wrote to a client. An event whose tag this build does not know is
/// skipped: `Ok(None)` tells the caller to read the next record. Any other bad record is the
/// `serde_json` error it always was, so a known tag with a wrong field still fails the read.
pub fn decode_record(
    line: &str,
    logged: &mut bool,
) -> Result<Option<ServerMsg>, serde_json::Error> {
    match serde_json::from_str(line) {
        Ok(message) => Ok(Some(message)),
        Err(error) => match unlisted_tag(line, "/event/type") {
            Some(tag) => {
                name_skipped(&tag, logged);
                Ok(None)
            }
            None => Err(error),
        },
    }
}

/// [`decode_record`] for a line that is one event, as `frank -p --mode json` writes them. The
/// session header that mode writes first is not an event, so it is dropped with no line.
pub fn decode_event(
    line: &str,
    logged: &mut bool,
) -> Result<Option<AgentEvent>, serde_json::Error> {
    match serde_json::from_str(line) {
        Ok(event) => Ok(Some(event)),
        Err(error) => match unlisted_tag(line, "/type") {
            Some(tag) if tag == JSON_SESSION_HEADER => Ok(None),
            Some(tag) => {
                name_skipped(&tag, logged);
                Ok(None)
            }
            None => Err(error),
        },
    }
}

/// The `type` of the session header `frank -p --mode json` writes (`SessionHeader::kind`).
const JSON_SESSION_HEADER: &str = "session";

/// The tag at `pointer` in `line` when `EventName` does not list it. `EventName` lists every
/// `AgentEvent` tag, so `None` is a known tag or a line with no tag there. `ServerMsg::Event` is the
/// only message with an `event` field, so `/event/type` is that event's tag.
fn unlisted_tag(line: &str, pointer: &str) -> Option<String> {
    let record: serde_json::Value = serde_json::from_str(line).ok()?;
    let tag = record.pointer(pointer)?.as_str()?;
    let listed = serde_json::from_value::<EventName>(serde_json::Value::from(tag)).is_ok();
    (!listed).then(|| tag.to_owned())
}

/// The one stderr line for a skipped event, printed the first time a connection skips one.
fn name_skipped(tag: &str, logged: &mut bool) {
    if std::mem::replace(logged, true) {
        return;
    }
    eprintln!(
        "frank: skipped a daemon event with tag `{tag}` this client does not know; the stream reads on"
    );
}

/// What a daemon of the same major reported at the hello.
#[derive(Debug, Clone, PartialEq)]
pub struct Negotiated {
    /// The daemon's minor version; 0 for a daemon that reports none.
    pub minor: u32,
    pub capabilities: Capabilities,
}

/// The client over the default Unix socket transport.
pub type UnixClient = Client<UnixTransport>;

/// The client over the daemon's TCP listener.
pub type TcpClient = Client<TcpTransport>;

/// Why a call did not answer. `NotRunning` is the one a caller reports as "daemon not running".
#[derive(Debug)]
pub enum ClientError {
    /// Nothing is listening on the socket: absent file or refused connection.
    NotRunning,
    /// The connection failed or closed under the call.
    Io(io::Error),
    /// The daemon answered with an error code and message.
    Daemon {
        code: Option<ErrorCode>,
        message: String,
    },
    /// A record that is not the wire, or a reply that is not the op's answer.
    Protocol(String),
    /// The daemon closed the connection before the turn a prompt started ended.
    Closed,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => f.write_str("daemon not running"),
            Self::Io(error) => write!(f, "{error}"),
            Self::Daemon { message, .. } => f.write_str(message),
            Self::Protocol(message) => f.write_str(message),
            Self::Closed => f.write_str("daemon closed the connection before the turn ended"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => Self::NotRunning,
            _ => Self::Io(error),
        }
    }
}

impl UnixClient {
    /// Connect to the daemon socket at `path`. A missing or refused socket is
    /// [`ClientError::NotRunning`].
    ///
    /// A refused connect is retried every [`REATTACH_POLL`] while the daemon of `path` is in its
    /// reload window: from the exec until `readyByMs` (`daemon.reloadReadySecs`, in the activation
    /// record). The daemon keeps its listener across the exec, so a burst overflows the backlog
    /// until the accept loop runs; the window covers the gap between the Ready publish and that loop.
    pub async fn connect(path: &Path) -> Result<Self, ClientError> {
        loop {
            match UnixTransport::connect(path).await {
                Ok(transport) => return Ok(Self::new(transport)),
                Err(error)
                    if error.kind() == io::ErrorKind::ConnectionRefused && mid_reload(path) =>
                {
                    tokio::time::sleep(REATTACH_POLL).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// Whether the activation record beside `socket` names a live daemon, `pending` or `ready`, inside
/// its reload window: from the exec until `readyByMs`, which covers the gap between the Ready
/// publish and the accept loop.
fn mid_reload(socket: &Path) -> bool {
    let Some(record) = socket
        .parent()
        .and_then(|dir| read_record(&DaemonPaths::new(dir.to_path_buf())))
    else {
        return false;
    };
    matches!(record.state, StateWord::Pending | StateWord::Ready)
        && record.socket == socket
        && record
            .ready_by_ms
            .is_some_and(|ready_by_ms| frank_types::now_ms() < ready_by_ms)
        && pid_alive(record.pid)
}

/// Whether a process `pid` exists, this user's or not.
fn pid_alive(pid: u32) -> bool {
    // 0 and negative pids name process groups to `kill`, not one process.
    let Some(pid) = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0) else {
        return false;
    };
    // SAFETY: signal 0 delivers nothing and `kill` takes no pointer; it only checks the pid.
    let found = unsafe { libc::kill(pid, 0) } == 0;
    found || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

impl TcpClient {
    /// Connect to the daemon's TCP listener at `addr`, `ip:port`. A refused connection is
    /// [`ClientError::NotRunning`].
    pub async fn connect(addr: &str) -> Result<Self, ClientError> {
        Ok(Self::new(TcpTransport::connect(addr).await?))
    }
}

impl<T: Transport> Client<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            next_id: 1,
            headless: false,
            observer: false,
            feed: None,
            patched: false,
            reply_chars: 0,
            token: None,
            session: None,
            abandoned: false,
            probe: None,
            logged_unknown: false,
        }
    }

    /// Presents `token` in the hello. The daemon checks it on a non-local listener only.
    pub fn host_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// Declares this client headless in its handshake, so the daemon sends it an ask only when no
    /// interactive client is attached to the session. Call it before the first op.
    pub fn headless(mut self) -> Self {
        self.headless = true;
        self
    }

    /// Declares this client an observer in its handshake: it only follows the session and never
    /// answers an ask, as the daemon's panel feed does, so the daemon sends it no ask, does not
    /// count it as attached and does not let it hold a session loaded. Call it before the first op.
    pub fn observer(mut self) -> Self {
        self.observer = true;
        self
    }

    /// Send one op and wait for the reply that answers its id. Events and turn notices that are
    /// not addressed to this request are skipped, so a client that also subscribes to a session
    /// reads its reply in the same loop.
    pub async fn call(&mut self, op: Op) -> Result<ServerMsg, ClientError> {
        let id = self.send(op).await?;
        loop {
            let message = self.next_msg().await?.ok_or_else(closed_unanswered)?;
            if let Some(reply) = reply_to(id, message) {
                return reply;
            }
        }
    }

    /// [`Client::call`] for an open or attach, giving up only after `limit` of silence from the
    /// daemon: see [`Silence`].
    async fn call_while_heard(
        &mut self,
        op: Op,
        limit: Duration,
    ) -> Result<ServerMsg, ClientError> {
        let mut silence = Silence::new(limit);
        let id = tokio::time::timeout_at(silence.wake(true), self.send(op))
            .await
            .map_err(|_| call_timed_out())??;
        loop {
            let wake = silence.wake(self.probe.is_some());
            let Ok(message) = tokio::time::timeout_at(wake, self.read_msg()).await else {
                if silence.expired() {
                    return Err(call_timed_out());
                }
                let probe = self.send(Op::Status(status::Status {}));
                let probe = tokio::time::timeout_at(silence.wake(true), probe)
                    .await
                    .map_err(|_| call_timed_out())??;
                self.probe = Some(probe);
                continue;
            };
            let message = message?.ok_or_else(closed_unanswered)?;
            silence.heard();
            if self.takes_probe_reply(&message) {
                continue;
            }
            if let Some(reply) = reply_to(id, message) {
                return reply;
            }
        }
    }

    /// Write one request and return its id, so a caller can pick its own loop: one that reads the
    /// messages between the request and its answer, or one that writes several requests before it
    /// reads any.
    pub async fn send(&mut self, op: Op) -> Result<u64, ClientError> {
        if self.abandoned {
            return Err(ClientError::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                "the connection was abandoned after a call timed out",
            )));
        }
        let id = self.next_id;
        self.next_id += 1;
        let name = op.name();
        let request = Request { id, op };
        let line = serde_json::to_string(&request)
            .map_err(|error| ClientError::Protocol(format!("encode request: {error}")))?;
        self.transport.send_line(name, &line, false).await?;
        Ok(id)
    }

    /// The next message the daemon wrote, event lines included, or `None` when the daemon closed
    /// the connection. A panel patch comes back as the whole document it produces, so a caller
    /// reads a subscription the same whether or not the daemon sends patches.
    pub async fn next_msg(&mut self) -> Result<Option<ServerMsg>, ClientError> {
        loop {
            let message = self.read_msg().await?;
            if !message.as_ref().is_some_and(|message| self.takes_probe_reply(message)) {
                return Ok(message);
            }
        }
    }

    /// Whether `message` answers the outstanding probe, which then stops being outstanding. The
    /// daemon answers it with its status, or with a busy error while the chat is held.
    fn takes_probe_reply(&mut self, message: &ServerMsg) -> bool {
        let reply = match message {
            ServerMsg::DaemonStatus { id, .. } => Some(*id),
            ServerMsg::Error { id, .. } => *id,
            _ => None,
        };
        let taken = reply.is_some() && reply == self.probe;
        if taken {
            self.probe = None;
        }
        taken
    }

    /// [`Client::next_msg`] with the probe's answer left in. Cancel safe: its one await is
    /// [`Transport::recv_line`].
    async fn read_msg(&mut self) -> Result<Option<ServerMsg>, ClientError> {
        let message = loop {
            let Some(line) = self.transport.recv_line().await? else {
                return Ok(None);
            };
            let decoded = decode_record(&line, &mut self.logged_unknown)
                .map_err(|error| ClientError::Protocol(format!("decode reply: {error}")))?;
            if let Some(message) = decoded {
                break message;
            }
        };
        match message {
            ServerMsg::Feed { state } if self.patched => {
                self.feed = Some((*state).clone());
                Ok(Some(ServerMsg::Feed { state }))
            }
            ServerMsg::FeedPatch { patch } => {
                let document = self.feed.as_mut().ok_or_else(|| {
                    ClientError::Protocol("a panel patch arrived before a panel document".into())
                })?;
                patch.apply(document).map_err(|error| {
                    ClientError::Protocol(format!("apply panel patch: {error}"))
                })?;
                Ok(Some(ServerMsg::Feed {
                    state: Box::new(document.clone()),
                }))
            }
            other => Ok(Some(other)),
        }
    }

    /// The protocol handshake. A daemon of another major refuses it, which comes back as
    /// [`ClientError::Daemon`] with [`ErrorCode::VersionMismatch`]; a reply naming another major
    /// is the same refusal. A daemon of the same major and any minor is accepted, and the minor
    /// and capabilities it reports come back.
    pub async fn hello(&mut self) -> Result<Negotiated, ClientError> {
        self.hello_as(None).await
    }

    /// [`Client::hello`] for a foreign harness: `client_root` is its identity, carried on the hello.
    pub async fn hello_as(
        &mut self,
        client_root: Option<ClientRoot>,
    ) -> Result<Negotiated, ClientError> {
        match self
            .call(Op::Hello(hello::Hello {
                protocol: PROTOCOL_VERSION,
                minor: PROTOCOL_MINOR,
                machine: None,
                token: self.token.clone(),
                headless: self.headless,
                observer: self.observer,
                client_root,
            }))
            .await?
        {
            ServerMsg::Hello {
                protocol,
                minor,
                capabilities,
                ..
            } if protocol == PROTOCOL_VERSION => Ok(Negotiated {
                minor,
                capabilities,
            }),
            ServerMsg::Hello { protocol, .. } => Err(ClientError::Daemon {
                code: Some(ErrorCode::VersionMismatch),
                message: format!(
                    "daemon speaks protocol major {protocol}; this client speaks major {PROTOCOL_VERSION}"
                ),
            }),
            other => Err(unexpected("a hello reply", &other)),
        }
    }

    /// Handshake, then ask for the daemon's panel feed, as patches when the daemon names
    /// `panel_patch`. Documents arrive afterwards from [`Self::next_msg`] as [`ServerMsg::Feed`]
    /// messages, whole in either case.
    pub async fn subscribe(&mut self) -> Result<(), ClientError> {
        self.subscribe_viewed(false, None).await
    }

    /// Sets how many characters of the end of each streaming reply its `viewed` leaves out the next
    /// [`Self::subscribe_viewed`] asks for; 0 asks for none.
    pub fn set_reply_chars(&mut self, reply_chars: usize) {
        self.reply_chars = reply_chars;
    }

    /// As [`Self::subscribe`], with the reply text of only the `viewed` lanes; `None` asks for every
    /// lane's. `process_list` asks the daemon to read the machine process list. Called again on a
    /// subscribed connection it replaces the subscription, and the whole document follows.
    pub async fn subscribe_viewed(
        &mut self,
        process_list: bool,
        viewed: Option<BTreeSet<String>>,
    ) -> Result<(), ClientError> {
        let daemon = self.hello().await?;
        let patches = daemon.capabilities.has(PANEL_PATCH);
        self.patched = patches;
        let request = subscribe::Subscribe {
            patches,
            inbox_rows: patches,
            process_list,
            viewed,
            reply_chars: self.reply_chars,
        };
        match self
            .call(Op::Subscribe(request.for_minor(daemon.minor)))
            .await?
        {
            ServerMsg::Ok { .. } => Ok(()),
            other => Err(ClientError::Protocol(format!(
                "expected an ok reply to subscribe, got {other:?}"
            ))),
        }
    }

    /// Handshake, then every ask waiting for an answer in `session`, else in every session.
    pub async fn asks(&mut self, session: Option<&str>) -> Result<Vec<AskRow>, ClientError> {
        self.hello().await?;
        let op = Op::Asks(asks::Asks {
            session: session.map(str::to_owned),
        });
        match self.call(op).await? {
            ServerMsg::Asks { asks, .. } => Ok(asks),
            other => Err(unexpected("an asks reply", &other)),
        }
    }

    /// Handshake, then answer the ask numbered `ask` of `session`, else of the only session that
    /// has it waiting.
    pub async fn answer(
        &mut self,
        ask: u64,
        session: Option<&str>,
        answers: Vec<Answer>,
    ) -> Result<(), ClientError> {
        self.hello().await?;
        let op = Op::Answer(answer::AnswerOp {
            ask,
            answers,
            session: session.map(str::to_owned),
        });
        match self.call(op).await? {
            ServerMsg::Ok { .. } => Ok(()),
            other => Err(unexpected("an ok reply to answer", &other)),
        }
    }

    /// Handshake, then ask for the daemon's own status.
    pub async fn status(&mut self) -> Result<DaemonStatus, ClientError> {
        self.hello().await?;
        match self.call(Op::Status(status::Status {})).await? {
            ServerMsg::DaemonStatus { status, .. } => Ok(status),
            other => Err(unexpected("a daemon status reply", &other)),
        }
    }

    /// Handshake, then ask the daemon to force its sleep hold on or off, or report it. Answers with
    /// the state after the action. A daemon that names no [`AWAKE`] capability is an `Err`: it is
    /// older than this client and must be restarted.
    pub async fn awake(&mut self, action: awake::AwakeAction) -> Result<AwakeState, ClientError> {
        let negotiated = self.hello().await?;
        if !negotiated.capabilities.has(AWAKE) {
            return Err(ClientError::Protocol(
                "the daemon is older than this client and names no awake capability; restart it (frank daemon restart)"
                    .to_owned(),
            ));
        }
        match self.call(Op::Awake(awake::Awake { action })).await? {
            ServerMsg::Awake { state, .. } => Ok(state),
            other => Err(unexpected("an awake reply", &other)),
        }
    }

    /// Handshake, then one inbox call, answered with the items it touched. A daemon that names no
    /// [`INBOX`] capability is an `Err`: it is older than this client and must be restarted.
    pub async fn inbox(&mut self, call: InboxCall) -> Result<Vec<InboxItem>, ClientError> {
        let negotiated = self.hello().await?;
        if !negotiated.capabilities.has(INBOX) {
            return Err(ClientError::Protocol(
                "the daemon is older than this client and names no inbox capability; restart it (frank daemon restart)"
                    .to_owned(),
            ));
        }
        if matches!(call, InboxCall::Remind { .. }) && !negotiated.capabilities.has(INBOX_REMIND) {
            return Err(ClientError::Protocol(
                "the daemon is older than this client and names no inbox_remind capability; restart it (frank daemon restart)"
                    .to_owned(),
            ));
        }
        if matches!(call, InboxCall::Reopen { .. }) && !negotiated.capabilities.has(INBOX_REOPEN) {
            return Err(ClientError::Protocol(
                "the daemon is older than this client and names no inbox_reopen capability; restart it (frank daemon restart)"
                    .to_owned(),
            ));
        }
        match self.call(Op::Inbox(inbox::Inbox { call })).await? {
            ServerMsg::Inbox { items, .. } => Ok(items),
            other => Err(unexpected("an inbox reply", &other)),
        }
    }

    /// Handshake, then ask the daemon to hand its lanes to the next daemon and exit at once. `build`
    /// is this client's build sha: the daemon refuses a handover from any other build, which is an
    /// `Err`. `Ok(false)` still means the daemon names no [`HANDOVER`] capability, which is every
    /// daemon built before minor 2: the op is not sent, because a daemon that does not name it may
    /// not take it, and the caller drains it with SIGTERM instead.
    pub async fn handover(&mut self, build: &str) -> Result<bool, ClientError> {
        let negotiated = self.hello().await?;
        if !negotiated.capabilities.has(HANDOVER) {
            return Ok(false);
        }
        let handover = stop::Handover {
            build: Some(build.to_string()),
        };
        match self.call(Op::Handover(handover)).await? {
            ServerMsg::Ok { .. } => Ok(true),
            other => Err(unexpected("an ok reply to handover", &other)),
        }
    }

    /// Handshake, then bind this connection to a session: a new one, the most recent one, or the
    /// one `request.target` names. Every event of that session follows on this connection. The
    /// hello waits at most `rpc.callTimeoutSecs`. The open then waits as long as the daemon
    /// answers a `status` probe, and fails after that long of silence. Either failure is
    /// `daemon call timed out`.
    pub async fn open(
        &mut self,
        mut request: OpenRequest,
        max_bytes: Option<usize>,
    ) -> Result<SessionSnapshot, ClientError> {
        if max_bytes.is_some() {
            request.max_bytes = max_bytes;
        }
        self.open_marked(request, || {}).await
    }

    /// [`Client::open`], calling `on_send` after the hello succeeds and before the open is written,
    /// so a caller knows from then on the daemon may hold what the request names.
    pub async fn open_marked(
        &mut self,
        request: OpenRequest,
        on_send: impl FnOnce(),
    ) -> Result<SessionSnapshot, ClientError> {
        self.bind(Op::Open(request), on_send).await
    }

    /// Handshake, then bind this connection to the session `id` the daemon already holds. The
    /// hello waits at most `rpc.callTimeoutSecs`. The attach then waits as long as the daemon
    /// answers a `status` probe, and fails after that long of silence. Either failure is
    /// `daemon call timed out`.
    pub async fn attach(
        &mut self,
        id: &str,
        max_bytes: Option<usize>,
    ) -> Result<SessionSnapshot, ClientError> {
        let op = Op::Attach(attach::Attach {
            session: id.to_owned(), interactive: false, print: false,
            build: None,
            max_bytes,
        });
        self.bind(op, || {}).await
    }

    /// The hello under the deadline, then `on_send`, then the open or attach `op` under [`Silence`].
    async fn bind(
        &mut self,
        op: Op,
        on_send: impl FnOnce(),
    ) -> Result<SessionSnapshot, ClientError> {
        let bound = async {
            bind_within_deadline(self.hello()).await?;
            on_send();
            let reply = match configured_call_deadline() {
                Some(limit) => self.call_while_heard(op, limit).await?,
                None => self.call(op).await?,
            };
            self.adopt(reply)
        }
        .await;
        self.abandon_on_timeout(bound)
    }

    /// A bind that gave up leaves its request unanswered on this connection. Marks the client abandoned, so the next request fails instead of reading this bind's reply.
    fn abandon_on_timeout<T2>(
        &mut self,
        result: Result<T2, ClientError>,
    ) -> Result<T2, ClientError> {
        if matches!(&result, Err(ClientError::Io(error)) if is_call_timeout(error)) {
            self.abandoned = true;
        }
        result
    }

    async fn attached(&mut self, op: Op) -> Result<SessionSnapshot, ClientError> {
        let reply = self.call(op).await?;
        self.adopt(reply)
    }

    /// Takes the session an `attached` reply names as this client's own.
    fn adopt(&mut self, reply: ServerMsg) -> Result<SessionSnapshot, ClientError> {
        match reply {
            ServerMsg::Attached { session, .. } => {
                self.session = Some(session.id.clone());
                Ok(*session)
            }
            other => Err(unexpected("an attached reply", &other)),
        }
    }

    /// Refetches the snapshot of the session this client is attached to. Attaching again rebinds this
    /// connection to that session and answers with its current state. `Err` when no session was attached.
    pub async fn snapshot(&mut self) -> Result<SessionSnapshot, ClientError> {
        let Some(session) = self.session.clone() else {
            return Err(ClientError::Protocol("no session is attached to this client".to_owned()));
        };
        self.attached(Op::Attach(attach::Attach {
            session, interactive: false, print: false,
            build: None,
            max_bytes: None,
        }))
        .await
    }

    /// Handshake, then every session the daemon holds, loaded or unloaded. The hello and the
    /// list together wait at most `rpc.callTimeoutSecs`; past it the call fails with
    /// `daemon call timed out`.
    pub async fn sessions(&mut self) -> Result<Vec<SessionRowView>, ClientError> {
        let bound = bind_within_deadline(async {
            self.hello().await?;
            match self.call(Op::Sessions(sessions::Sessions {})).await? {
                ServerMsg::Sessions { sessions, .. } => Ok(sessions),
                other => Err(unexpected("a sessions reply", &other)),
            }
        })
        .await;
        self.abandon_on_timeout(bound)
    }

    /// Handshake, then run one turn, reporting every event to `on_event`. `Ok` carries the turn's
    /// error text when the turn ended with one.
    pub async fn prompt(
        &mut self,
        text: &str,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
    ) -> Result<Option<String>, ClientError> {
        self.prompt_observed(text, on_event, &mut |_: &str| {})
            .await
    }

    /// [`Self::prompt`], also telling `on_turn` the turn id the first time the daemon's status names
    /// one, so a caller can address the running turn before it ends.
    pub async fn prompt_observed(
        &mut self,
        text: &str,
        on_event: &mut (dyn FnMut(AgentEvent) + Send),
        on_turn: &mut (dyn FnMut(&str) + Send),
    ) -> Result<Option<String>, ClientError> {
        self.hello().await?;
        let mut turn_announced = false;
        // A headless client keeps no optimistic row, so it mints no submission id and the daemon
        // echoes nothing back for this prompt.
        let id = self
            .send(Op::Prompt(prompt::Prompt {
                text: text.to_owned(),
                client_id: None,
            }))
            .await?;
        let mut answer_ids = Vec::new();
        loop {
            let Some(message) = self.next_msg().await? else {
                return Err(ClientError::Closed);
            };
            if let ServerMsg::Resync { .. } = message {
                // The daemon dropped events for this client, possibly the `TurnEnded` that ends this turn.
                // The refetched snapshot says whether a turn still runs. None running means the outcome was
                // not confirmed, so it is an error, as the chat's resync reports it.
                if self.snapshot().await?.status.turn.is_none() {
                    return Ok(Some(
                        "the turn ended while the daemon dropped events for this client, so its outcome could not be confirmed"
                            .to_owned(),
                    ));
                }
                continue;
            }
            if is_unsolicited_push(&message) {
                continue;
            }
            match message {
                ServerMsg::TurnStarted => {}
                ServerMsg::Status { status, .. } => {
                    if !turn_announced && let Some(turn) = status.turn.as_deref() {
                        turn_announced = true;
                        on_turn(turn);
                    }
                }
                ServerMsg::Submitted { .. }
                | ServerMsg::Queue { .. }
                | ServerMsg::AskClosed { .. }
                | ServerMsg::Wake { .. }
                | ServerMsg::Reloading { .. } => {}
                ServerMsg::Event { event } => on_event(event),
                ServerMsg::TurnEnded { error, .. } => { if let Some(f) = error.as_deref().and_then(CompactionFailed::from_error_text) { eprintln!("frank: warning: {f}"); return Ok(None); } return Ok(error); }
                ServerMsg::Ask { ask, .. } => {
                    // A headless client has no picker: an empty answer lets the ask tool report
                    // that to the model and the turn go on.
                    let answer = self
                        .send(Op::Answer(answer::AnswerOp {
                            ask,
                            session: None,
                            answers: Vec::new(),
                        }))
                        .await?;
                    answer_ids.push(answer);
                }
                ServerMsg::Ok { id: reply } if answer_ids.contains(&reply) => {}
                ServerMsg::Error {
                    id: Some(reply), ..
                } if answer_ids.contains(&reply) => {}
                ServerMsg::Error {
                    id: reply,
                    code,
                    message,
                } if reply.is_none() || reply == Some(id) => {
                    return Err(daemon_refusal(code, message));
                }
                other => return Err(unexpected("a turn", &other)),
            }
        }
    }

    /// Handshake, then queue `text` onto the running turn of `session`, else of the bound one.
    pub async fn steer(&mut self, session: Option<&str>, text: &str) -> Result<(), ClientError> {
        self.hello().await?;
        let op = Op::Steer(steer::Steer {
            session: session.map(str::to_owned),
            text: text.to_owned(),
            client_id: None,
        });
        match self.call(op).await? {
            ServerMsg::Ok { .. } => Ok(()),
            other => Err(unexpected("an ok reply to steer", &other)),
        }
    }

    /// Handshake, then end the running turn of `session`, else of the bound one, as aborted.
    pub async fn cancel(&mut self, session: Option<&str>) -> Result<(), ClientError> {
        self.hello().await?;
        let op = Op::Cancel(cancel::Cancel {
            session: session.map(str::to_owned),
        });
        match self.call(op).await? {
            ServerMsg::Ok { .. } => Ok(()),
            other => Err(unexpected("an ok reply to cancel", &other)),
        }
    }

    /// Handshake, then run one stdio `RpcCommand` line against the bound session.
    pub async fn rpc(&mut self, command: &str) -> Result<RpcResponse, ClientError> {
        self.hello().await?;
        match self
            .call(Op::Rpc(rpc::Rpc {
                command: command.to_owned(),
            }))
            .await?
        {
            ServerMsg::Rpc { response, .. } => Ok(response),
            other => Err(unexpected("an rpc reply", &other)),
        }
    }

    /// Handshake, then every lane the daemon's tree holds, in admission order.
    pub async fn lanes(&mut self) -> Result<Vec<LaneRow>, ClientError> {
        self.hello().await?;
        match self.call(Op::Lanes(lanes::Lanes { lane: None, running_or_under: None })).await? {
            ServerMsg::Lanes { lanes, .. } => Ok(lanes),
            other => Err(unexpected("a lanes reply", &other)),
        }
    }

    /// Handshake, then the lanes `parent` owns.
    pub async fn owner(&mut self, parent: &str) -> Result<Vec<String>, ClientError> {
        self.hello().await?;
        match self
            .call(Op::Owner(owner::Owner {
                parent: parent.to_owned(),
            }))
            .await?
        {
            ServerMsg::Owner { lanes, .. } => Ok(lanes),
            other => Err(unexpected("an owner reply", &other)),
        }
    }

    /// Handshake, then cancel one lane and wait until its task has settled.
    pub async fn lane_cancel(
        &mut self,
        lane: &str,
        session: Option<&str>,
    ) -> Result<(), ClientError> {
        self.hello().await?;
        match self
            .call(Op::LaneCancel(lane_cancel::LaneCancel {
                lane: lane.to_owned(),
                session: session.map(str::to_owned),
            }))
            .await?
        {
            ServerMsg::Ok { .. } => Ok(()),
            other => Err(unexpected("an ok reply to lane cancel", &other)),
        }
    }

    /// Handshake, then every task board the daemon holds, one per parent session.
    pub async fn boards(&mut self) -> Result<Vec<frank_lanes::board::Snapshot>, ClientError> {
        self.hello().await?;
        match self.call(Op::Boards(boards::Boards {})).await? {
            ServerMsg::Boards { boards, .. } => Ok(boards),
            other => Err(unexpected("a boards reply", &other)),
        }
    }

    /// Handshake, then deliver `text` into a lane's inbox.
    pub async fn lane_send(&mut self, lane: &str, text: &str) -> Result<(), ClientError> {
        self.hello().await?;
        match self
            .call(Op::LaneSend(lane_send::LaneSend {
                lane: lane.to_owned(),
                text: text.to_owned(),
            }))
            .await?
        {
            ServerMsg::LaneSent { .. } => Ok(()),
            other => Err(unexpected("a lane sent reply", &other)),
        }
    }
}

/// The error for a connection that closed with a request unanswered.
fn closed_unanswered() -> ClientError {
    ClientError::Io(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "daemon closed the connection before answering",
    ))
}

/// What `message` is to the request `id`: its reply or refusal, or `None` for a push or a turn
/// notice the caller reads past.
fn reply_to(id: u64, message: ServerMsg) -> Option<Result<ServerMsg, ClientError>> {
    if is_unsolicited_push(&message) {
        return None;
    }
    match message {
        ServerMsg::Event { .. }
        | ServerMsg::TurnStarted
        | ServerMsg::TurnEnded { .. }
        | ServerMsg::Status { .. }
        | ServerMsg::Submitted { .. }
        | ServerMsg::Queue { .. }
        | ServerMsg::AskClosed { .. }
        | ServerMsg::Reloading { .. }
        | ServerMsg::Wake { .. }
        | ServerMsg::Ask { .. } => None,
        ServerMsg::Error {
            id: Some(reply),
            code,
            message,
        } if reply == id => Some(Err(daemon_refusal(code, message))),
        ServerMsg::Error {
            id: None,
            code,
            message,
        } => Some(Err(daemon_refusal(code, message))),
        reply => Some(Ok(reply)),
    }
}

/// The error for a reply that is not the answer the op asked for.
pub(crate) fn unexpected(expected: &str, got: &ServerMsg) -> ClientError {
    ClientError::Protocol(format!("expected {expected}, got {got:?}"))
}

/// The id-less pushes an attached client gets while it waits on a request or a turn. None of them
/// answers the request or ends the turn, so `reply_to` and `prompt_observed` skip them all through this
/// one test. `prompt_observed` reads a `Resync` before this test, because the snapshot it refetches may
/// show the turn ended. A `FeedPatch` never reaches them: [`Client::next_msg`] turns it into a
/// `Feed` or refuses it.
fn is_unsolicited_push(message: &ServerMsg) -> bool {
    matches!(
        message,
        ServerMsg::Chunk { .. }
            | ServerMsg::Feed { .. }
            | ServerMsg::Btw { .. }
            | ServerMsg::RefreshBuild
            | ServerMsg::LookChanged
            | ServerMsg::Resync { .. }
    )
}
