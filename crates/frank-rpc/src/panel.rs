//! The panel server: a classic static page, a JSON snapshot of the latest `PanelState`, and an SSE
//! stream of the same state, all on one socket, plus whatever the [`Site`] it is given answers. It is
//! hand-rolled on `std::net` so the crate keeps its dependencies. GET and POST are served; a POST body
//! is read by its Content-Length. An open event stream counts as a viewer of the lanes its request
//! names; the server holds no other request state between calls.
//!
//! Every reply carries `Content-Security-Policy: frame-ancestors 'none'` and `X-Content-Type-Options:
//! nosniff` unless it sets its own policy.
//!
//! The SSE frame and keepalive shape, the hand-written status line and JSON body, and the
//! wildcard refusal are each one fixed shape, written out by hand here.

use frank_panel_wire::{PanelEvent, PanelState, SCHEMA};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::watch;

mod request;

pub use frank_fs::durable_write::{create_dir_all_private, durable_write_private};
pub use frank_panel_wire as wire;
pub use frank_types::{Message, handover};
pub use request::{Body, Method, Reply, Request, Site};

const HTML_TYPE: &str = "text/html; charset=utf-8";
const JSON_TYPE: &str = "application/json; charset=utf-8";
const TEXT_TYPE: &str = "text/plain; charset=utf-8";
const NO_STATE_BODY: &str = r#"{"error":"the panel has no state yet"}"#;
const BYE_REASON: &str = "session ended";
const KEEPALIVE: &str = ": keep-alive\n\n";
const FRAME_POLICY: &str = "frame-ancestors 'none'";
/// Most `lane` values one `/panel/events` request may name; the rest are ignored.
const MAX_VIEWED_LANES: usize = 16;
/// Longest `lane` value read, in bytes as sent (percent-encoded); a longer one is ignored.
const MAX_LANE_VALUE_BYTES: usize = 256;
/// The names a loopback bind answers to besides its own address.
const LOOPBACK_NAMES: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

/// What the server reads from its settings. `head_timeout` bounds how long a client may take to send
/// its whole request head, and `write` how long a stalled client can hold a connection thread, which
/// also bounds how long Drop waits on it. At most `max_connections` connections are served at once.
/// `allowed_hosts` are host names a Host header may carry besides the bound address. With
/// `hosts_any_port`, an allowed name is also accepted with no port or port 443 (Tailscale serves the page there).
/// `home` is the canonical agent dir this panel serves, answered by `/panel/home`.
/// `accept_backoff` is the pause after a failed accept, so a persistent error does not spin, and
/// `wake_timeout` how long Drop waits to connect to its own listener to wake the accept thread.
/// `theme` is the page's stylesheet. `site` answers every request the server does not serve itself, and
/// `body_limit` is the most bytes a POST body may hold.
pub struct ServeOptions {
    pub sample_ms: u64,
    pub history_points: usize,
    pub head_timeout: Duration,
    pub write: Duration,
    pub head_limit: u64,
    pub max_connections: usize,
    pub allowed_hosts: Vec<String>,
    pub hosts_any_port: bool,
    pub accept_backoff: Duration,
    pub wake_timeout: Duration,
    pub home: String,
    pub theme: ThemeCss,
    pub site: Arc<dyn Site>,
    pub body_limit: usize,
}

/// The page's one-line stylesheet as it reads now, or `None` to leave the page's colours alone.
pub type ThemeCss = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// A running panel server. Dropping it ends every stream with a `bye` frame and closes the port.
pub struct PanelServer {
    addr: SocketAddr,
    hub: Arc<Hub>,
    accept: Option<JoinHandle<()>>,
    conns: Arc<Mutex<Vec<Conn>>>,
    wake_timeout: Duration,
}

