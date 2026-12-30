//! `frank proxy` serves an OpenAI-compatible listener on a loopback socket.
//! Each completion borrows one route. A conversation returns to the route that served it last, so
//! it keeps its account and its prompt cache. A refused call is sent again on the route's next
//! account of the same model, while no reply byte has reached the client.

mod openai;

use frank_settings::proxy::ProxySettings;
use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use frank_ai::accounts::{AccountRow, AccountsFile, CooldownPolicy, Route};
use frank_ai::cache::CacheOptions;
use frank_ai::catalog::{self, ModelRow};
use frank_ai::provider::Endpoint;
use frank_ai::retry::ProviderError;
use frank_ai::stream::{StreamOptions, ThinkingBudgets};
use frank_archive::accounts;
use frank_settings::Settings;
use frank_types::{
    AssistantMessage, AssistantMessageEvent, FailureCode, Ledger, Purpose, StopReason,
    ThinkingLevel,
};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

const TEXT: &str = "text/plain; charset=utf-8";
const JSON: &str = "application/json; charset=utf-8";
const SSE_HEAD: &[u8] = b"\
HTTP/1.1 200 OK\r\n\
Content-Type: text/event-stream\r\n\
Cache-Control: no-cache\r\n\
Connection: close\r\n\
\r\n";
const BAD_GATEWAY: &str = "502 Bad Gateway";
const INVALID: &str = "invalid_request_error";
const SERVER: &str = "server_error";
const NEEDS_LENGTH: &str = "the proxy reads a Content-Length body only";
/// The newest dispatched calls `GET /_frank/proxy/rows` lists. A hard ceiling.
const ROW_CAP: usize = 200;
/// The file in the agent dir that tells a reader where the rows listener is.
const ROWS_ENDPOINT: &str = "proxy-rows.endpoint";

pub struct ProxySetup<'a> {
    pub agent_dir: &'a Path,
    pub settings: &'a Settings,
    pub auth_dir: Option<&'a str>,
    pub cooldown: CooldownPolicy,
    pub disabled_providers: &'a [String],
}

/// Serves until the process dies. Prints the bound address once the loopback socket is open.
pub fn run(setup: &ProxySetup<'_>, print_warnings: &dyn Fn(&[String])) -> anyhow::Result<()> {
    let settings = setup.settings;
    if settings.get::<ProxySettings>().max_in_flight == 0 {
        bail!("proxy.maxInFlight is 0; the proxy needs at least one route");
    }
    if settings.get::<ProxySettings>().head_limit == 0 {
        bail!("proxy.headLimit is 0; the proxy needs a request head size above 0");
    }
    if settings.get::<ProxySettings>().body_limit == 0 {
        bail!("proxy.bodyLimit is 0; the proxy needs a request body size above 0");
    }
    if settings.get::<ProxySettings>().accept_pause_ms == 0 {
        bail!("proxy.acceptPauseMs is 0; the accept loop needs a pause above 0");
    }
    let auth_dir = accounts::auth_dir(setup.auth_dir);
    let loaded = accounts::load(setup.agent_dir, auth_dir)?;
    print_warnings(&loaded.warnings);
    let upstream = resolve_upstream(
        &settings.get::<ProxySettings>().upstream,
        &loaded.file,
        setup.agent_dir,
    )?;
    let cooldown = setup.cooldown;
    let mut routes = Vec::with_capacity(settings.get::<ProxySettings>().max_in_flight);
    for _ in 0..settings.get::<ProxySettings>().max_in_flight {
        routes.push(build_route(
            &upstream,
            &loaded.file,
            setup.agent_dir,
            cooldown,
            setup.disabled_providers,
        )?);
    }
    let model_ids = if settings.get::<ProxySettings>().models.is_empty() {
        upstream.ids()
    } else {
        settings.get::<ProxySettings>().models.clone()
    };
    let plan = Arc::new(Plan {
        model_ids,
        options: stream_options(settings),
        level: settings.default_thinking_level,
        read_timeout: Duration::from_secs(settings.get::<ProxySettings>().read_timeout_secs),
        write_timeout: Duration::from_secs(settings.get::<ProxySettings>().write_timeout_secs),
        head_limit: settings.get::<ProxySettings>().head_limit,
        body_limit: settings.get::<ProxySettings>().body_limit,
        accept_pause: Duration::from_millis(settings.get::<ProxySettings>().accept_pause_ms),
        instance: instance_token(),
    });
    let slots = Arc::new(Slots::from_routes(routes));
    let listener = bind(&settings.get::<ProxySettings>().listen)?;
    let addr = listener
        .local_addr()
        .context("proxy.listen has no local address")?;
    if let Err(error) = write_rows_endpoint(setup.agent_dir, addr, &plan.instance) {
        eprintln!("frank proxy: cannot write {ROWS_ENDPOINT}: {error}");
    }
    println!("frank proxy: listening on {addr}");
    serve(listener, plan, slots)
}

