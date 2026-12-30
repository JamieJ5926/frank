//! An MCP client over one server: handshake, paginated tool listing, and request/response
//! matching. A stdio server is a supervised child. The supervisor owns its process; a reader task
//! answers waiters from its stdout, and a writer task is the only writer to its stdin. When the
//! child dies, the next call reconnects through the supervisor. A streamable HTTP server is
//! reached through `HttpTransport`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::future::pending;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use frank_ext_wire::ext::META_TOOL_CALL_ID;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock, RwLockReadGuard, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::config::{FrankRow, McpServerConfig, McpTransport, resolve_env};
use super::http::{self, HttpError, HttpTransport};
use super::lock;
use super::mask::{self, Shown};
use super::oauth::OAuthToken;
use crate::supervisor::ChildrenConfig;
use crate::supervisor::{ChildConn, ChildKey, ChildSpec, ChildState, Scope, SupervisorHandle};
use frank_config::app::McpConfig;
use frank_ext_wire::ext::{
    CAPABILITY, CommandSpec, EventName, ExtCaps, HostCaps, OUTPUT, PROTOCOL, ToolOutput,
};
use frank_ext_wire::rpc::{METHOD_NOT_FOUND, Message, RpcError};
use frank_fs::path_utils::expand_tilde;
use frank_settings::mcp::McpSettings;
use frank_types::JsonObject;

pub(super) mod dormant;

const SERVER_EXITED: &str = "MCP server exited (stdout closed)";
const CLIENT_CLOSED: &str = "MCP client closed";
/// The reason a connect gives when the child is still restarting after its last attempt.
const STILL_RESTARTING: &str = "the child was still restarting after the last attempt";
const NO_PROTOCOL_VERSIONS: &str = "no MCP protocol versions are configured";
const UNSUPPORTED_VERSION: &str = "MCP server selected unsupported protocol version ";
const INVALID_INITIALIZE: &str = "Invalid MCP initialize result: ";
const INVALID_TOOLS_LIST: &str = "Invalid MCP tools/list result: ";
const REPEATED_CURSOR: &str = "MCP tools/list repeated cursor ";

type Answer = Result<Value, String>;
type Waiters = Arc<Mutex<HashMap<u64, oneshot::Sender<Answer>>>>;
type ProgressRoutes = Arc<Mutex<HashMap<u64, mpsc::UnboundedSender<Progress>>>>;
pub type RestartNotice = Arc<dyn Fn() + Send + Sync>;

/// What a running `tools/call` receives: a `notifications/progress` as the server sent it, or a
/// `frank/output` line of its own call.
pub enum Progress {
    Mcp(Value),
    Output(ToolOutput),
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpToolDef {
    pub name: String,
    pub description: Option<String>,
    pub title: Option<String>,
    pub input_schema: Value,
}

/// The severity of a `notifications/message`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevelName {
    Debug,
    Info,
    Warning,
    Error,
}

/// How long one request may run, and how long it may keep its waiter after cancellation.
#[derive(Debug, Clone, Copy, Default)]
pub struct CallPolicy {
    /// `None` means the request has no timeout.
    pub timeout: Option<Duration>,
    /// When set, a cancelled request keeps its waiter this long, so an answer that arrives
    /// during the grace period is returned as `Cancelled { answered: Some(_) }`.
    pub wait_after_cancel: Option<Duration>,
}

#[derive(Debug)]
pub enum CallFailure {
    TimedOut(Duration),
    Cancelled { answered: Option<Value> },
    Failed(String),
}

impl CallFailure {
    pub fn into_message(self) -> String {
        match self {
            Self::TimedOut(limit) => timed_out_message(limit),
            Self::Cancelled { .. } => "cancelled".to_string(),
            Self::Failed(message) => message,
        }
    }
}

/// A failed request or handshake. `transient` is set only when a connect retry may clear it: an HTTP
/// status, or a stdio child whose pipes an earlier connection still claims.
struct Failure {
    message: String,
    transient: bool,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            transient: false,
        }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}

impl From<HttpError> for Failure {
    fn from(error: HttpError) -> Self {
        Self {
            transient: error.is_transient(),
            message: error.message,
        }
    }
}

fn timed_out_message(limit: Duration) -> String {
    format!("request timed out after {}ms", limit.as_millis())
}

fn timed_out(limit: Duration) -> Failure {
    timed_out_message(limit).into()
}

/// What the server reported in its handshake, kept across reconnects.
#[derive(Default)]
struct Catalog {
    tools: Vec<McpToolDef>,
    instructions: Option<String>,
    /// The `experimental.frank` answer, present for a frank row.
    frank: Option<ExtCaps>,
}

/// A request an extension sends to the host, routed to the session it names.
#[derive(Debug)]
pub struct ServerRequest {
    pub ext: Arc<str>,
    pub id: Value,
    pub method: String,
    pub params: Option<Value>,
}

#[derive(Default)]
struct Sink {
    tx: Option<mpsc::UnboundedSender<ServerRequest>>,
    /// Requests that arrived before a sink was set.
    buffered: Vec<ServerRequest>,
}

#[derive(Default)]
struct Log {
    errors: VecDeque<(LogLevelName, String)>,
    messages: Vec<String>,
}

/// State that outlives one connection to a stdio server: progress routes, request ids, the
/// catalog, the frank capability and the reader's sinks. A reconnect keeps all of it, so a
/// caller's progress stream, ids and extension wiring stay valid.
#[derive(Clone)]
struct Shared {
    name: Arc<str>,
    /// The host's capability object, present for a frank row only.
    host_caps: Option<HostCaps>,
    progress: ProgressRoutes,
    ids: Arc<AtomicU64>,
    catalog: Arc<Mutex<Catalog>>,
    /// The first connection's frank capability. A restart must match it.
    caps: Arc<Mutex<Option<ExtCaps>>>,
    sink: Arc<Mutex<Sink>>,
    restart: Arc<Mutex<Option<RestartNotice>>>,
    log: Arc<Mutex<Log>>,
    /// The session each server request still awaiting an answer names, keyed by its JSON id.
    /// A cancel finds its session here, so it reaches the session that owns the request.
    inbound: Arc<Mutex<HashMap<String, String>>>,
    /// The running `tools/call`s by their `frank/toolCallId`, so a nested request finds its parent.
    calls: Arc<Mutex<HashMap<String, CancellationToken>>>,
    /// Most `tools/list` pages a server may return.
    max_list_pages: usize,
    /// Depth of the queue of outgoing lines to the child's stdin.
    write_queue_depth: usize,
    /// Most error-level diagnostic lines the ring keeps.
    diagnostic_lines: usize,
    /// Most `notifications/message` texts kept until `take_messages`.
    message_limit: usize,
    /// Most bytes of one stdout line a stdio server may write, newline included.
    stdio_line_max_bytes: usize,
}

impl Shared {
    fn new(name: &str, host_caps: Option<HostCaps>, caps: &McpSettings) -> Self {
        Self {
            name: Arc::from(name),
            host_caps,
            progress: ProgressRoutes::default(),
            // Ids start at 1, so 0 never appears on the wire.
            ids: Arc::new(AtomicU64::new(1)),
            catalog: Arc::default(),
            caps: Arc::default(),
            sink: Arc::default(),
            restart: Arc::default(),
            log: Arc::default(),
            inbound: Arc::default(),
            calls: Arc::default(),
            max_list_pages: caps.max_list_pages,
            write_queue_depth: caps.write_queue_depth,
            diagnostic_lines: caps.diagnostic_lines,
            message_limit: caps.message_limit,
            stdio_line_max_bytes: caps.stdio_line_max_bytes,
        }
    }

    fn store(&self, catalog: Catalog) {
        {
            let mut caps = lock(&self.caps);
            if caps.is_none() {
                *caps = catalog.frank.clone();
            }
        }
        *lock(&self.catalog) = catalog;
    }
}

/// A `tools/call` in flight under its request id. However the call ends, its entries leave the
/// tables. Its token is cancelled only when the call stops without an answer, so the nested
/// requests it started end with it: `call_core` cancels it at a timeout or a cancel, and `Drop`
/// cancels it if the future is dropped before `finished` is set. A call that answered leaves its
/// nested requests running.
struct RunningCall<'a> {
    shared: &'a Shared,
    id: u64,
    frank_call: Option<String>,
    outer: CancellationToken,
    finished: bool,
}