impl PanelServer {
    /// Binds `listen`, refuses a wildcard address, serves /classic, /panel.json, /panel/events and
    /// /panel/home, and hands every other request to the site. One connection past `max_connections`
    /// is closed unanswered.
    pub fn start(listen: &str, options: ServeOptions) -> io::Result<PanelServer> {
        let ServeOptions {
            sample_ms,
            history_points,
            head_timeout,
            write,
            head_limit,
            max_connections,
            allowed_hosts,
            hosts_any_port,
            accept_backoff,
            wake_timeout,
            home,
            theme,
            site,
            body_limit,
        } = options;
        let addr: SocketAddr = listen.parse().map_err(|_| {
            invalid(format!(
                "[panel] listen {listen:?} is not an IP:port socket address"
            ))
        })?;
        // An IPv4-mapped IPv6 address such as [::ffff:0.0.0.0] is the IPv4 wildcard, so it is refused too.
        if addr.ip().to_canonical().is_unspecified() {
            return Err(invalid(format!(
                "[panel] listen {listen:?} is an unspecified (wildcard) address, which is not supported: binding every interface would expose the panel to the network; bind one concrete address of this machine instead"
            )));
        }
        if sample_ms == 0 {
            return Err(invalid("[panel] sampleMs must be at least 1".to_string()));
        }
        if head_limit == 0 {
            return Err(invalid(
                "[panel] headLimitBytes must be at least 1".to_string(),
            ));
        }
        if body_limit == 0 {
            return Err(invalid(
                "[panel] bodyLimitBytes must be at least 1".to_string(),
            ));
        }
        if max_connections == 0 {
            return Err(invalid(
                "[panel] maxConnections must be at least 1".to_string(),
            ));
        }
        let listener = TcpListener::bind(addr).map_err(|error| {
            io::Error::new(error.kind(), format!("[panel] cannot bind {addr}: {error}"))
        })?;
        let addr = listener.local_addr()?;
        let hub = Arc::new(Hub::default());
        let conns = Arc::new(Mutex::new(Vec::new()));
        let shared = Serve {
            hub: Arc::clone(&hub),
            addr,
            sample: Duration::from_millis(sample_ms),
            history_points,
            head_timeout,
            write,
            head_limit,
            max_connections,
            allowed_hosts,
            hosts_any_port,
            accept_backoff,
            home,
            theme,
            site,
            body_limit,
        };
        let accept = thread::spawn({
            let conns = Arc::clone(&conns);
            move || accept_loop(listener, shared, conns)
        });
        Ok(PanelServer {
            addr,
            hub,
            accept: Some(accept),
            conns,
            wake_timeout,
        })
    }

    /// "http://127.0.0.1:7717/"
    pub fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    pub fn publish(&self, state: PanelState) {
        self.hub.publish(state);
    }

    /// The lanes of the document that an open event stream names, all streams together. It changes
    /// only when that set does.
    pub fn viewed_lanes(&self) -> watch::Receiver<BTreeSet<String>> {
        self.hub.viewed.subscribe()
    }

    /// Drops the document, so `/panel.json` answers 503 and every open event stream ends. The feed
    /// has gone, and a stream that carried on would show its last state as live.
    pub fn clear_feed(&self) {
        self.hub.clear_feed();
    }

    /// How long the panel has had nothing to show and nobody to serve: `None` while a document is
    /// held or a connection is being served, else the time since the latest of the start, the last
    /// connection ending and the last document removal.
    pub fn idle_for(&self) -> Option<Duration> {
        let hub = self.hub.lock();
        (hub.latest.is_none() && hub.live == 0).then(|| hub.idle_since.elapsed())
    }
}

impl Drop for PanelServer {
    fn drop(&mut self) {
        self.hub.close();
        if let Some(accept) = self.accept.take() {
            // accept() cannot observe the closed flag, so a connection wakes it. Without one the
            // thread is left unjoined, since joining it could hang.
            let mut wake = self.addr;
            if wake.ip().is_unspecified() {
                wake.set_ip(match wake {
                    SocketAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
                    SocketAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
                });
            }
            if TcpStream::connect_timeout(&wake, self.wake_timeout).is_ok() {
                let _ = accept.join();
            }
        }
        let conns = std::mem::take(&mut *locked(&self.conns));
        // Unblocks a request still waiting for its head. A stream is not reading, so it keeps
        // writing its bye frame.
        for conn in &conns {
            let _ = conn.socket.shutdown(Shutdown::Read);
        }
        for conn in conns {
            let _ = conn.thread.join();
        }
    }
}