fn resolve_upstream(name: &str, file: &AccountsFile, agent_dir: &Path) -> Result<Upstream> {
    if name.is_empty() {
        bail!(
            "proxy.upstream is not set; set it to a catalog row or an accounts.toml chain in settings.toml"
        );
    }
    let chain = file.chains.contains_key(name);
    match (chain, catalog::find(name, agent_dir)) {
        (true, Ok(_)) => {
            bail!("proxy.upstream {name:?} names both an accounts.toml chain and a catalog row")
        }
        (true, Err(_)) => Ok(Upstream::Chain(name.to_owned())),
        (false, Ok(row)) => Ok(Upstream::Row(Box::new(row))),
        (false, Err(error)) => Err(error.context("proxy.upstream")),
    }
}

fn build_route(
    upstream: &Upstream,
    file: &AccountsFile,
    agent_dir: &Path,
    cooldown: CooldownPolicy,
    disabled: &[String],
) -> Result<Route> {
    match upstream {
        Upstream::Chain(name) => {
            accounts::route_for_chain(name, file, agent_dir, None, cooldown, disabled)
        }
        Upstream::Row(row) => {
            accounts::route_for_row(row, file, agent_dir, None, cooldown, disabled)
        }
    }
    .context("proxy.upstream")
}

enum Upstream {
    Chain(String),
    Row(Box<ModelRow>),
}

impl Upstream {
    fn ids(&self) -> Vec<String> {
        match self {
            Upstream::Chain(name) => vec![name.clone()],
            Upstream::Row(row) => vec![row.model.id.clone()],
        }
    }
}

struct Plan {
    model_ids: Vec<String>,
    options: StreamOptions,
    level: ThinkingLevel,
    /// One socket read or write. These do not cap the upstream call.
    read_timeout: Duration,
    write_timeout: Duration,
    head_limit: usize,
    body_limit: u64,
    accept_pause: Duration,
    /// Echoed back in `X-Frank-Proxy-Instance` by a reader of `GET /_frank/proxy/rows`.
    instance: String,
}

/// The same mapping as the runtime's `stream_options`, which is private to its crate.
fn stream_options(settings: &Settings) -> StreamOptions {
    StreamOptions {
        json_object: false,
        fast_mode: false,
        cache: CacheOptions {
            retention: settings.cache_retention,
            message_window: settings.cache_message_window,
        },
        idle: settings.idle_timeout(),
        stream_event_max_bytes: settings.http_stream_event_max_bytes,
        thinking: {
            let budgets = settings.get::<frank_settings::providers::ThinkingBudgets>();
            ThinkingBudgets {
                minimal: budgets.minimal,
                low: budgets.low,
                medium: budgets.medium,
                high: budgets.high,
                // The proxy runs no stream rules, so its clients keep reasoning summaries.
                progress_updates: false,
            }
        },
    }
}

fn bind(listen: &str) -> Result<TcpListener> {
    let addr: SocketAddr = listen
        .parse()
        .with_context(|| format!("proxy.listen {listen:?} is not an IP:port socket address"))?;
    if !addr.ip().is_loopback() {
        bail!(
            "proxy.listen {listen:?} is not a loopback address; this process spends the machine's accounts"
        );
    }
    TcpListener::bind(addr).with_context(|| format!("proxy.listen cannot bind {addr}"))
}

/// Opaque per process start: the process id and the start time in nanos, both hex.
fn instance_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{:x}{nanos:x}", std::process::id())
}

#[derive(Serialize)]
struct RowsEndpoint<'a> {
    addr: String,
    instance: &'a str,
}