impl<'a> RunningCall<'a> {
    fn start(
        shared: &'a Shared,
        id: u64,
        progress: mpsc::UnboundedSender<Progress>,
        frank_call: Option<String>,
        outer: &CancellationToken,
    ) -> Self {
        if let Some(call) = &frank_call {
            lock(&shared.calls).insert(call.clone(), outer.clone());
        }
        lock(&shared.progress).insert(id, progress);
        Self {
            shared,
            id,
            frank_call,
            outer: outer.clone(),
            finished: false,
        }
    }
}

impl Drop for RunningCall<'_> {
    fn drop(&mut self) {
        if let Some(call) = &self.frank_call {
            lock(&self.shared.calls).remove(call);
        }
        lock(&self.shared.progress).remove(&self.id);
        if !self.finished {
            self.outer.cancel();
        }
    }
}

pub struct McpClient {
    transport: Transport,
    shared: Shared,
    timeout: Option<Duration>,
    /// A call holds the read side for its whole run. The idle stop takes the write side, so a call
    /// that starts while the child is being stopped waits for the stop and then starts it again.
    gate: AsyncRwLock<()>,
    /// When the last call ended. Read by the idle check.
    last_call_end: Mutex<Instant>,
}

/// The read side of `McpClient::gate` for one call. Dropping it records when the call ended.
struct BusyGuard<'a> {
    client: &'a McpClient,
    _read: RwLockReadGuard<'a, ()>,
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        *lock(&self.client.last_call_end) = Instant::now();
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitializeResult {
    protocol_version: String,
    #[serde(default)]
    capabilities: Option<Map<String, Value>>,
    #[serde(default)]
    instructions: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolsPage {
    tools: Vec<ToolEntry>,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolEntry {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    annotations: Option<ToolAnnotations>,
    input_schema: Map<String, Value>,
}

#[derive(Deserialize)]
struct ToolAnnotations {
    #[serde(default)]
    title: Option<String>,
}

/// Where a handshake sends its requests: one stdio connection, or the HTTP client.
trait Wire: Sync {
    fn call(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> impl Future<Output = Result<Value, Failure>> + Send;
    fn notify(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> impl Future<Output = Result<(), Failure>> + Send;
    /// Records the protocol version the server chose. Only HTTP keeps it, for its version header.
    fn protocol_negotiated(&self, _version: &str) {}
}

/// The host's half of the frank capability for a frank row.
fn host_caps(frank: &FrankRow) -> HostCaps {
    HostCaps {
        protocol: PROTOCOL,
        hooks: frank_types::hook::HOOK_TABLE
            .iter()
            .filter(|row| !row.accepts.is_empty())
            .map(|row| row.event)
            .collect(),
        events: vec![
            EventName::AgentStart,
            EventName::AgentEnd,
            EventName::TurnStart,
            EventName::TurnEnd,
            EventName::RetryScheduled,
            EventName::RetryFinished,
            EventName::MessageStart,
            EventName::MessageUpdate,
            EventName::MessageEnd,
            EventName::Call,
            EventName::ToolExecutionStart,
            EventName::ToolExecutionUpdate,
            EventName::ToolExecutionEnd,
        ],
        host_tools: frank.host_tools,
    }
}

impl McpClient {
    /// Connects and lists the tools. `cancel` stops the handshake and the server it started, so
    /// a caller that is shutting down leaves no process behind. A failure carries the server's
    /// stderr tail on the lines after the error, as pi's `connectFailed` does. A frank row's
    /// child is scoped to `root_session_id`; every other row is host-scoped.
    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        name: &str,
        cfg: &McpServerConfig,
        app: &McpConfig,
        children: &ChildrenConfig,
        supervisor: &Arc<SupervisorHandle>,
        cwd: &Path,
        root_session_id: &str,
        agent_dir: &Path,
        caps: &McpSettings,
        cancel: &CancellationToken,
    ) -> Result<McpClient, String> {
        let key = match cfg.frank {
            Some(_) => ChildKey::Ext(Arc::from(name)),
            None => ChildKey::Mcp(Arc::from(name)),
        };
        let auth = super::oauth::token_for(cfg, agent_dir, name, caps);
        Self::connect_keyed(
            key,
            name,
            cfg,
            app,
            children,
            supervisor,
            cwd,
            root_session_id,
            auth,
            caps,
            Vec::new(),
            cancel,
        )
        .await
    }

    /// `connect` with the supervisor key chosen by the caller. Bundled kernels and the TS host
    /// need `ChildKey::Kernel` and `ChildKey::Ext("ts")`, which a row alone cannot name. A
    /// `ChildKey::Mcp` child is host-scoped; every other key is scoped to `root_session_id`.
    /// A stdio child does not inherit the variables `env_remove` names.
    #[allow(clippy::too_many_arguments)]
    pub async fn connect_keyed(
        key: ChildKey,
        name: &str,
        cfg: &McpServerConfig,
        app: &McpConfig,
        children: &ChildrenConfig,
        supervisor: &Arc<SupervisorHandle>,
        cwd: &Path,
        root_session_id: &str,
        auth: Option<Arc<OAuthToken>>,
        caps: &McpSettings,
        env_remove: Vec<OsString>,
        cancel: &CancellationToken,
    ) -> Result<McpClient, String> {
        let timeout = effective_timeout(cfg, app);
        let shown = Arc::new(mask::for_connect(&cfg.transport, app, caps).await);
        match &cfg.transport {
            McpTransport::Stdio { .. } => {
                let spec = stdio_spec(
                    key,
                    name,
                    &cfg.transport,
                    app,
                    caps,
                    children,
                    cwd,
                    root_session_id,
                    env_remove,
                )
                .await?;
                let shared = Shared::new(name, cfg.frank.as_ref().map(host_caps), caps);
                connect_stdio(
                    spec, app, children, supervisor, cancel, timeout, shared, &shown,
                )
                .await
            }
            McpTransport::Http { url, headers } => {
                connect_http(name, url, headers, app, timeout, auth, caps, cancel, &shown)
                    .await
                    .map_err(|failure| failure.message)
            }
        }
    }

    /// The frank capability the extension answered at connect, if this is a frank row.
    pub fn frank_caps(&self) -> Option<ExtCaps> {
        lock(&self.shared.caps).clone()
    }

    /// The error-level `notifications/message` the child sent, last ten, oldest first.
    pub fn diagnostics(&self) -> Vec<(LogLevelName, String)> {
        lock(&self.shared.log).errors.iter().cloned().collect()
    }

    /// Every `notifications/message` text since the last call, drained.
    pub fn take_messages(&self) -> Vec<String> {
        std::mem::take(&mut lock(&self.shared.log).messages)
    }

    /// Sets the notice that fires after a restarted child's handshake succeeds.
    pub fn set_restart_notice(&self, notice: Option<RestartNotice>) {
        *lock(&self.shared.restart) = notice;
    }

    /// Sets where server requests go. Requests that arrived before this call are delivered now.
    pub fn set_request_sink(&self, sink: Option<mpsc::UnboundedSender<ServerRequest>>) {
        let mut guard = lock(&self.shared.sink);
        let state = &mut *guard;
        state.tx = sink;
        if let Some(tx) = &state.tx {
            for request in state.buffered.drain(..) {
                let _ = tx.send(request);
            }
        }
    }

    /// Answers a server request this client received. Only a stdio child can be answered; an
    /// HTTP client has no server requests.
    pub async fn respond(&self, id: Value, answer: Result<Value, RpcError>) {
        lock(&self.shared.inbound).remove(&id.to_string());
        let message = match answer {
            Ok(result) => Message::result(id, result),
            Err(error) => Message::error(id, error.code, error.message),
        };
        if let Transport::Stdio(link) = &self.transport {
            if let Ok(line) = message.line() { link.send_line(line).await; }
        }
    }

    pub fn tools(&self) -> Vec<McpToolDef> {
        lock(&self.shared.catalog).tools.clone()
    }

    pub fn instructions(&self) -> Option<String> {
        lock(&self.shared.catalog).instructions.clone()
    }

    /// Calls a tool. The request id doubles as the progress token, and `notifications/progress`
    /// for it arrive on `progress` until the call ends. Cancelling `cancel` abandons the call and
    /// tells the server, as the request timeout does.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        progress: mpsc::UnboundedSender<Progress>,
        cancel: &CancellationToken,
    ) -> Result<Value, String> {
        let policy = CallPolicy {
            timeout: self.timeout,
            wait_after_cancel: None,
        };
        self.call_tool_with(name, arguments, JsonObject::new(), policy, progress, cancel)
            .await
            .map_err(CallFailure::into_message)
    }

    /// Calls a tool with `meta` as its `_meta`, plus the request id as `progressToken`. Progress
    /// for the call arrives on `progress`: the `notifications/progress` params as they are, and a
    /// frank output line as `Progress::Output`.
    pub async fn call_tool_with(
        &self,
        name: &str,
        arguments: Value,
        mut meta: JsonObject,
        policy: CallPolicy,
        progress: mpsc::UnboundedSender<Progress>,
        cancel: &CancellationToken,
    ) -> Result<Value, CallFailure> {
        let id = self.shared.ids.fetch_add(1, Ordering::Relaxed);
        meta.insert("progressToken".to_string(), json!(id));
        let frank_call = meta
            .get(META_TOOL_CALL_ID)
            .and_then(Value::as_str)
            .map(str::to_owned);
        let outer = CancellationToken::new();
        let mut running = RunningCall::start(&self.shared, id, progress, frank_call, &outer);
        let params = json!({ "name": name, "arguments": arguments, "_meta": meta });
        let result = self
            .call_core(id, "tools/call", params, policy, cancel, Some(&outer))
            .await;
        running.finished = true;
        result
    }

    /// Sends a request under `policy`. `cancel` abandons it as `call_tool_with` does.
    pub async fn request_with(
        &self,
        method: &str,
        params: Value,
        policy: CallPolicy,
        cancel: &CancellationToken,
    ) -> Result<Value, CallFailure> {
        let id = self.shared.ids.fetch_add(1, Ordering::Relaxed);
        self.call_core(id, method, params, policy, cancel, None)
            .await
    }

    /// The token of the running `tools/call` whose `frank/toolCallId` is `tool_call_id`. A nested
    /// request that names it as its parent runs under a child of it, so the call's timeout or cancel
    /// ends the nested request too.
    pub fn outer_token(&self, tool_call_id: &str) -> Option<CancellationToken> {
        lock(&self.shared.calls).get(tool_call_id).cloned()
    }

    /// Ends the client: in-flight requests fail and no call reconnects. A stdio child is left to
    /// the supervisor, which `McpServers::close` stops next. An HTTP session is ended with DELETE.
    pub async fn close(&self) {
        match &self.transport {
            Transport::Stdio(link) => link.shut(),
            Transport::Http(http) => http.close().await,
        }
    }

    /// Ends the client and stops its server now.
    pub async fn stop(&self) {
        match &self.transport {
            Transport::Stdio(link) => {
                link.stop().await;
            }
            Transport::Http(http) => http.close().await,
        }
    }

    /// Stops the child process and leaves the client usable: the next call starts the child
    /// again. A bundled kernel calls it after a timeout or an unanswered cancel.
    pub async fn restart_child(&self) {
        if let Transport::Stdio(link) = &self.transport {
            // Dropped before the stop: the child sees stdin close and exits at once, not after stdinCloseGraceMs.
            let stale = lock(&link.state).take();
            if let Some(conn) = stale {
                conn.retire(SERVER_EXITED);
            }
            stop_child(&link.supervisor, &link.spec.key).await;
        }
    }

    fn new(transport: Transport, shared: Shared, timeout: Option<Duration>) -> Self {
        Self {
            transport,
            shared,
            timeout,
            gate: AsyncRwLock::new(()),
            last_call_end: Mutex::new(Instant::now()),
        }
    }

    /// Whether the server runs as a stdio child, the only kind the idle stop applies to.
    pub fn is_stdio(&self) -> bool {
        matches!(self.transport, Transport::Stdio(_))
    }

    /// One idle check. When no call has ended for `idle`, stops the child, once for each idle
    /// spell (`stopped_at` remembers which call end it stopped after). Returns how long until the
    /// next check is due. The stop waits for calls in flight, and a call that starts meanwhile
    /// waits for the stop.
    pub async fn idle_check(&self, idle: Duration, stopped_at: &mut Option<Instant>) -> Duration {
        let _stop = self.gate.write().await;
        let last = *lock(&self.last_call_end);
        let elapsed = last.elapsed();
        if elapsed < idle {
            return idle - elapsed;
        }
        if *stopped_at != Some(last) {
            self.restart_child().await;
            *stopped_at = Some(last);
        }
        idle
    }

    /// Runs the handshake under `cancel`. A failure closes the session.
    async fn handshake_or_stop(
        self,
        app: &McpConfig,
        cancel: &CancellationToken,
    ) -> Result<McpClient, Failure> {
        let outcome = tokio::select! {
            result = handshake(&self, app, &self.shared.name, self.shared.host_caps.as_ref(), self.shared.max_list_pages) => result,
            () = cancel.cancelled() => Err("interrupted".into()),
        };
        match outcome {
            Ok(catalog) => {
                self.shared.store(catalog);
                Ok(self)
            }
            Err(failure) => {
                self.stop().await;
                Err(failure)
            }
        }
    }

    async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, Failure> {
        let id = self.shared.ids.fetch_add(1, Ordering::Relaxed);
        self.request_with_id(id, method, params).await
    }

    /// `request` under an id the caller chose.
    async fn request_with_id(
        &self,
        id: u64,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, Failure> {
        // The send is inside the timeout too: a server that stops reading stdin
        // would otherwise block the send forever.
        let exchange = self.transport.exchange(id, method, params);
        let outcome = match self.timeout {
            None => exchange.await,
            Some(limit) => match timeout(limit, exchange).await {
                Ok(outcome) => outcome,
                Err(_) => {
                    self.transport.forget(id);
                    // pi does not cancel initialize; the server may not handle it yet.
                    if method != "initialize" {
                        self.cancel_request(id, "Request timed out");
                    }
                    return Err(timed_out(limit));
                }
            },
        };
        self.transport.forget(id);
        outcome
    }

    /// Runs one request under `policy` and `cancel`. The waiter is kept, and forgotten when the
    /// call ends, so a late answer finds no waiter unless the policy asked for a grace period.
    async fn call_core(
        &self,
        id: u64,
        method: &str,
        params: Value,
        policy: CallPolicy,
        cancel: &CancellationToken,
        outer: Option<&CancellationToken>,
    ) -> Result<Value, CallFailure> {
        enum Stop {
            TimedOut(Duration),
            Cancelled,
        }
        let _busy = BusyGuard {
            client: self,
            _read: self.gate.read().await,
        };
        let mut exchange = pin!(self.transport.exchange(id, method, Some(params)));
        let stopped = tokio::select! {
            answer = &mut exchange => {
                self.transport.forget(id);
                return answer.map_err(|failure| CallFailure::Failed(failure.message));
            }
            () = until(policy.timeout) => Stop::TimedOut(policy.timeout.unwrap_or_default()),
            () = cancel.cancelled() => Stop::Cancelled,
        };
        match stopped {
            Stop::TimedOut(limit) => {
                if let Some(outer) = outer {
                    outer.cancel();
                }
                self.transport.forget(id);
                self.cancel_request(id, "Request timed out");
                Err(CallFailure::TimedOut(limit))
            }
            Stop::Cancelled => {
                if let Some(outer) = outer {
                    outer.cancel();
                }
                self.cancel_request(id, "Cancelled");
                let answered = match policy.wait_after_cancel {
                    Some(grace) => timeout(grace, &mut exchange)
                        .await
                        .ok()
                        .and_then(Result::ok),
                    None => None,
                };
                self.transport.forget(id);
                Err(CallFailure::Cancelled { answered })
            }
        }
    }

    /// Best effort. The request has already failed or been abandoned, and a full stdio queue
    /// means the server is not reading stdin anyway.
    fn cancel_request(&self, id: u64, reason: &str) {
        let params = json!({ "requestId": id, "reason": reason });
        match &self.transport {
            Transport::Stdio(link) => link.cancel(id, reason),
            Transport::Http(http) => {
                // Sent in the background, as pi's cancelPending does, so the abort or timeout
                // error does not wait for the server. The request timeout still bounds the POST.
                let http = Arc::clone(http);
                let limit = self.timeout;
                tokio::spawn(async move {
                    let notice = http.notify("notifications/cancelled", Some(params));
                    match limit {
                        Some(limit) => {
                            let _ = timeout(limit, notice).await;
                        }
                        None => {
                            let _ = notice.await;
                        }
                    }
                });
            }
        }
    }

    /// Queues a notification without waiting. Frank rows are stdio, so an HTTP row answers false.
    pub fn try_notify(&self, method: &str, params: Option<Value>) -> bool {
        match &self.transport {
            Transport::Stdio(link) => link.try_notify(method, params),
            Transport::Http(_) => false,
        }
    }
}

/// The spawn spec of a stdio row: its `env` values resolved, `~` expanded, and `cwd` defaulting to
/// the caller's. A `ChildKey::Mcp` child is host-scoped.
#[allow(clippy::too_many_arguments)]
async fn stdio_spec(
    key: ChildKey,
    name: &str,
    transport: &McpTransport,
    app: &McpConfig,
    caps: &McpSettings,
    children: &ChildrenConfig,
    cwd: &Path,
    root_session_id: &str,
    env_remove: Vec<OsString>,
) -> Result<ChildSpec, String> {
    let McpTransport::Stdio {
        command,
        args,
        env,
        cwd: server_cwd,
    } = transport
    else {
        return Err(format!("{name}: not a stdio server"));
    };
    let env = resolve_env(name, env, app, caps).await?;
    let expanded = |value: &str| {
        expand_tilde(value)
            .map(|path| path.to_string_lossy().into_owned())
            .map_err(|error| format!("{name}: {error}"))
    };
    let cwd = match server_cwd {
        Some(dir) => PathBuf::from(expanded(dir)?),
        None => cwd.to_path_buf(),
    };
    let scope = match key {
        ChildKey::Mcp(_) => Scope::Host,
        _ => Scope::Session(root_session_id.to_owned()),
    };
    Ok(ChildSpec {
        key,
        scope,
        argv: std::iter::once(command)
            .chain(args)
            .map(String::as_str)
            .map(expanded)
            .collect::<Result<Vec<_>, _>>()?,
        env,
        env_remove,
        cwd,
        restart: children.restart(),
        stop: children.stop(),
        stderr_tail_chars: children.stderr_tail_chars,
    })
}

/// Completes once `limit` has passed, and never when there is no limit.
async fn until(limit: Option<Duration>) {
    match limit {
        Some(limit) => tokio::time::sleep(limit).await,
        None => pending().await,
    }
}

impl Wire for McpClient {
    async fn call(&self, method: &str, params: Option<Value>) -> Result<Value, Failure> {
        self.request(method, params).await
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), Failure> {
        self.transport.notify(method, params).await
    }

    fn protocol_negotiated(&self, version: &str) {
        if let Transport::Http(http) = &self.transport {
            http.set_protocol_version(version);
        }
    }
}

/// How long a caller waits before it asks the supervisor again, when the supervisor has not reaped
/// an exit yet. The supervisor reaps an exit as soon as the child exits, so this is only a margin
/// for that wake to land; one wait is normally enough.
const REAP_WAIT: Duration = Duration::from_millis(75);

/// Connects over a supervised stdio child. When the child dies during the handshake and the
/// supervisor is restarting it, the handshake runs again on the new generation, after
/// `restartBackoffMs`, at most `restartMax` times.
#[allow(clippy::too_many_arguments)]
async fn connect_stdio(
    spec: ChildSpec,
    app: &McpConfig,
    children: &ChildrenConfig,
    supervisor: &Arc<SupervisorHandle>,
    cancel: &CancellationToken,
    timeout: Option<Duration>,
    shared: Shared,
    shown: &Arc<Shown>,
) -> Result<McpClient, String> {
    let mut attempt: u32 = 0;
    // The handshake failure that started the retries. A claimed-pipes failure must not replace it.
    let mut cause: Option<String> = None;
    loop {
        let link = Arc::new(StdioLink::new(
            spec.clone(),
            Arc::clone(supervisor),
            app.clone(),
            timeout,
            // A child token: shutting this link leaves the caller's token and other servers alone.
            cancel.child_token(),
            shared.clone(),
            children.restart_max,
            Arc::clone(shown),
        ));
        let conn = match link.open().await {
            Ok(conn) => Arc::new(conn),
            Err(failure) if failure.transient && attempt < children.restart_max => {
                tokio::time::sleep(REAP_WAIT).await;
                attempt += 1;
                continue;
            }
            Err(failure) if failure.transient => {
                // Our pipes are still claimed and the budget is spent on that claim. Report the
                // handshake failure that started the retries, with the supervisor's reason and tail.
                tokio::time::sleep(REAP_WAIT).await;
                let message = cause.unwrap_or_else(|| SERVER_EXITED.to_string());
                let reason = match restart_outlook(supervisor, &spec.key).await {
                    Restart::Failed(why) => Some(why),
                    Restart::Pending => Some(STILL_RESTARTING.to_string()),
                    Restart::Gone => None,
                };
                let tail = stop_child(supervisor, &spec.key).await;
                let cap = children.stderr_tail_chars;
                return Err(with_details(
                    shown,
                    &shared.name,
                    message,
                    reason,
                    &tail,
                    cap,
                ));
            }
            Err(failure) => {
                // The supervisor restarts on its own, so it can give up before a retry asks for
                // the pipes. Its answer is the reason, not the kind of failure.
                let Some(message) = cause else {
                    return Err(failure.message);
                };
                let tail = stop_child(supervisor, &spec.key).await;
                let reason = Some(failure.message);
                let cap = children.stderr_tail_chars;
                return Err(with_details(
                    shown,
                    &shared.name,
                    message,
                    reason,
                    &tail,
                    cap,
                ));
            }
        };
        let outcome = tokio::select! {
            result = handshake(conn.as_ref(), app, &shared.name, shared.host_caps.as_ref(), shared.max_list_pages) => result,
            () = cancel.cancelled() => Err("interrupted".into()),
        };
        let failure = match outcome {
            Ok(catalog) => {
                link.adopt(conn, catalog);
                return Ok(McpClient {
                    transport: Transport::Stdio(link),
                    shared,
                    timeout,
                    gate: AsyncRwLock::new(()),
                    last_call_end: Mutex::new(Instant::now()),
                });
            }
            Err(failure) => failure,
        };
        // The server's stdin closes when the last connection goes, so drop it before the child is
        // stopped. Otherwise a server that failed its handshake gets SIGTERM instead of EOF.
        drop(conn);
        cause.get_or_insert_with(|| failure.message.clone());
        let mut reason = None;
        if failure.message == SERVER_EXITED {
            if attempt >= children.restart_max {
                // The supervisor reaps an exit as soon as the child exits, so give it REAP_WAIT
                // before asking why it gave up.
                tokio::time::sleep(REAP_WAIT).await;
            }
            match restart_outlook(supervisor, &spec.key).await {
                Restart::Pending if attempt < children.restart_max => {
                    drop(link);
                    let waited = tokio::select! {
                        () = tokio::time::sleep(Duration::from_millis(children.restart_backoff_ms)) => true,
                        () = cancel.cancelled() => false,
                    };
                    if waited {
                        attempt += 1;
                        continue;
                    }
                    let tail = stop_child(supervisor, &spec.key).await;
                    let message = "interrupted".to_string();
                    let cap = children.stderr_tail_chars;
                    return Err(with_details(shown, &shared.name, message, None, &tail, cap));
                }
                Restart::Pending => reason = Some(STILL_RESTARTING.to_string()),
                Restart::Failed(why) => reason = Some(why),
                Restart::Gone => {}
            }
        }
        let tail = link.stop().await;
        return Err(with_details(
            shown,
            &shared.name,
            failure.message,
            reason,
            &tail,
            children.stderr_tail_chars,
        ));
    }
}

/// Connects over a child the caller already opened, as a reload does. It runs the handshake on
/// `conn` and keeps the link. A failed handshake drops `conn` before the child is stopped, so
/// the server sees EOF rather than SIGTERM.
#[allow(clippy::too_many_arguments)]
pub async fn connect_adopted(
    spec: ChildSpec,
    conn: ChildConn,
    app: &McpConfig,
    children: &ChildrenConfig,
    supervisor: &Arc<SupervisorHandle>,
    cancel: &CancellationToken,
    timeout: Option<Duration>,
    name: &str,
    cfg: &McpServerConfig,
    caps: &McpSettings,
) -> Result<McpClient, String> {
    let shared = Shared::new(name, cfg.frank.as_ref().map(host_caps), caps);
    let key = spec.key.clone();
    let shown = Arc::new(mask::for_connect(&cfg.transport, app, caps).await);
    let link = Arc::new(StdioLink::new(
        spec,
        Arc::clone(supervisor),
        app.clone(),
        timeout,
        cancel.child_token(),
        shared.clone(),
        children.restart_max,
        Arc::clone(&shown),
    ));
    let conn = Arc::new(Connection::start(
        conn,
        &shared,
        timeout,
        Arc::clone(supervisor),
        key,
    ));
    let outcome = tokio::select! {
        result = handshake(conn.as_ref(), app, name, shared.host_caps.as_ref(), shared.max_list_pages) => result,
        () = cancel.cancelled() => Err("interrupted".into()),
    };
    match outcome {
        Ok(catalog) => {
            link.adopt(conn, catalog);
            Ok(McpClient {
                transport: Transport::Stdio(link),
                shared,
                timeout,
                gate: AsyncRwLock::new(()),
                last_call_end: Mutex::new(Instant::now()),
            })
        }
        Err(failure) => {
            drop(conn);
            let tail = link.stop().await;
            let cap = children.stderr_tail_chars;
            Err(with_details(
                &shown,
                name,
                failure.message,
                None,
                &tail,
                cap,
            ))
        }
    }
}

/// What the supervisor says about a child that just failed its handshake.
enum Restart {
    /// The supervisor is restarting the child, or has a new generation up.
    Pending,
    /// The supervisor gave up on the child, for this reason.
    Failed(String),
    /// The child is stopped or unknown, so there is nothing to wait for.
    Gone,
}

async fn restart_outlook(supervisor: &SupervisorHandle, key: &ChildKey) -> Restart {
    let state = supervisor
        .status()
        .await
        .into_iter()
        .find(|status| &status.key == key)
        .map(|status| status.state);
    match state {
        Some(ChildState::Starting | ChildState::Backoff { .. } | ChildState::Ready { .. }) => {
            Restart::Pending
        }
        Some(ChildState::Failed { reason }) => Restart::Failed(reason.to_string()),
        Some(ChildState::Stopped { .. }) | None => Restart::Gone,
    }
}

/// Stops every child under `key` and returns the stderr tail it left, read after it has exited.
async fn stop_child(supervisor: &SupervisorHandle, key: &ChildKey) -> String {
    supervisor.stop(key.clone()).await;
    supervisor
        .status()
        .await
        .into_iter()
        .find(|status| &status.key == key)
        .map(|status| status.stderr_tail.to_string())
        .unwrap_or_default()
}

/// A stdio connect failure as it may be shown: the error, the supervisor's reason and the
/// server's stderr tail, which holds at most `tail_chars` characters.
fn with_details(
    shown: &Shown,
    server: &str,
    message: String,
    reason: Option<String>,
    tail: &str,
    tail_chars: usize,
) -> String {
    let mut message = cleared(shown, server, message);
    if let Some(reason) = reason {
        message = format!("{message}\n{reason}");
    }
    // A full tail may begin inside a line, and the rest of a secret cut there matches nothing.
    let whole_lines = if tail.chars().count() < tail_chars {
        tail
    } else {
        tail.split_once('\n').map_or("", |(_, rest)| rest)
    };
    if !whole_lines.is_empty() {
        message = format!("{message}\n{}", shown.scrub_tail(whole_lines));
    }
    message
}

/// `message` of a failed connect to `server`, without its secrets. Text that only Frank writes
/// stays, so the kind of failure is readable even when everything else has to be hidden.
fn cleared(shown: &Shown, server: &str, message: String) -> String {
    // Frank's words around one number.
    let numbered = |before: &str, after: &str| {
        message
            .strip_prefix(before)
            .and_then(|rest| rest.strip_suffix(after))
            .is_some_and(|number| number.parse::<u128>().is_ok())
    };
    let row = format!("MCP server \"{server}\" ");
    if message == SERVER_EXITED
        || message == "interrupted"
        || message == NO_PROTOCOL_VERSIONS
        || message == format!("extension {server} did not answer the frank capability")
        || ["initialize", "tools/list"].iter().any(|method| {
            message == format!("MCP server accepted request {method} without a response")
        })
        || http::is_status_text(&message, server)
        || numbered("request timed out after ", "ms")
        || numbered("MCP tools/list returned more than ", " pages")
        || numbered(
            &format!("{row}response body exceeds mcp.responseMaxBytes ("),
            " bytes)",
        )
        || numbered(
            &format!("{row}wrote a stdout line over mcp.stdioLineMaxBytes ("),
            " bytes); the server was stopped",
        )
    {
        return message;
    }
    // Frank's words that name the kind of failure, before text someone else wrote.
    let invalid_caps = invalid_frank_caps(server);
    let other_protocol = format!("extension {server} speaks frank protocol ");
    let kinds = [
        http::REQUEST_FAILED,
        "Unsupported MCP response content type: ",
        "MCP server reply is malformed: ",
        "MCP response stream failed: ",
        "MCP server OAuth: ",
        UNSUPPORTED_VERSION,
        INVALID_INITIALIZE,
        INVALID_TOOLS_LIST,
        REPEATED_CURSOR,
        &invalid_caps,
        &other_protocol,
    ];
    for kind in kinds {
        if let Some(rest) = message.strip_prefix(kind) {
            return format!("{kind}{}", shown.scrub(rest));
        }
    }
    // What is left is the message of a JSON-RPC error.
    let text = shown.scrub(&message);
    if shown.hides_all() {
        format!("MCP server answered with an error: {text}")
    } else {
        text
    }
}

/// Connects over streamable HTTP. A transient failure (408, 429 or 5xx) connects again after the
/// next `httpRetryDelaysMs` delay, so the default makes three attempts. Each attempt resolves the
/// header values again, and a failed attempt closes its session before the next.
#[allow(clippy::too_many_arguments)]
async fn connect_http(
    name: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    app: &McpConfig,
    timeout: Option<Duration>,
    auth: Option<Arc<OAuthToken>>,
    caps: &McpSettings,
    cancel: &CancellationToken,
    shown: &Shown,
) -> Result<McpClient, Failure> {
    let mut delays = app.http_retry_delays_ms.iter();
    loop {
        let http = HttpTransport::new(name, url, headers, app, auth.clone(), caps).await?;
        let client = McpClient::new(
            Transport::Http(Arc::new(http)),
            Shared::new(name, None, caps),
            timeout,
        );
        let outcome = client.handshake_or_stop(app, cancel).await;
        match outcome.map_err(|mut failure| {
            failure.message = cleared(shown, name, failure.message);
            failure
        }) {
            Err(failure) if failure.transient => {
                let Some(delay) = delays.next() else {
                    return Err(failure);
                };
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(*delay)) => {}
                    () = cancel.cancelled() => return Err("interrupted".into()),
                }
            }
            outcome => return outcome,
        }
    }
}

/// The per-request timeout of a row: its own `timeout_secs` when set, else the app's
/// `request_timeout_secs`. A row's `Some(0.0)` and a zero app value both disable the timeout.
pub fn effective_timeout(cfg: &McpServerConfig, app: &McpConfig) -> Option<Duration> {
    match cfg.timeout_secs {
        Some(secs) if secs > 0.0 => Some(Duration::from_secs_f64(secs)),
        Some(_) => None,
        None => {
            (app.request_timeout_secs > 0).then(|| Duration::from_secs(app.request_timeout_secs))
        }
    }
}

/// How a client reaches its server: a supervised stdio child, or streamable HTTP.
enum Transport {
    Stdio(Arc<StdioLink>),
    Http(Arc<HttpTransport>),
}

impl Transport {
    async fn exchange(
        &self,
        id: u64,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, Failure> {
        match self {
            Self::Stdio(link) => link.exchange(id, method, params).await,
            Self::Http(http) => match http.request(id, method, params).await? {
                Ok(result) => Ok(result),
                Err(message) => Err(message.into()),
            },
        }
    }

    /// Forgets a request that is no longer in flight, so a late answer finds no waiter.
    fn forget(&self, id: u64) {
        if let Self::Stdio(link) = self {
            link.forget(id);
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), Failure> {
        match self {
            Self::Stdio(link) => link.notify(method, params).await,
            Self::Http(http) => http.notify(method, params).await.map_err(Failure::from),
        }
    }
}

/// One connection to a stdio child: a reader task that answers waiters from the child's stdout,
/// and a writer task that is the only writer to its stdin. The supervisor owns the child; a
/// connection is one generation's pipes. When the generation dies, the connection is retired and
/// the next call opens a new one.
struct Connection {
    pending: Waiters,
    closed: Arc<AtomicBool>,
    writer: mpsc::Sender<String>,
    reader: JoinHandle<()>,
    ids: Arc<AtomicU64>,
    timeout: Option<Duration>,
}

/// A request that never reached the server, so the caller may send it again.
struct Refused(String);

impl Connection {
    fn start(
        child: ChildConn,
        shared: &Shared,
        timeout: Option<Duration>,
        supervisor: Arc<SupervisorHandle>,
        key: ChildKey,
    ) -> Self {
        let pending: Waiters = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let writer = spawn_writer(child.stdin, shared.write_queue_depth);
        let reader = tokio::spawn(read_loop(
            child.stdout,
            Arc::clone(&pending),
            shared.clone(),
            Arc::clone(&closed),
            writer.clone(),
            supervisor,
            key,
        ));
        Self {
            pending,
            closed,
            writer,
            reader,
            ids: Arc::clone(&shared.ids),
            timeout,
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Registers a waiter for `id` and queues `line`. A connection that is already closed refuses
    /// the request before it is queued.
    async fn send(&self, id: u64, line: String) -> Result<Answer, Refused> {
        let (answer_tx, answer_rx) = oneshot::channel();
        {
            let mut waiters = lock(&self.pending);
            if self.is_closed() {
                return Err(Refused(line));
            }
            waiters.insert(id, answer_tx);
        }
        if let Err(error) = self.writer.send(line).await {
            lock(&self.pending).remove(&id);
            return Err(Refused(error.0));
        }
        Ok(answer_rx
            .await
            .unwrap_or_else(|_| Err(SERVER_EXITED.to_string())))
    }

    /// Fails every waiter with `reason` and closes the connection. The reader is aborted, so a
    /// dead child's pipes are not read any further.
    fn retire(&self, reason: &str) {
        self.reader.abort();
        fail_pending(&self.pending, &self.closed, reason);
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Wire for Connection {
    async fn call(&self, method: &str, params: Option<Value>) -> Result<Value, Failure> {
        let id = self.ids.fetch_add(1, Ordering::Relaxed);
        let line = Message::request(id, method, params).line().map_err(|e| Failure::from(e.to_string()))?;
        let exchange = async {
            match self.send(id, line).await {
                Ok(answer) => answer.map_err(Failure::from),
                Err(_) => Err(Failure::from(SERVER_EXITED)),
            }
        };
        let outcome = match self.timeout {
            None => exchange.await,
            Some(limit) => match timeout(limit, exchange).await {
                Ok(outcome) => outcome,
                Err(_) => {
                    // pi does not cancel initialize; the server may not handle it yet.
                    if method != "initialize" {
                        cancel_on_wire(&self.writer, id, "Request timed out");
                    }
                    Err(timed_out(limit))
                }
            },
        };
        lock(&self.pending).remove(&id);
        outcome
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), Failure> {
        let line = Message::notification(method, params).line().map_err(|e| Failure::from(e.to_string()))?;
        self.writer
            .send(line)
            .await
            .map_err(|_| Failure::from(SERVER_EXITED))
    }
}

/// The stdio transport for one supervised child. The link holds the active connection, if any,
/// and reconnects through the supervisor when that connection dies.
struct StdioLink {
    spec: ChildSpec,
    supervisor: Arc<SupervisorHandle>,
    app: McpConfig,
    timeout: Option<Duration>,
    cancel: CancellationToken,
    shared: Shared,
    /// The active connection. Never held across an await.
    state: Mutex<Option<Arc<Connection>>>,
    /// Serializes reconnects, so calls that find the connection dead share one restart. Held
    /// across awaits, so it is the async mutex.
    reconnect: AsyncMutex<()>,
    /// How many times a claimed child is asked again before a call fails. Set from `restartMax`.
    restart_max: u32,
    /// What the text of a failed reconnect is cleared with. `spec` keeps the first connect's
    /// arguments and environment, so its rule holds for every restart.
    shown: Arc<Shown>,
}

impl StdioLink {
    #[allow(clippy::too_many_arguments)]
    fn new(
        spec: ChildSpec,
        supervisor: Arc<SupervisorHandle>,
        app: McpConfig,
        timeout: Option<Duration>,
        cancel: CancellationToken,
        shared: Shared,
        restart_max: u32,
        shown: Arc<Shown>,
    ) -> Self {
        Self {
            spec,
            supervisor,
            app,
            timeout,
            cancel,
            shared,
            state: Mutex::new(None),
            reconnect: AsyncMutex::new(()),
            restart_max,
            shown,
        }
    }

    fn current(&self) -> Option<Arc<Connection>> {
        lock(&self.state)
            .as_ref()
            .filter(|conn| !conn.is_closed())
            .cloned()
    }

    /// Asks the supervisor for the child's current pipes and wraps them in a connection.
    async fn open(&self) -> Result<Connection, Failure> {
        let child = self
            .supervisor
            .ensure(self.spec.clone())
            .await
            .map_err(|error| Failure {
                transient: error.claimed,
                message: error.message,
            })?;
        Ok(Connection::start(
            child,
            &self.shared,
            self.timeout,
            Arc::clone(&self.supervisor),
            self.spec.key.clone(),
        ))
    }

    /// Opens the child's pipes. A child whose pipes an earlier connection still claims answers at
    /// once, so this waits and asks again, at most `restart_max` times. Nothing has been sent yet.
    async fn open_unclaimed(&self) -> Result<Connection, Failure> {
        let mut retries = self.restart_max;
        loop {
            match self.open().await {
                Err(failure) if failure.transient && retries > 0 => {
                    retries -= 1;
                    tokio::time::sleep(REAP_WAIT).await;
                }
                outcome => return outcome,
            }
        }
    }

    /// Makes `conn` the active connection and stores the catalog its handshake returned.
    fn adopt(&self, conn: Arc<Connection>, catalog: Catalog) {
        self.shared.store(catalog);
        *lock(&self.state) = Some(conn);
    }

    /// The active connection, connecting first if there is none or the last one died. A failed
    /// handshake carries the server's stderr tail, as a failed connect does. A link that was shut
    /// never reconnects. A reconnect that answers a different frank capability stops the child.
    async fn live(&self) -> Result<Arc<Connection>, Failure> {
        if let Some(conn) = self.current() {
            return Ok(conn);
        }
        let _gate = self.reconnect.lock().await;
        if let Some(conn) = self.current() {
            return Ok(conn);
        }
        if self.cancel.is_cancelled() {
            return Err(CLIENT_CLOSED.into());
        }
        let conn = Arc::new(self.open_unclaimed().await?);
        let catalog = match handshake(
            conn.as_ref(),
            &self.app,
            &self.shared.name,
            self.shared.host_caps.as_ref(),
            self.shared.max_list_pages,
        )
        .await
        {
            Ok(catalog) => catalog,
            Err(mut failure) => {
                conn.retire(CLIENT_CLOSED);
                // A frank row pins the capability its first connection answered, so a failed restart ends
                // it. A plain row has nothing to pin: its next call starts a fresh child.
                if self.shared.host_caps.is_some() {
                    self.shut();
                }
                let tail = stop_child(&self.supervisor, &self.spec.key).await;
                failure.message = with_details(
                    &self.shown,
                    &self.shared.name,
                    failure.message,
                    None,
                    &tail,
                    self.spec.stderr_tail_chars,
                );
                return Err(failure);
            }
        };
        if self.cancel.is_cancelled() {
            conn.retire(CLIENT_CLOSED);
            return Err(CLIENT_CLOSED.into());
        }
        let changed = match (lock(&self.shared.caps).as_ref(), catalog.frank.as_ref()) {
            (Some(first), Some(now)) => !same_caps(first, now),
            _ => false,
        };
        if changed {
            conn.retire(CLIENT_CLOSED);
            self.shut();
            let _ = stop_child(&self.supervisor, &self.spec.key).await;
            return Err(format!(
                "extension {} answered a different frank capability on restart",
                self.shared.name
            )
            .into());
        }
        self.adopt(Arc::clone(&conn), catalog);
        let notice = lock(&self.shared.restart).clone();
        if let Some(notice) = notice {
            notice();
        }
        Ok(conn)
    }

    async fn exchange(
        &self,
        id: u64,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, Failure> {
        let mut line = Message::request(id, method, params).line().map_err(|e| Failure::from(e.to_string()))?;
        // A request refused before it reached the server may go out once more on a fresh
        // connection. A request that was sent is never sent again.
        for _ in 0..2 {
            let conn = self.live().await?;
            match conn.send(id, line).await {
                Ok(answer) => return answer.map_err(Failure::from),
                Err(Refused(unsent)) => {
                    line = unsent;
                    conn.retire(SERVER_EXITED);
                }
            }
        }
        Err(SERVER_EXITED.into())
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), Failure> {
        let conn = self.live().await?;
        conn.notify(method, params).await
    }

    fn try_notify(&self, method: &str, params: Option<Value>) -> bool {
        let Ok(line) = Message::notification(method, params).line() else { return false };
        self.current()
            .is_some_and(|conn| conn.writer.try_send(line).is_ok())
    }

    /// Writes one already-encoded line on the active connection, if there is one.
    async fn send_line(&self, line: String) {
        if let Some(conn) = self.current() {
            let _ = conn.writer.send(line).await;
        }
    }

    /// Forgets a request that is no longer in flight, so a late answer finds no waiter.
    fn forget(&self, id: u64) {
        if let Some(conn) = self.current() {
            lock(&conn.pending).remove(&id);
        }
    }

    fn cancel(&self, id: u64, reason: &str) {
        if let Some(conn) = self.current() {
            cancel_on_wire(&conn.writer, id, reason);
        }
    }

    /// Marks the link closed: in-flight requests fail, and no call reconnects after this.
    fn shut(&self) {
        self.cancel.cancel();
        let conn = lock(&self.state).take();
        if let Some(conn) = conn {
            conn.retire(CLIENT_CLOSED);
        }
    }

    /// Shuts the link, stops the child, and returns the stderr tail the child left.
    async fn stop(&self) -> String {
        self.shut();
        stop_child(&self.supervisor, &self.spec.key).await
    }
}

/// Best effort. The request has already failed or been abandoned, and a full stdio queue means
/// the server is not reading stdin anyway.
fn cancel_on_wire(writer: &mpsc::Sender<String>, id: u64, reason: &str) {
    let params = json!({ "requestId": id, "reason": reason });
    if let Ok(line) = Message::notification("notifications/cancelled", Some(params)).line() { let _ = writer.try_send(line); }
}

/// Two frank capabilities agree when their hooks, events, command names and roots are equal as
/// sets, so a restart that lists the same things in another order is not a change.
fn same_caps(first: &ExtCaps, now: &ExtCaps) -> bool {
    fn same<T: PartialEq>(a: &[T], b: &[T]) -> bool {
        a.len() == b.len() && a.iter().all(|item| b.contains(item))
    }
    fn same_commands(a: &[CommandSpec], b: &[CommandSpec]) -> bool {
        a.len() == b.len()
            && a.iter()
                .all(|spec| b.iter().any(|other| other.name == spec.name))
    }

    fn same_set(a: &[String], b: &[String]) -> bool {
        a.iter().collect::<HashSet<_>>() == b.iter().collect::<HashSet<_>>()
    }
    first.protocol == now.protocol
        && same(&first.hooks, &now.hooks)
        && same(&first.events, &now.events)
        && same_commands(&first.commands, &now.commands)
        && same(&first.tabs, &now.tabs)
        && same_set(&first.roots.skills, &now.roots.skills)
        && same_set(&first.roots.seats, &now.roots.seats)
        && same_set(&first.roots.themes, &now.roots.themes)
}

/// Reads the extension's `experimental.frank` answer: first the protocol number alone, then the
/// strict shape.
fn answered_frank_caps(
    row: &str,
    capabilities: Option<&Map<String, Value>>,
) -> Result<ExtCaps, Failure> {
    #[derive(Deserialize)]
    struct Probe {
        protocol: u32,
    }
    let frank = capabilities
        .and_then(|caps| caps.get("experimental"))
        .and_then(|experimental| experimental.get(CAPABILITY))
        .ok_or_else(|| format!("extension {row} did not answer the frank capability"))?;
    let invalid =
        |error: serde_json::Error| Failure::from(format!("{}{error}", invalid_frank_caps(row)));
    let probe = Probe::deserialize(frank).map_err(invalid)?;
    if probe.protocol != PROTOCOL {
        return Err(format!(
            "extension {row} speaks frank protocol {}; this Frank speaks {PROTOCOL}",
            probe.protocol
        )
        .into());
    }
    ExtCaps::deserialize(frank).map_err(invalid)
}

fn invalid_frank_caps(row: &str) -> String {
    format!("extension {row} answered an invalid frank capability: ")
}

/// Runs the MCP handshake: initialize, the initialized notification, and tool listing when the
/// server offers tools. A frank row sends its host capability and must answer its own.
async fn handshake<W: Wire>(
    wire: &W,
    app: &McpConfig,
    row: &str,
    host_caps: Option<&HostCaps>,
    max_list_pages: usize,
) -> Result<Catalog, Failure> {
    let offered = app
        .protocol_versions
        .first()
        .ok_or(NO_PROTOCOL_VERSIONS)?;
    let capabilities = match host_caps {
        Some(caps) => json!({ "experimental": { (CAPABILITY): caps } }),
        None => json!({}),
    };
    let result = wire
        .call(
            "initialize",
            Some(json!({
                "protocolVersion": offered,
                "capabilities": capabilities,
                "clientInfo": {
                    "name": app.client_name,
                    "version": env!("CARGO_PKG_VERSION"),
                },
            })),
        )
        .await?;
    let initialized: InitializeResult =
        serde_json::from_value(result).map_err(|error| format!("{INVALID_INITIALIZE}{error}"))?;
    if !app
        .protocol_versions
        .contains(&initialized.protocol_version)
    {
        return Err(format!("{UNSUPPORTED_VERSION}{}", initialized.protocol_version).into());
    }
    let frank = match host_caps {
        Some(_) => Some(answered_frank_caps(row, initialized.capabilities.as_ref())?),
        None => None,
    };
    wire.protocol_negotiated(&initialized.protocol_version);
    wire.notify("notifications/initialized", None).await?;
    // Servers without the tools capability do not answer tools/list, as pi skips it.
    let has_tools = initialized
        .capabilities
        .is_some_and(|capabilities| capabilities.contains_key("tools"));
    let tools = if has_tools {
        list_tools(wire, max_list_pages).await?
    } else {
        Vec::new()
    };
    Ok(Catalog {
        tools,
        instructions: initialized.instructions,
        frank,
    })
}

async fn list_tools<W: Wire>(wire: &W, max_pages: usize) -> Result<Vec<McpToolDef>, Failure> {
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();
    for _ in 0..max_pages {
        let params = cursor.as_ref().map(|next| json!({ "cursor": next }));
        let result = wire.call("tools/list", params).await?;
        let page: ToolsPage = serde_json::from_value(result)
            .map_err(|error| format!("{INVALID_TOOLS_LIST}{error}"))?;
        tools.extend(page.tools.into_iter().map(|tool| {
            McpToolDef {
                name: tool.name,
                description: tool.description,
                title: tool
                    .title
                    .or_else(|| tool.annotations.and_then(|annotations| annotations.title)),
                input_schema: Value::Object(tool.input_schema),
            }
        }));
        match page.next_cursor {
            Some(next) if !next.is_empty() => {
                if !seen_cursors.insert(next.clone()) {
                    return Err(format!("{REPEATED_CURSOR}{next}").into());
                }
                cursor = Some(next);
            }
            _ => return Ok(tools),
        }
    }
    Err(format!("MCP tools/list returned more than {max_pages} pages").into())
}

fn spawn_writer(mut stdin: ChildStdin, depth: usize) -> mpsc::Sender<String> {
    // mpsc::channel panics on a zero bound, so a configured 0 runs as 1.
    let (tx, mut rx) = mpsc::channel::<String>(depth.max(1));
    tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            if stdin.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    tx
}

/// How one stdout line ended.
enum LineEnd {
    /// A whole line, or the last bytes before EOF, is in the buffer.
    Line,
    /// EOF or an I/O error with nothing buffered.
    Closed,
    /// The line would pass the cap. Nothing past the cap was copied.
    TooLong,
}

/// Reads one line into `line`, checking the cap before each chunk is copied, so the buffer never
/// grows past `max` bytes. A partial line at EOF is returned as a line, as `read_until` did.
async fn read_capped_line(
    reader: &mut BufReader<ChildStdout>,
    line: &mut Vec<u8>,
    max: usize,
) -> LineEnd {
    loop {
        let Ok(available) = reader.fill_buf().await else {
            return LineEnd::Closed;
        };
        if available.is_empty() {
            return if line.is_empty() {
                LineEnd::Closed
            } else {
                LineEnd::Line
            };
        }
        let (used, ends_line) = match available.iter().position(|&byte| byte == b'\n') {
            Some(at) => (at + 1, true),
            None => (available.len(), false),
        };
        if line.len() + used > max {
            return LineEnd::TooLong;
        }
        line.extend_from_slice(&available[..used]);
        reader.consume(used);
        if ends_line {
            return LineEnd::Line;
        }
    }
}

/// Size of the stdout read buffer. A line buffer that grew past it for one long line is cut back to
/// it before the next line, so a near-cap line does not keep its allocation for the link's life.
const STDOUT_READ_BUF_BYTES: usize = 8 * 1024;

async fn read_loop(
    stdout: ChildStdout,
    pending: Waiters,
    shared: Shared,
    closed: Arc<AtomicBool>,
    writer: mpsc::Sender<String>,
    supervisor: Arc<SupervisorHandle>,
    key: ChildKey,
) {
    let mut reader = BufReader::with_capacity(STDOUT_READ_BUF_BYTES, stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        line.shrink_to(STDOUT_READ_BUF_BYTES);
        match read_capped_line(&mut reader, &mut line, shared.stdio_line_max_bytes).await {
            LineEnd::Closed => break,
            LineEnd::TooLong => {
                let reason = format!(
                    "MCP server \"{}\" wrote a stdout line over mcp.stdioLineMaxBytes ({} bytes); the server was stopped",
                    shared.name, shared.stdio_line_max_bytes
                );
                fail_pending(&pending, &closed, &reason);
                supervisor.stop(key).await;
                return;
            }
            LineEnd::Line => {}
        }
        // Blank lines and output that is not JSON-RPC are skipped.
        if let Ok(message) = serde_json::from_slice::<Message>(line.trim_ascii()) {
            dispatch(message, &pending, &shared, &writer).await;
        }
    }
    fail_pending(&pending, &closed, SERVER_EXITED);
}

async fn dispatch(
    message: Message,
    pending: &Waiters,
    shared: &Shared,
    writer: &mpsc::Sender<String>,
) {
    match (message.method, message.id) {
        // A request from the server. Ping is answered here. A plain row has no frank capability,
        // so every other request is refused. A frank row's requests go to the request sink, and
        // the reader never waits for its answer.
        (Some(method), Some(id)) => {
            if method == "ping" {
                if let Ok(line) = Message::result(id, json!({})).line() { let _ = writer.send(line).await; }
                return;
            }
            if shared.host_caps.is_none() {
                let error = format!("Method not found: {method}");
                if let Ok(line) = Message::error(id, METHOD_NOT_FOUND, error).line() { let _ = writer.send(line).await; }
                return;
            }
            if let Some(session) = message
                .params
                .as_ref()
                .and_then(|params| params.get("sessionId"))
                .and_then(Value::as_str)
            {
                lock(&shared.inbound).insert(id.to_string(), session.to_owned());
            }
            route_request(
                shared,
                ServerRequest {
                    ext: Arc::clone(&shared.name),
                    id,
                    method,
                    params: message.params,
                },
            );
        }
        (None, Some(id)) => {
            let Some(id) = id.as_u64() else { return };
            let Some(waiter) = lock(pending).remove(&id) else {
                return;
            };
            let answer = match message.error {
                Some(error) => Err(error.message),
                None => Ok(message.result.unwrap_or(Value::Null)),
            };
            let _ = waiter.send(answer);
        }
        (Some(method), None) if method == "notifications/progress" => {
            let Some(params) = message.params else { return };
            let Some(token) = params.get("progressToken").and_then(Value::as_u64) else {
                return;
            };
            if let Some(route) = lock(&shared.progress).get(&token) {
                let _ = route.send(Progress::Mcp(params));
            }
        }
        (Some(method), None) if method == OUTPUT && shared.host_caps.is_some() => {
            let Some(params) = message.params else { return };
            let output = match serde_json::from_value::<ToolOutput>(params) {
                Ok(output) => output,
                Err(error) => {
                    log_diagnostic(
                        shared,
                        LogLevelName::Error,
                        format!("frank/output is invalid: {error}"),
                    );
                    return;
                }
            };
            if let Some(route) = lock(&shared.progress).get(&output.call_id) {
                let _ = route.send(Progress::Output(output));
            } else {
                log_diagnostic(
                    shared,
                    LogLevelName::Warning,
                    format!(
                        "frank/output for call {} dropped: no such call is running",
                        output.call_id
                    ),
                );
            }
        }
        (Some(method), None)
            if method == "notifications/cancelled" && shared.host_caps.is_some() =>
        {
            let Some(id) = message
                .params
                .as_ref()
                .and_then(|params| params.get("requestId"))
                .cloned()
            else {
                return;
            };
            let Some(session) = lock(&shared.inbound).remove(&id.to_string()) else {
                return;
            };
            route_request(
                shared,
                ServerRequest {
                    ext: Arc::clone(&shared.name),
                    id,
                    method,
                    params: Some(json!({ "sessionId": session })),
                },
            );
        }
        (Some(method), None) if method == "notifications/message" => {
            record_message(shared, message.params);
        }
        _ => {}
    }
}

/// Hands a server request to the sink, or keeps it until a sink is set. A sink whose receiver is
/// gone drops the request, and the drop is recorded as an error.
fn route_request(shared: &Shared, request: ServerRequest) {
    let mut guard = lock(&shared.sink);
    let state = &mut *guard;
    match &state.tx {
        Some(tx) => {
            if let Err(error) = tx.send(request) {
                let text = format!("request {} dropped: no session is attached", error.0.method);
                log_diagnostic(shared, LogLevelName::Error, text);
            }
        }
        None => state.buffered.push(request),
    }
}

/// Records a diagnostic line. The ring keeps the last `diagnosticLines` lines.
fn log_diagnostic(shared: &Shared, level: LogLevelName, text: String) {
    let mut log = lock(&shared.log);
    log.errors.push_back((level, text));
    while log.errors.len() > shared.diagnostic_lines {
        log.errors.pop_front();
    }
}

/// Records a `notifications/message`. Every message is kept for `take_messages`; error-level ones
/// also go to the diagnostics ring.
fn record_message(shared: &Shared, params: Option<Value>) {
    let Some(params) = params else { return };
    let level = match params.get("level").and_then(Value::as_str) {
        Some("debug") => LogLevelName::Debug,
        Some("warning") => LogLevelName::Warning,
        Some("error" | "critical" | "alert" | "emergency") => LogLevelName::Error,
        _ => LogLevelName::Info,
    };
    let data = match params.get("data") {
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    let text = match params.get("logger").and_then(Value::as_str) {
        Some(logger) => format!("{logger}: {data}"),
        None => data,
    };
    if level == LogLevelName::Error {
        log_diagnostic(shared, level, text.clone());
    }
    let mut log = lock(&shared.log);
    log.messages.push(text);
    while log.messages.len() > shared.message_limit {
        log.messages.remove(0);
    }
}

/// Holds the pending lock while setting `closed`, so a request either sees the
/// closed flag or is answered by this drain.
fn fail_pending(pending: &Waiters, closed: &AtomicBool, reason: &str) {
    let mut waiters = lock(pending);
    closed.store(true, Ordering::SeqCst);
    for (_, waiter) in waiters.drain() {
        let _ = waiter.send(Err(reason.to_string()));
    }
}