#[derive(Default)]
struct Hub {
    state: Mutex<HubState>,
    changed: Condvar,
    /// Written only under the `state` lock, so the last write is the newest set.
    viewed: watch::Sender<BTreeSet<String>>,
}

struct HubState {
    latest: Option<PanelState>,
    generation: u64,
    closed: bool,
    /// How many open event streams name each lane. A lane no stream names has no entry.
    viewers: BTreeMap<String, usize>,
    /// Connections with a serving thread.
    live: usize,
    /// The latest of the start, the last connection ending and the last document removal.
    idle_since: Instant,
}

impl Default for HubState {
    fn default() -> Self {
        HubState {
            latest: None,
            generation: 0,
            closed: false,
            viewers: BTreeMap::new(),
            live: 0,
            idle_since: Instant::now(),
        }
    }
}

/// One event stream's hold on the lanes it names, let go when it drops, on any exit of the stream.
struct Viewing<'a> {
    hub: &'a Hub,
    lanes: BTreeSet<String>,
}

impl Drop for Viewing<'_> {
    fn drop(&mut self) {
        let mut hub = self.hub.lock();
        for lane in &self.lanes {
            if let Some(count) = hub.viewers.get_mut(lane) {
                *count -= 1;
                if *count == 0 {
                    hub.viewers.remove(lane);
                }
            }
        }
        self.hub.publish_viewed(&hub);
    }
}

/// Counts one connection as live until dropped, however its serving thread ends.
struct Live(Arc<Hub>);

impl Live {
    fn new(hub: Arc<Hub>) -> Live {
        hub.lock().live += 1;
        Live(hub)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let mut hub = self.0.lock();
        hub.live -= 1;
        hub.idle_since = Instant::now();
    }
}

enum Next {
    Closed,
    /// The document was cleared: the stream ends, and the page reconnects.
    Down,
    State(u64, Box<PanelState>),
    Keepalive,
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, HubState> {
        locked(&self.state)
    }

    fn publish(&self, state: PanelState) {
        let mut hub = self.lock();
        hub.latest = Some(state);
        hub.generation += 1;
        self.publish_viewed(&hub);
        self.changed.notify_all();
    }