/// Writes `proxy-rows.endpoint` through a temp file and a rename, so a reader never sees a
/// partial file.
fn write_rows_endpoint(agent_dir: &Path, addr: SocketAddr, instance: &str) -> io::Result<()> {
    let body = serde_json::to_vec(&RowsEndpoint {
        addr: addr.to_string(),
        instance,
    })?;
    let target = agent_dir.join(ROWS_ENDPOINT);
    let temp = agent_dir.join(format!("{ROWS_ENDPOINT}.{}.tmp", std::process::id()));
    fs::write(&temp, &body)?;
    fs::rename(&temp, &target)
}

fn serve(listener: TcpListener, plan: Arc<Plan>, slots: Arc<Slots>) -> Result<()> {
    // One runtime for every call. The HTTP clients are shared, and a pooled connection lives on the
    // runtime that opened it: with a runtime per call, the call that opened the connection ended
    // and cut every other reply still on it.
    let runtime = tokio::runtime::Runtime::new().context("start the proxy runtime")?;
    loop {
        let (stream, _) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                thread::sleep(plan.accept_pause);
                continue;
            }
        };
        let plan = Arc::clone(&plan);
        let slots = Arc::clone(&slots);
        let runtime = runtime.handle().clone();
        let _ = thread::Builder::new().spawn(move || {
            let _ = answer(&stream, &plan, &slots, &runtime);
        });
    }
}

/// Routes a completion may borrow. Startup length is the cap. A request waits for one route.
/// Each free route keeps the conversation key that last used it.
/// There is no separate in-flight counter. The call ring has its own lock, apart from the routes'.
struct Slots {
    free: Mutex<Vec<(Option<u64>, Route)>>,
    ready: Condvar,
    rows: Mutex<VecDeque<ProxyRowRecord>>,
}

impl Slots {
    fn from_routes(routes: Vec<Route>) -> Self {
        Self {
            free: Mutex::new(routes.into_iter().map(|route| (None, route)).collect()),
            ready: Condvar::new(),
            rows: Mutex::new(VecDeque::with_capacity(ROW_CAP)),
        }
    }

    fn loan(self: &Arc<Self>, key: Option<u64>) -> Loan {
        let mut free = locked(&self.free);
        let route = loop {
            if let Some((_, route)) = take_free(&mut free, key) {
                break route;
            }
            free = self
                .ready
                .wait(free)
                .unwrap_or_else(PoisonError::into_inner);
        };
        drop(free);
        Loan {
            slots: Arc::clone(self),
            route: Some(route),
            key,
        }
    }

    fn give(&self, key: Option<u64>, route: Route) {
        locked(&self.free).push((key, route));
        self.ready.notify_one();
    }

    /// Keeps the newest `ROW_CAP` calls. The lock covers only this push and the pop before it.
    fn record(&self, row: ProxyRowRecord) {
        let mut rows = locked(&self.rows);
        if rows.len() == ROW_CAP {
            rows.pop_front();
        }
        rows.push_back(row);
    }

    /// The `GET /_frank/proxy/rows` body, built in memory before the socket write.
    fn rows_json(&self) -> Vec<u8> {
        let rows = locked(&self.rows);
        serde_json::to_vec(&RowsBody { rows: &rows }).expect("proxy rows serialize")
    }
}

/// One dispatched call, as `GET /_frank/proxy/rows` lists it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProxyRowRecord {
    at_ms: u64,
    provider: String,
    model: String,
    status: u16,
    latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
}

#[derive(Serialize)]
struct RowsBody<'a> {
    rows: &'a VecDeque<ProxyRowRecord>,
}

impl ProxyRowRecord {
    /// The row for a call `drive` dispatched. `reply` is read before `drive` consumes it.
    fn dispatched(
        at_ms: u64,
        row: &ModelRow,
        latency_ms: u64,
        streaming: bool,
        reply: &Result<AssistantMessage>,
    ) -> Self {
        let (tokens, error) = match reply {
            Ok(reply) => (
                reply.usage.total_tokens,
                wire_reason(reply.stop_reason)
                    .is_none()
                    .then_some("reply_failed"),
            ),
            Err(error) => (None, Some(failure_label(error))),
        };
        // write_outcome: a JSON call fails as a 502; an SSE call has already sent its 200 head.
        let status = if error.is_some() && !streaming {
            502
        } else {
            200
        };
        Self {
            at_ms,
            provider: row.model.provider.clone(),
            model: row.model.id.clone(),
            status,
            latency_ms,
            tokens,
            error,
        }
    }
}