    /// Counts one more viewer of each of `lanes` until the guard drops.
    fn view(&self, lanes: BTreeSet<String>) -> Viewing<'_> {
        let mut hub = self.lock();
        for lane in &lanes {
            *hub.viewers.entry(lane.clone()).or_default() += 1;
        }
        self.publish_viewed(&hub);
        Viewing { hub: self, lanes }
    }

    /// Publishes the viewed lanes when they changed. A lane the document does not hold is left out
    /// until a document holds it, so a request cannot make the feed subscribe for an unknown name.
    fn publish_viewed(&self, hub: &HubState) {
        let lanes = hub
            .latest
            .as_ref()
            .and_then(|state| state.lanes.as_deref())
            .unwrap_or_default();
        let viewed: BTreeSet<String> = hub
            .viewers
            .keys()
            .filter(|id| lanes.iter().any(|lane| lane.id == **id))
            .cloned()
            .collect();
        self.viewed.send_if_modified(|held| {
            let changed = *held != viewed;
            *held = viewed;
            changed
        });
    }

    /// Clears the document. Only a document that is there counts as a change, so a feed that
    /// retries while no daemon answers does not end streams that have nothing to end.
    fn clear_feed(&self) {
        let mut hub = self.lock();
        if hub.latest.take().is_some() {
            hub.generation += 1;
            hub.idle_since = Instant::now();
            self.changed.notify_all();
        }
    }

    fn close(&self) {
        self.lock().closed = true;
        self.changed.notify_all();
    }

    fn snapshot(&self) -> (u64, Option<PanelState>) {
        let hub = self.lock();
        (hub.generation, hub.latest.clone())
    }

    /// Waits until a change after `seen` arrives, the hub closes, or `keepalive_at` passes.
    fn next(&self, seen: u64, keepalive_at: Instant) -> Next {
        let mut hub = self.lock();
        loop {
            if hub.closed {
                return Next::Closed;
            }
            if hub.generation != seen {
                return match hub.latest.clone() {
                    Some(latest) => Next::State(hub.generation, Box::new(latest)),
                    None => Next::Down,
                };
            }
            let now = Instant::now();
            if now >= keepalive_at {
                return Next::Keepalive;
            }
            hub = self
                .changed
                .wait_timeout(hub, keepalive_at - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

#[derive(Clone)]
struct Serve {
    hub: Arc<Hub>,
    addr: SocketAddr,
    sample: Duration,
    history_points: usize,
    head_timeout: Duration,
    write: Duration,
    head_limit: u64,
    max_connections: usize,
    allowed_hosts: Vec<String>,
    hosts_any_port: bool,
    accept_backoff: Duration,
    home: String,
    theme: ThemeCss,
    site: Arc<dyn Site>,
    body_limit: usize,
}

struct Conn {
    socket: TcpStream,
    thread: JoinHandle<()>,
}

fn accept_loop(listener: TcpListener, shared: Serve, conns: Arc<Mutex<Vec<Conn>>>) {
    loop {
        let accepted = listener.accept();
        // Checked after every return, errors included, so Drop's wake ends the loop.
        if shared.hub.lock().closed {
            break;
        }
        let stream = match accepted {
            Ok((stream, _)) => stream,
            // A failed accept (an aborted handshake or descriptor pressure) must not stop the
            // panel. Backing off keeps a persistent error from spinning.
            Err(_) => {
                thread::sleep(shared.accept_backoff);
                continue;
            }
        };
        let live = {
            let mut conns = locked(&conns);
            // Finished connections release their socket clone here, so an idle panel holds no descriptors.
            conns.retain(|conn| !conn.thread.is_finished());
            conns.len()
        };
        // Past the cap the stream is dropped here, closed without an answer.
        if live >= shared.max_connections {
            continue;
        }
        if prepare(&stream, shared.write).is_err() {
            continue;
        }
        let Ok(socket) = stream.try_clone() else {
            continue;
        };
        let serve = shared.clone();
        let live = Live::new(Arc::clone(&shared.hub));
        let thread = thread::spawn(move || {
            let _live = live;
            let _ = serve_connection(&stream, &serve);
            let _ = stream.shutdown(Shutdown::Both);
        });
        locked(&conns).push(Conn { socket, thread });
    }
}

/// Reads are bounded by [`HeadReader`]; the write timeout bounds a stalled client.
fn prepare(stream: &TcpStream, write: Duration) -> io::Result<()> {
    stream.set_write_timeout(Some(write))
}

/// Reads a request head against one deadline. Each read waits at most the time left until it, so a
/// client cannot keep a head open by sending a byte every so often.
struct HeadReader<'a> {
    stream: &'a TcpStream,
    deadline: Instant,
}

impl Read for HeadReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the request head took too long",
            ));
        }
        self.stream.set_read_timeout(Some(left))?;
        let mut stream = self.stream;
        stream.read(buf)
    }
}

/// One request-head line. A line cut short by the head cap or by the peer closing is `None`.
fn read_head_line(reader: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 || !line.ends_with('\n') {
        return Ok(None);
    }
    Ok(Some(line))
}

/// Whether a Host header may reach the server. The name and the port are compared apart: the name is
/// the bound address, a loopback name when the bind is loopback, or an allowed host, and the port is
/// the bound port, where a header with no port means 80. With `any_port`, an allowed host is also
/// accepted with no port or port 443. A malformed header is refused. A page whose name was rebound to
/// the bound address sends its own name, so that name is refused.
fn host_allowed(host: Option<&str>, bound: SocketAddr, allowed: &[String], any_port: bool) -> bool {
    let Some((name, port)) = host.and_then(split_host) else {
        return false;
    };
    let on_bound_port = port.unwrap_or(80) == bound.port();
    if on_bound_port && names_bound_address(name, bound.ip()) {
        return true;
    }
    if on_bound_port
        && bound.ip().to_canonical().is_loopback()
        && LOOPBACK_NAMES
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
    {
        return true;
    }
    let on_any_port = any_port && matches!(port, None | Some(443));
    (on_bound_port || on_any_port) && allowed.iter().any(|known| name.eq_ignore_ascii_case(known))
}

/// Whether a Host name is the bound address in any spelling: an IP literal, bracketed or not, that is
/// the same address once an IPv4-mapped one is read as IPv4. The hex form of a mapped address is the
/// one a browser sends.
fn names_bound_address(name: &str, bound: IpAddr) -> bool {
    let literal = name
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(name);
    literal
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.to_canonical() == bound.to_canonical())
}

/// The name and the port of a Host header value: `name`, `name:port`, `[v6]` or `[v6]:port`. `None`
/// when the value does not have that shape or its port is not digits.
fn split_host(value: &str) -> Option<(&str, Option<u16>)> {
    let (name, tail) = if value.starts_with('[') {
        value.split_at(value.find(']')? + 1)
    } else {
        value.split_at(value.find(':').unwrap_or(value.len()))
    };
    let port = match tail {
        "" => None,
        _ => {
            let digits = tail.strip_prefix(':')?;
            if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            Some(digits.parse().ok()?)
        }
    };
    Some((name, port))
}

/// Watches only while the site is answering, even if it unwinds.
struct DisconnectWatch {
    done: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DisconnectWatch {
    fn start(stream: &TcpStream, cancel: Arc<AtomicBool>) -> io::Result<Self> {
        let stream = stream.try_clone()?;
        let interval = Duration::from_millis(50);
        stream.set_read_timeout(Some(interval))?;
        let done = Arc::new(AtomicBool::new(false));
        let thread = thread::Builder::new().spawn({
            let done = Arc::clone(&done);
            move || {
                while !done.load(Ordering::Relaxed) {
                    match stream.peek(&mut [0u8; 1]) {
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue;
                        }
                        Ok(0) | Err(_) => {
                            cancel.store(true, Ordering::Relaxed);
                            return;
                        }
                        // This connection serves one request. Leave any extra bytes unread.
                        Ok(_) => thread::sleep(interval),
                    }
                }
            }
        })?;
        Ok(Self {
            done,
            thread: Some(thread),
        })
    }
}