/// The fixed label for a failed call. A provider error maps by its code, never by its message.
fn failure_label(error: &anyhow::Error) -> &'static str {
    let Some(provider) = error.downcast_ref::<ProviderError>() else {
        return "failed";
    };
    match provider.code {
        FailureCode::Transport => "transport",
        FailureCode::Timeout => "timeout",
        FailureCode::FirstTokenTimeout => "first_token_timeout",
        FailureCode::RateLimited => "rate_limited",
        FailureCode::Server => "server",
        FailureCode::Rejected => "rejected",
        FailureCode::ContextWindowExceeded => "context_window_exceeded",
        FailureCode::Quota => "quota",
        FailureCode::UnsupportedRequest => "unsupported_request",
        FailureCode::Refused => "refused",
        FailureCode::CredentialRefused => "credential_refused",
        FailureCode::EmptyResponse => "empty_response",
    }
}

/// The free route a request takes. With a key, the newest route that key last used, else the oldest
/// free route. Without one, the newest free route.
fn take_free(
    free: &mut Vec<(Option<u64>, Route)>,
    key: Option<u64>,
) -> Option<(Option<u64>, Route)> {
    let Some(key) = key else {
        return free.pop();
    };
    match free.iter().rposition(|(held, _)| *held == Some(key)) {
        Some(index) => Some(free.remove(index)),
        None => (!free.is_empty()).then(|| free.remove(0)),
    }
}

struct Loan {
    slots: Arc<Slots>,
    route: Option<Route>,
    /// The conversation this loan serves. The route keeps it for the next loan.
    key: Option<u64>,
}

impl Loan {
    fn route(&mut self) -> &mut Route {
        self.route
            .as_mut()
            .expect("a loan holds its route until drop")
    }
}