impl Drop for DisconnectWatch {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Answers one request: the Host rules, then the site's `stop`, the built-in routes, then the site's
/// `answer`, else 404.
fn serve_connection(stream: &TcpStream, serve: &Serve) -> io::Result<()> {
    let head = HeadReader {
        stream,
        deadline: Instant::now() + serve.head_timeout,
    };
    let mut reader = BufReader::new(head.take(serve.head_limit));
    let mut out = stream;
    // A head cut short by the cap or by a silent peer is closed without an answer.
    let Some(request_line) = read_head_line(&mut reader)? else {
        return Ok(());
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut host: Option<String> = None;
    let mut bad_host = false;
    loop {
        let Some(line) = read_head_line(&mut reader)? else {
            return Ok(());
        };
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
            if name.trim().eq_ignore_ascii_case("host") {
                // Whitespace before the colon or a leading space is refused (RFC 9112 section 5.1), as is a repeat.
                let spaced = name.trim().len() != name.len();
                bad_host |= spaced || host.replace(value.trim().to_string()).is_some();
            }
        }
    }
    // Answered after the head is read, so the peer does not reset the connection on unread headers.
    if bad_host {
        return send(
            &mut out,
            Reply::text("400 Bad Request", "malformed or repeated Host header"),
        );
    }
    if !host_allowed(
        host.as_deref(),
        serve.addr,
        &serve.allowed_hosts,
        serve.hosts_any_port,
    ) {
        return send(&mut out, Reply::text("403 Forbidden", "host not allowed"));
    }
    let mut parts = request_line.split_whitespace();
    let method = match parts.next() {
        Some("GET") => Method::Get,
        Some("POST") => Method::Post,
        _ => {
            let mut refused = Reply::text("405 Method Not Allowed", "method not allowed");
            refused.headers.push(("Allow", "GET, POST".to_string()));
            return send(&mut out, refused);
        }
    };
    let target = parts.next().unwrap_or("");
    let (raw_path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let Some(path) = percent_decode(raw_path) else {
        return send(
            &mut out,
            Reply::text("400 Bad Request", "malformed request target"),
        );
    };
    // A query pair that is not percent-encoded UTF-8 is left out, as a malformed `lane` value is.
    let query: Vec<(String, String)> = raw_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            Some((query_decode(name)?, query_decode(value)?))
        })
        .collect();
    let body = if method == Method::Post {
        if headers
            .iter()
            .any(|(name, _)| name.as_str() == "transfer-encoding")
        {
            return send(
                &mut out,
                Reply::text("400 Bad Request", "a request body must use Content-Length"),
            );
        }
        let lengths: Vec<&str> = headers
            .iter()
            .filter(|(name, _)| name.as_str() == "content-length")
            .map(|(_, value)| value.as_str())
            .collect();
        let length = match lengths.as_slice() {
            [] => {
                return send(
                    &mut out,
                    Reply::text("411 Length Required", "a POST needs a Content-Length"),
                );
            }
            [value] => match value.parse::<usize>() {
                Ok(length) => length,
                Err(_) => {
                    return send(
                        &mut out,
                        Reply::text("400 Bad Request", "Content-Length is not a number"),
                    );
                }
            },
            _ => {
                return send(
                    &mut out,
                    Reply::text("400 Bad Request", "more than one Content-Length"),
                );
            }
        };
        if length > serve.body_limit {
            return send(
                &mut out,
                Reply::text("413 Payload Too Large", "the request body is too large"),
            );
        }
        // The head's cap has been spent on the head, so the reader gets this body's length as its
        // allowance. Bytes it buffered past the head are handed out first and count toward the body.
        reader.get_mut().set_limit(length as u64);
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body)?;
        body
    } else {
        Vec::new()
    };
    let request = Request {
        method,
        path,
        query,
        headers,
        body,
        peer: stream.peer_addr()?.ip(),
        cancel: Arc::new(AtomicBool::new(false)),
    };
    if let Some(reply) = serve.site.stop(&request) {
        return send_site(&mut out, reply);
    }
    if request.method == Method::Get {
        match request.path.as_str() {
            "/classic" => return classic(&mut out, serve),
            "/panel.json" => return panel_json(&mut out, serve),
            "/panel/home" => {
                let mut home = fresh(
                    "200 OK",
                    TEXT_TYPE,
                    Body::Bytes(serve.home.as_bytes().to_vec()),
                );
                home.headers.push((
                    "X-Frank-Build",
                    frank_types::build_id().sha.to_string(),
                ));
                return send(&mut out, home);
            }
            "/panel/events" => {
                return stream_events(&mut out, serve, requested_lanes(target), &request);
            }
            _ => {}
        }
    }
    let watcher = if serve.site.watches_disconnect(&request) {
        let cancel = request.cancel_token();
        Some(DisconnectWatch::start(stream, cancel)?)
    } else {
        None
    };
    let answer = serve.site.answer(&request);
    drop(watcher);
    if request.cancelled() {
        return Ok(());
    }
    match answer {
        Some(reply) => send_site(&mut out, reply),
        None => send(&mut out, Reply::text("404 Not Found", "not found")),
    }
}