impl Drop for Loan {
    fn drop(&mut self) {
        // A panicking request must return its route, or the pool shrinks and later requests wait
        // forever.
        if let Some(route) = self.route.take() {
            self.slots.give(self.key, route);
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn answer(
    stream: &TcpStream,
    plan: &Plan,
    slots: &Arc<Slots>,
    runtime: &tokio::runtime::Handle,
) -> io::Result<()> {
    stream.set_read_timeout(Some(plan.read_timeout))?;
    stream.set_write_timeout(Some(plan.write_timeout))?;
    // Small SSE writes must leave now. Nagle would hold them for a delayed ack.
    stream.set_nodelay(true)?;
    match read_incoming(stream, plan.head_limit)? {
        Incoming::Closed => Ok(()),
        Incoming::Bad(message) => refuse(stream, "400 Bad Request", None, &message, INVALID),
        Incoming::Ready(head, prefix) => match ask(&head.method, &head.path) {
            Ask::Health => reply(stream, "200 OK", &[("Content-Type", TEXT)], b"ok"),
            Ask::Models => {
                let body = openai::models_json(&plan.model_ids);
                reply(stream, "200 OK", &[("Content-Type", JSON)], &body)
            }
            Ask::Rows if head.instance.as_deref() != Some(plan.instance.as_str()) => {
                refuse(stream, "404 Not Found", None, "not found", INVALID)
            }
            Ask::Rows => {
                let body = slots.rows_json();
                reply(stream, "200 OK", &[("Content-Type", JSON)], &body)
            }
            Ask::Completion => completion(stream, plan, slots, runtime, &head, &prefix),
            Ask::NotFound => refuse(stream, "404 Not Found", None, "not found", INVALID),
            Ask::MethodNotAllowed(allow) => refuse(
                stream,
                "405 Method Not Allowed",
                Some(allow),
                "method not allowed",
                INVALID,
            ),
        },
    }
}

enum Ask {
    Health,
    Models,
    Rows,
    Completion,
    NotFound,
    MethodNotAllowed(&'static str),
}

fn ask(method: &str, path: &str) -> Ask {
    match (method, path) {
        ("GET", "/healthz") => Ask::Health,
        ("GET", "/v1/models") => Ask::Models,
        ("GET", "/_frank/proxy/rows") => Ask::Rows,
        ("POST", "/v1/chat/completions") => Ask::Completion,
        (_, "/healthz" | "/v1/models" | "/_frank/proxy/rows") => Ask::MethodNotAllowed("GET"),
        (_, "/v1/chat/completions") => Ask::MethodNotAllowed("POST"),
        _ => Ask::NotFound,
    }
}

enum Incoming {
    Closed,
    Bad(String),
    Ready(Head, Vec<u8>),
}

struct Head {
    method: String,
    path: String,
    length: Option<u64>,
    chunked: bool,
    /// The `X-Frank-Proxy-Instance` value, when the request sent the header.
    instance: Option<String>,
    /// The `x-session-id` value, when the request sent the header.
    session: Option<String>,
}

fn read_incoming(stream: &TcpStream, head_limit: usize) -> io::Result<Incoming> {
    let Some((raw, prefix)) = read_head_bytes(stream, head_limit)? else {
        return Ok(Incoming::Closed);
    };
    match parse_head(&raw) {
        Ok(head) => Ok(Incoming::Ready(head, prefix)),
        Err(message) => Ok(Incoming::Bad(message)),
    }
}

fn read_head_bytes(
    stream: &TcpStream,
    head_limit: usize,
) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while buf.len() < head_limit {
        let want = (head_limit - buf.len()).min(chunk.len());
        let n = read_some(stream, &mut chunk[..want])?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = header_end(&buf) {
            let prefix = buf.split_off(end);
            return Ok(Some((buf, prefix)));
        }
    }
    Ok(None)
}

fn header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .or_else(|| {
            buf.windows(2)
                .position(|window| window == b"\n\n")
                .map(|index| index + 2)
        })
}

fn parse_head(raw: &[u8]) -> Result<Head, String> {
    let text = std::str::from_utf8(raw).map_err(|_| "request head is not utf-8".to_owned())?;
    let mut lines = text.lines();
    let request = lines.next().unwrap_or("");
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("");
    let path = target.split('?').next().unwrap_or("").to_owned();
    let mut length = None;
    let mut chunked = false;
    let mut instance = None;
    let mut session = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(format!("malformed header {line:?}"));
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            let parsed = value
                .parse::<u64>()
                .map_err(|_| format!("invalid Content-Length {value:?}"))?;
            if let Some(prior) = length
                && prior != parsed
            {
                return Err("Content-Length is repeated with different values".to_owned());
            }
            length = Some(parsed);
        } else if name.eq_ignore_ascii_case("X-Frank-Proxy-Instance") {
            instance = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("x-session-id") {
            session = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
        {
            chunked = true;
        }
    }
    Ok(Head {
        method,
        path,
        length,
        chunked,
        instance,
        session,
    })
}

fn read_some(mut stream: &TcpStream, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match stream.read(buf) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

/// Whether the client closed its end of the socket. A peek that finds the socket open but silent
/// is not a close, and a socket whose mode cannot be switched counts as closed.
fn client_left(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return true;
    }
    let mut byte = [0u8; 1];
    let closed = match stream.peek(&mut byte) {
        Ok(0) => true,
        Ok(_) => false,
        Err(error) => !matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        ),
    };
    if stream.set_nonblocking(false).is_err() {
        return true;
    }
    closed
}

fn read_body(stream: &TcpStream, prefix: &[u8], length: usize) -> io::Result<Vec<u8>> {
    let mut body = Vec::with_capacity(length);
    let take = prefix.len().min(length);
    body.extend_from_slice(&prefix[..take]);
    while body.len() < length {
        let mut buf = [0u8; 8192];
        let want = (length - body.len()).min(buf.len());
        let n = read_some(stream, &mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "request body ended before Content-Length",
            ));
        }
        body.extend_from_slice(&buf[..n]);
    }
    Ok(body)
}

fn completion(
    stream: &TcpStream,
    plan: &Plan,
    slots: &Arc<Slots>,
    runtime: &tokio::runtime::Handle,
    head: &Head,
    prefix: &[u8],
) -> io::Result<()> {
    if head.chunked {
        return refuse(stream, "411 Length Required", None, NEEDS_LENGTH, INVALID);
    }
    let Some(length) = head.length else {
        return refuse(stream, "411 Length Required", None, NEEDS_LENGTH, INVALID);
    };
    if length > plan.body_limit {
        return refuse(
            stream,
            "413 Payload Too Large",
            None,
            &format!("request body exceeds {} bytes", plan.body_limit),
            INVALID,
        );
    }
    let body = read_body(stream, prefix, length as usize)?;
    let request = match openai::parse(&body, head.session.as_deref()) {
        Ok(request) => request,
        Err(message) => return refuse(stream, "400 Bad Request", None, &message, INVALID),
    };
    let mut loan = slots.loan(request.conversation());
    serve_completion(plan, slots, runtime, &mut loan, &request, stream)
}

/// The conversation a request continues: the `x-session-id` header, else the body's
/// `prompt_cache_key`. Exactly 16 hex digits are the key itself; any other value is digested.
fn conversation_key(session: Option<&str>, body_key: Option<&str>) -> Option<u64> {
    let value = session
        .filter(|value| !value.is_empty())
        .or(body_key.filter(|value| !value.is_empty()))?;
    if value.len() == 16 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return u64::from_str_radix(value, 16).ok();
    }
    frank_types::prompt_cache_key(Some(value))
}

fn serve_completion(
    plan: &Plan,
    slots: &Slots,
    runtime: &tokio::runtime::Handle,
    loan: &mut Loan,
    request: &openai::ChatRequest,
    out: &TcpStream,
) -> io::Result<()> {
    // Provider futures are not Send, so this connection thread drives the stream() call itself;
    // the shared runtime's workers drive the connections under it.
    let streaming = request.wants_stream();
    if streaming {
        // A failed head write means the client is gone. Do not call stream, or a scripted
        // provider spends a reply nobody will read.
        write_all(out, SSE_HEAD)?;
    }
    let route = loan.route();
    route.begin_call();
    // Each pass is one stream() call. A pass that drive ends as Again sends the same request
    // on the route's new account.
    loop {
        let ticket = ticket(route, request.max_tokens());
        let echoed = request.echoed_model(&ticket.row.model.id);
        let mut sink = openai::Sink::open(&echoed);
        let turn = runtime.block_on(ticket.drive(route, slots, plan, request, &mut sink, out))?;
        if let Turn::Done(drove) = turn {
            return write_outcome(out, &mut sink, drove, request);
        }
    }
}

/// One `stream()` call. `drive` takes `self`, so each send takes a new ticket from the route's
/// current account.
struct Ticket {
    row: ModelRow,
    account: Option<AccountRow>,
}

fn ticket(route: &Route, max_tokens: Option<u32>) -> Ticket {
    let (row, account) = route.current();
    let mut row = row.clone();
    clamp_max_tokens(&mut row, max_tokens);
    Ticket {
        row,
        account: account.cloned(),
    }
}

fn clamp_max_tokens(row: &mut ModelRow, client: Option<u32>) {
    let Some(client) = client else {
        return;
    };
    let budget = match row.model.max_tokens {
        Some(cap) if cap > 0 => client.min(cap),
        _ => client,
    };
    row.model.max_tokens = Some(budget);
}

enum Drove {
    Served(Box<AssistantMessage>),
    Failed(String),
}

/// What `drive` leaves to its caller: the same request is sent again, or the outcome is written.
enum Turn {
    Again,
    Done(Drove),
}

impl Ticket {
    /// The only function that calls `frank_ai::stream::stream`.
    async fn drive(
        self,
        route: &mut Route,
        slots: &Slots,
        plan: &Plan,
        request: &openai::ChatRequest,
        sink: &mut openai::Sink,
        out: &TcpStream,
    ) -> io::Result<Turn> {
        let cancel = CancellationToken::new();
        let on_write = cancel.clone();
        let mut calls = Vec::new();
        let mut ledger = Ledger::new(0, Purpose::Turn, &mut calls);
        let context = request.context(&self.row);
        let mut broken = None;
        let mut encode_error = None;
        let mut wrote = false;
        let streaming = request.wants_stream();
        let at_ms = frank_types::now_ms();
        let started = Instant::now();
        let reply = frank_ai::stream::stream(
            Endpoint {
                row: &self.row,
                account: self.account.as_ref(),
            },
            plan.options,
            &context,
            request.thinking_level(plan.level),
            &cancel,
            &mut ledger,
            &mut |event: AssistantMessageEvent| {
                if !streaming || broken.is_some() || encode_error.is_some() {
                    return;
                }
                let bytes = match sink.event(&event) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        encode_error = Some(error);
                        on_write.cancel();
                        return;
                    }
                };
                if bytes.is_empty() {
                    return;
                }
                if let Err(error) = write_all(out, &bytes) {
                    broken = Some(error);
                    on_write.cancel();
                } else {
                    wrote = true;
                }
            },
        )
        .await;
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let row = ProxyRowRecord::dispatched(at_ms, &self.row, latency_ms, streaming, &reply);
        slots.record(row);
        if let Ok(reply) = &reply
            && !matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted)
        {
            let row = route.current().0.clone();
            route.record_usage(&reply.usage, &row, self.account.as_ref());
        }
        if let Some(error) = encode_error {
            // The wire encoder, not the provider, ended this attempt.
            return Ok(Turn::Done(Drove::Failed(format!(
                "encoding tool arguments: {error}"
            ))));
        }
        let mut again = false;
        let drove = match reply {
            Ok(reply) => Drove::Served(Box::new(reply)),
            Err(error) => match error.downcast::<ProviderError>() {
                Ok(provider) => {
                    // advance_used moves the route for the next request either way.
                    // The call is sent again only when the move stayed on this model
                    // and no reply byte was written.
                    let used = self.account.as_ref().map(|account| account.label.as_str());
                    let moved = route.advance_used(used, &provider, true);
                    again =
                        moved && !wrote && route.current().0.model.key() == self.row.model.key();
                    Drove::Failed(provider.message)
                }
                Err(error) => Drove::Failed(format!("{error:#}")),
            },
        };
        if let Some(error) = broken {
            return Err(error);
        }
        Ok(if again && !client_left(out) {
            Turn::Again
        } else {
            Turn::Done(drove)
        })
    }
}