/// The page the panel served before the portal, with the theme's stylesheet last in its head.
fn classic(out: &mut impl Write, serve: &Serve) -> io::Result<()> {
    match index_html() {
        Ok(html) => {
            // Last in the head, so the theme's variables win over the page's own.
            let html = match (serve.theme)() {
                Some(css) => html.replacen(
                    "</head>",
                    &format!("<style id=\"theme\">{css}</style>\n</head>"),
                    1,
                ),
                None => html,
            };
            send(
                out,
                fresh("200 OK", HTML_TYPE, Body::Bytes(html.into_bytes())),
            )
        }
        Err(error) => send(
            out,
            Reply::text("500 Internal Server Error", error.to_string()),
        ),
    }
}

fn panel_json(out: &mut impl Write, serve: &Serve) -> io::Result<()> {
    match serve.hub.snapshot().1 {
        Some(state) => {
            let body = serde_json::to_vec(&state).map_err(io::Error::other)?;
            send(out, fresh("200 OK", JSON_TYPE, Body::Bytes(body)))
        }
        None => send(out, no_state()),
    }
}

/// The lanes a request target names in its `lane` query values. A value that is empty, too long or
/// not percent-encoded UTF-8 is ignored, and so is every value past [`MAX_VIEWED_LANES`].
fn requested_lanes(target: &str) -> BTreeSet<String> {
    let query = target.split_once('?').map_or("", |(_, query)| query);
    query
        .split('&')
        .filter_map(|pair| pair.strip_prefix("lane="))
        .take(MAX_VIEWED_LANES)
        .filter(|value| !value.is_empty() && value.len() <= MAX_LANE_VALUE_BYTES)
        .filter_map(query_decode)
        .collect()
}

/// A query key or value: `+` is a space, as URLSearchParams writes it, then percent-decoding applies.
/// The path is not query text and goes through [`percent_decode`] alone.
fn query_decode(value: &str) -> Option<String> {
    percent_decode(&value.replace('+', " "))
}

/// `None` when an escape is malformed or the bytes are not UTF-8.
fn percent_decode(value: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut rest = value.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        if byte != b'%' {
            bytes.push(byte);
            continue;
        }
        let (&[high, low], tail) = tail.split_first_chunk::<2>()?;
        let high = char::from(high).to_digit(16)?;
        let low = char::from(low).to_digit(16)?;
        bytes.push(u8::try_from(high * 16 + low).ok()?);
        rest = tail;
    }
    String::from_utf8(bytes).ok()
}

/// The bytes of the shipped asset `rel`, read per call like [`index_html`]. A missing or unreadable
/// file is the error naming its path.
pub fn shipped_bytes(rel: &str) -> Result<Vec<u8>, String> {
    let path = frank_fs::assets::shipped_path(rel)?;
    std::fs::read(&path).map_err(|error| format!("read {}: {error}", path.display()))
}

/// The panel page, `assets/panel/index.html` beside the binary. Read per page load, so editing the
/// page takes effect without a rebuild. A missing file is the error naming its path.
fn index_html() -> io::Result<String> {
    frank_fs::assets::shipped_text("panel/index.html")
        .map_err(|error| io::Error::other(format!("panel page: {error}")))
}

/// Writes one reply. Every reply carries the frame and sniffing guards unless it sets its own.
fn send(out: &mut impl Write, mut reply: Reply) -> io::Result<()> {
    set_default(&mut reply.headers, "Content-Security-Policy", FRAME_POLICY);
    set_default(&mut reply.headers, "X-Content-Type-Options", "nosniff");
    write!(
        out,
        "HTTP/1.1 {}\r\nContent-Type: {}\r\n",
        reply.status, reply.kind
    )?;
    for (name, value) in &reply.headers {
        write!(out, "{name}: {value}\r\n")?;
    }
    match reply.body {
        Body::Bytes(body) => {
            write!(
                out,
                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )?;
            out.write_all(&body)
        }
        Body::Stream(run) => {
            write!(out, "Connection: close\r\n\r\n")?;
            run(out)
        }
    }
}