fn write_outcome(
    out: &TcpStream,
    sink: &mut openai::Sink,
    drove: Drove,
    request: &openai::ChatRequest,
) -> io::Result<()> {
    let streaming = request.wants_stream();
    match drove {
        Drove::Failed(message) => {
            if streaming {
                return stream_failure(out, &message);
            }
            refuse(out, BAD_GATEWAY, None, &message, SERVER)
        }
        Drove::Served(served) => {
            let Some(reason) = wire_reason(served.stop_reason) else {
                let message = served
                    .error_message
                    .unwrap_or_else(|| "the upstream reply failed".to_owned());
                if streaming {
                    return stream_failure(out, &message);
                }
                return refuse(out, BAD_GATEWAY, None, &message, SERVER);
            };
            if streaming {
                write_all(
                    out,
                    &sink.finish(
                        &served,
                        request.named_thinking_level(),
                        reason,
                        request.include_usage(),
                    ),
                )
            } else {
                match sink.json_body(&served, request.named_thinking_level(), reason) {
                    Ok(body) => reply(out, "200 OK", &[("Content-Type", JSON)], &body),
                    Err(error) => refuse(
                        out,
                        BAD_GATEWAY,
                        None,
                        &format!("encoding tool arguments: {error}"),
                        SERVER,
                    ),
                }
            }
        }
    }
}

/// `apply_chunk` bails on this frame with `provider error: {message}`.
fn stream_failure(out: &TcpStream, message: &str) -> io::Result<()> {
    let payload = serde_json::to_vec(&serde_json::json!({
        "error": { "message": message }
    }))
    .expect("error frame serializes");
    let mut frame = Vec::with_capacity(payload.len() + 22);
    frame.extend_from_slice(b"data: ");
    frame.extend_from_slice(&payload);
    frame.extend_from_slice(b"\n\ndata: [DONE]\n\n");
    write_all(out, &frame)
}

fn wire_reason(reason: StopReason) -> Option<&'static str> {
    match reason {
        StopReason::Stop | StopReason::Pause => Some("stop"),
        StopReason::Length => Some("length"),
        StopReason::ToolUse => Some("tool_calls"),
        StopReason::Refusal => Some("content_filter"),
        StopReason::Error | StopReason::Aborted | StopReason::Pending => None,
    }
}

fn reply(out: &TcpStream, status: &str, headers: &[(&str, &str)], body: &[u8]) -> io::Result<()> {
    let mut out = out;
    write!(out, "HTTP/1.1 {status}\r\n")?;
    for (name, value) in headers {
        write!(out, "{name}: {value}\r\n")?;
    }
    write!(
        out,
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    out.write_all(body)
}

fn write_all(out: &TcpStream, bytes: &[u8]) -> io::Result<()> {
    let mut out = out;
    out.write_all(bytes)
}

fn refuse(
    out: &TcpStream,
    status: &str,
    allow: Option<&str>,
    message: &str,
    kind: &str,
) -> io::Result<()> {
    let body = openai::error_json(message, kind);
    let json = ("Content-Type", JSON);
    match allow {
        Some(allow) => reply(out, status, &[("Allow", allow), json], &body),
        None => reply(out, status, &[json], &body),
    }
}