/// Writes a site's reply, which gets `Cache-Control: no-cache` unless it sets its own.
fn send_site(out: &mut impl Write, mut reply: Reply) -> io::Result<()> {
    set_default(&mut reply.headers, "Cache-Control", "no-cache");
    send(out, reply)
}

/// Adds a header unless the reply already sets one of that name.
fn set_default(headers: &mut Vec<(&'static str, String)>, name: &'static str, value: &str) {
    if !headers
        .iter()
        .any(|(have, _)| have.eq_ignore_ascii_case(name))
    {
        headers.push((name, value.to_string()));
    }
}

/// A reply the browser must not cache.
fn fresh(status: &'static str, kind: &'static str, body: Body) -> Reply {
    Reply {
        status,
        kind,
        headers: vec![("Cache-Control", "no-cache".to_string())],
        body,
    }
}

/// The answer for a panel with no document yet.
fn no_state() -> Reply {
    fresh(
        "503 Service Unavailable",
        JSON_TYPE,
        Body::Bytes(NO_STATE_BODY.as_bytes().to_vec()),
    )
}

fn stream_events(
    out: &mut impl Write,
    serve: &Serve,
    lanes: BTreeSet<String>,
    request: &Request,
) -> io::Result<()> {
    let Serve {
        hub,
        sample,
        history_points,
        ..
    } = serve;
    let (sample, history_points) = (*sample, *history_points);
    // With no document, a stream would open with a hello frame and then idle, and the page would take
    // that as the feed being up. It gets the same 503 as /panel.json instead.
    let (mut seen, latest) = hub.snapshot();
    let Some(state) = latest else {
        return send(out, no_state());
    };
    let _viewing = hub.view(lanes);
    write!(
        out,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nContent-Security-Policy: {FRAME_POLICY}\r\nX-Content-Type-Options: nosniff\r\nConnection: keep-alive\r\n\r\n"
    )?;
    let hello = PanelEvent::Hello {
        schema: SCHEMA.to_string(),
        history_points,
    };
    frame(out, &hello)?;
    frame(out, &PanelEvent::State(Box::new(state)))?;
    let mut theme_sent = None;
    theme_frame(out, &serve.theme, &mut theme_sent)?;
    let mut theme_at = Instant::now() + sample;
    let mut keepalive_at = Instant::now() + sample;
    loop {
        let next = hub.next(seen, keepalive_at);
        // The site is asked after every wait and before anything is written: a stream whose request would now be refused ends here.
        if serve.site.stop(request).is_some() {
            return Ok(());
        }
        match next {
            Next::Closed => {
                return frame(
                    out,
                    &PanelEvent::Bye {
                        reason: BYE_REASON.to_string(),
                    },
                );
            }
            // The feed went away. The stream ends without a bye frame, so the page's own
            // reconnect applies, and it reads the 503 until a daemon publishes again.
            Next::Down => return Ok(()),
            Next::State(generation, state) => {
                seen = generation;
                frame(out, &PanelEvent::State(state))?;
            }
            Next::Keepalive => out.write_all(KEEPALIVE.as_bytes())?,
        }
        // A theme edit changes no document, so the stream looks for one on its own wakes, at most
        // once per sample.
        if Instant::now() >= theme_at {
            theme_frame(out, &serve.theme, &mut theme_sent)?;
            theme_at = Instant::now() + sample;
        }
        keepalive_at = Instant::now() + sample;
    }
}

/// A `theme` event carrying the stylesheet, written when it differs from the one last sent.
fn theme_frame(
    out: &mut impl Write,
    theme: &ThemeCss,
    sent: &mut Option<String>,
) -> io::Result<()> {
    let css = theme();
    if let Some(css) = css
        && sent.as_ref() != Some(&css)
    {
        write!(out, "event: theme\ndata: {css}\n\n")?;
        *sent = Some(css);
    }
    Ok(())
}

fn frame(out: &mut impl Write, event: &PanelEvent) -> io::Result<()> {
    let json = serde_json::to_string(event).map_err(io::Error::other)?;
    write!(out, "data: {json}\n\n")
}

fn invalid(reason: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
