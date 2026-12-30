//! The web portal: one page, its JSON reads and actions, and its live stream. Each tab is a module
//! that exports `pub const TAB: Tab`; `TABS` lists them. The routes are answered here through
//! `Site`, and the HTTP half stays in `frank_rpc::panel`.

pub mod agents;
pub mod calls;
pub mod chat;
mod chat_lines;
pub mod contributions;
pub mod costs;
pub mod daemon;
pub mod events;
pub mod feed_posts;
pub mod hillclimb;
pub mod home;
pub mod machines;
pub mod models;
pub mod phone;
pub mod plan;
pub mod posts;
pub mod research;
pub mod runbooks;
pub mod search;
pub mod settings_page;
pub mod shape;
pub mod sign_in;
pub mod thread;
pub mod today;
pub mod tries;
pub mod votes;
mod words;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context;
use frank_machine::process_log;
use frank_rpc::panel as http;
use frank_rpc::panel::wire::PanelState;
use frank_rpc::panel::{Method, Request, Site};
use serde_json::{Map, Value, json};

use crate::settings::{PanelSettings, Settings};
use crate::tabs::portal::projects::ProjectNotes;
use crate::tabs::portal_theme;
use daemon::DaemonLink;
use events::{Changes, FeedCell};
use shape::Project;

const JSON_TYPE: &str = "application/json; charset=utf-8";
const PAGE_POLICY: &str = "default-src 'self'; img-src 'self' data: blob:; style-src 'self' 'unsafe-inline'; frame-ancestors 'none'";

pub struct Portal {
    pub daemon: DaemonLink,
    pub feed: FeedCell,
    pub agent_dir: PathBuf,
    /// `<agent dir>/portal/`, mode 0700. Each owner keeps its own file here.
    pub store: PathBuf,
    pub settings: PortalSettings,
    /// The address the HTTP server actually bound, published once it is listening.
    pub bound_listen: BoundListen,
    pub changes: Changes,
    pub devices: sign_in::Devices,
    /// Each project's notes facts by folder, with when they were read. See `shape::projects`.
    pub notes: Mutex<BTreeMap<String, (ProjectNotes, Instant)>>,
    /// The POST requests being answered now. A re-exec waits for them, so an answer is not cut off.
    pub posting: AtomicUsize,
}

/// The address the HTTP server bound, published once it is listening. The accept thread starts
/// before `PanelServer::start` returns, so a request can arrive first; reading waits for it.
pub struct BoundListen {
    state: Mutex<Option<Option<SocketAddr>>>,
    changed: Condvar,
}

impl BoundListen {
    fn new() -> Self {
        Self {
            state: Mutex::new(None),
            changed: Condvar::new(),
        }
    }

    /// Publishes the bound address, or `None` when it could not be read.
    pub fn publish(&self, addr: Option<SocketAddr>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        *state = Some(addr);
        self.changed.notify_all();
    }

    /// Waits for publication, then returns the bound address.
    pub fn get(&self) -> Option<SocketAddr> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while state.is_none() {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        (*state).flatten()
    }
}

/// One POST being answered: counted in `Portal::posting` until it is dropped.
pub struct Posting<'a>(&'a AtomicUsize);

impl Drop for Posting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The settings the portal reads: the `[panel]` keys, `chat.newTabCommand` and the knowledge base folder.
#[derive(Debug, Clone, PartialEq)]
pub struct PortalSettings {
    pub undo_secs: u64,
    pub sign_in_minutes: u64,
    pub plan_files: Vec<String>,
    pub phone: bool,
    pub listen: String,
    pub allowed_hosts: Vec<String>,
    pub sample_ms: u64,
    pub new_tab_command: Vec<String>,
    pub kb_dir: Option<PathBuf>,
    /// `lanes.workspaceDir`: the lane worktrees' folder, relative to the agent folder; empty means `lanes` under it.
    pub lanes_dir: String,
    pub panel: PanelSettings,
}

/// A read's request: the project, the id and every query value, percent-decoded.
pub struct Ask<'a> {
    pub project: Option<&'a str>,
    pub id: Option<&'a str>,
    pub query: &'a BTreeMap<String, String>,
    pub cancel: Arc<AtomicBool>,
}

/// An action's request: the JSON body and the name of the device that sent it.
pub struct Say<'a> {
    pub body: &'a Value,
    pub device: &'a str,
}

pub enum Reply {
    Json(Value),
    Bytes { kind: &'static str, data: Vec<u8> },
}

/// Why a request is refused. The text is shown to him as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// 400
    Bad(String),
    /// 404
    Missing(String),
    /// 503
    Down(String),
}

/// One search result.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub kind: &'static str,
    pub title: String,
    pub sub: String,
    pub link: String,
}

/// One tab or feature. Every module exports `pub const TAB: Tab` and nothing else is needed to plug in.
pub struct Tab {
    /// `GET /api/<name>`
    pub name: &'static str,
    pub read: Option<fn(&Portal, &Ask<'_>) -> Result<Reply, Refusal>>,
    pub acts: &'static [(
        &'static str,
        fn(&Portal, &Say<'_>) -> Result<Value, Refusal>,
    )],
    /// Live rows; the stream diffs them per page.
    pub rows: Option<fn(&Portal, &PanelState) -> Vec<(String, Value)>>,
    /// The short answer beside the tab's name.
    pub line: Option<fn(&Portal, &Project) -> String>,
    pub find: Option<fn(&Portal, &str) -> Vec<Hit>>,
    /// A background thread, if the tab needs one.
    pub start: Option<fn(&Arc<Portal>)>,
}

pub const TABS: &[Tab] = &[
    home::TAB,
    home::PROJECTS,
    sign_in::TAB,
    calls::TAB,
    posts::TAB,
    thread::TAB,
    plan::TAB,
    chat::TAB,
    agents::TAB,
    costs::TAB,
    hillclimb::TAB,
    runbooks::TAB,
    machines::TAB,
    models::TAB,
    settings_page::TAB,
    phone::TAB,
    search::TAB,
    votes::TAB,
    research::TAB,
    tries::TAB,
    contributions::TAB,
];

impl Portal {
    /// What the open pages ask for after the colon in `show=<tab>:<x>`.
    pub fn shown(&self, tab: &str) -> Vec<String> {
        self.feed.shown(tab)
    }

    /// Counts a POST that is being answered until the returned guard is dropped.
    pub fn begin_post(&self) -> Posting<'_> {
        self.posting.fetch_add(1, Ordering::SeqCst);
        Posting(&self.posting)
    }

    /// Replaces `store/<name>` with `bytes`, owner-only and durable.
    pub fn save(&self, name: &str, bytes: &[u8]) -> Result<(), Refusal> {
        http::durable_write_private(&self.store.join(name), bytes).map_err(|_| {
            Refusal::Down("Frank could not save that in the portal's folder.".to_owned())
        })
    }
}

/// Builds the portal from the loaded settings. The store folder is made here, 0700.
pub fn open(agent_dir: &Path, socket: PathBuf, settings: &Settings) -> anyhow::Result<Arc<Portal>> {
    let panel = &settings.panel;
    let store = agent_dir.join("portal");
    http::create_dir_all_private(&store)
        .with_context(|| format!("creating {}", store.display()))?;
    let devices = sign_in::Devices::open(&store);
    let (feed, changes) = events::cells();
    Ok(Arc::new(Portal {
        daemon: DaemonLink::new(socket, Duration::from_secs(panel.write_timeout_secs)),
        feed,
        agent_dir: agent_dir.to_path_buf(),
        store,
        settings: PortalSettings {
            undo_secs: panel.undo_secs,
            sign_in_minutes: panel.sign_in_minutes,
            plan_files: panel.plan_files.clone(),
            phone: panel.phone,
            listen: panel.listen.clone(),
            allowed_hosts: panel.allowed_hosts.clone(),
            sample_ms: panel.sample_ms,
            new_tab_command: settings.chat.new_tab_command.clone(),
            kb_dir: settings.kb.folder(),
            lanes_dir: settings.lanes.workspace_dir.clone(),
            panel: panel.clone(),
        },
        bound_listen: BoundListen::new(),
        changes,
        devices,
        notes: Mutex::new(BTreeMap::new()),
        posting: AtomicUsize::new(0),
    }))
}

/// The portal as the HTTP server's site. A live stream outlives its request, so the site holds the
/// portal in an `Arc`.
struct Front(Arc<Portal>);

/// The portal's routes, for `ServeOptions.site`.
pub fn site(portal: &Arc<Portal>) -> Arc<dyn Site> {
    Arc::new(Front(Arc::clone(portal)))
}

impl Site for Front {
    fn stop(&self, request: &Request) -> Option<http::Reply> {
        sign_in::stop(&self.0, request)
    }

    fn watches_disconnect(&self, request: &Request) -> bool {
        request.method == Method::Get
            && request.path == "/api/costs"
            && request.query("span").is_some()
            && request.header("x-frank-cancel") == Some("1")
    }

    fn answer(&self, request: &Request) -> Option<http::Reply> {
        route(&self.0, request)
    }
}

fn route(portal: &Arc<Portal>, request: &Request) -> Option<http::Reply> {
    let path = request.path.as_str();
    match (&request.method, path) {
        (Method::Get, "/") => Some(index(portal)),
        (Method::Get, "/api/events") => Some(events::stream(portal, request)),
        (Method::Get, _) => {
            if let Some(name) = path.strip_prefix("/portal/") {
                return plain(name).then(|| shipped(name));
            }
            read(portal, path.strip_prefix("/api/")?, request)
        }
        (Method::Post, "/api/sign-in") => {
            let _posting = portal.begin_post();
            Some(sign_in::sign_in(portal, request))
        }
        (Method::Post, "/api/do") => {
            let _posting = portal.begin_post();
            Some(act(portal, request))
        }
        _ => None,
    }
}

/// The page itself, with its policy header.
fn page(name: &str) -> http::Reply {
    let mut reply = shipped(name);
    reply
        .headers
        .push(("Content-Security-Policy", PAGE_POLICY.to_owned()));
    reply
}

static THEME_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// The portal theme's generated stylesheet, or empty to keep the shipped one. Logs each
/// distinct resolve failure once.
fn theme_style(agent_dir: &Path) -> String {
    match portal_theme::resolve(agent_dir) {
        Ok(theme) => {
            *THEME_ERROR.lock().unwrap_or_else(PoisonError::into_inner) = None;
            theme.css
        }
        Err(error) => {
            let line = format!("frank-panel: portal theme: {error:#}");
            let mut last = THEME_ERROR.lock().unwrap_or_else(PoisonError::into_inner);
            if last.as_deref() != Some(line.as_str()) {
                let _ = process_log::write_line(&line);
                *last = Some(line);
            }
            String::new()
        }
    }
}

/// The index page with the resolved theme injected before `</head>`.
fn index(portal: &Portal) -> http::Reply {
    let mut reply = page("index.html");
    let css = theme_style(&portal.agent_dir);
    if css.is_empty() {
        return reply;
    }
    if let http::Body::Bytes(bytes) = &mut reply.body
        && let Ok(html) = std::str::from_utf8(bytes)
    {
        let tag = format!("<style id=\"theme\">{css}</style>");
        let themed = match html.rfind("</head>") {
            Some(at) => format!("{}{}{}", &html[..at], tag, &html[at..]),
            None => format!("{html}{tag}"),
        };
        *bytes = themed.into_bytes();
    }
    reply
}

/// A file of the portal's shipped assets, read from disk now. `shipped_bytes` reports a failed read as
/// text only, so every failure answers 404: the portal asks only for the files it ships.
fn shipped(name: &str) -> http::Reply {
    match http::shipped_bytes(&format!("panel/portal/{name}")) {
        Ok(bytes) => http::Reply {
            status: "200 OK",
            kind: kind(name),
            headers: vec![("Cache-Control", "no-cache".to_owned())],
            body: http::Body::Bytes(bytes),
        },
        Err(_) => http::Reply::text("404 Not Found", "not found"),
    }
}

/// A file name the page may ask for: letters, digits, `.`, `-` and `_`, and no leading dot.
fn plain(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn kind(name: &str) -> &'static str {
    match name.rsplit_once('.').map(|(_, extension)| extension) {
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("webmanifest") => "application/manifest+json",
        Some("html") => "text/html; charset=utf-8",
        Some("png") => "image/png",
        Some("jpg") => "image/jpeg",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

/// `GET /api/<name>[/<id>[/<path...>]]`: that tab's `read`. The id is `Ask::id`, and the path after
/// it is the query value `file`.
fn read(portal: &Arc<Portal>, rest: &str, request: &Request) -> Option<http::Reply> {
    let mut parts = rest.splitn(3, '/');
    let name = parts.next()?;
    let id = parts.next().or_else(|| request.query("id"));
    let tab = TABS
        .iter()
        .find(|tab| tab.name == name && tab.read.is_some())?;
    let reader = tab.read?;
    let mut query: BTreeMap<String, String> = request.query.iter().cloned().collect();
    if let Some(file) = parts.next() {
        query.insert("file".to_owned(), file.to_owned());
    }
    let ask = Ask {
        project: request.query("project"),
        id,
        query: &query,
        cancel: request.cancel_token(),
    };
    let reply = reader(portal, &ask);
    // The page now holds a document at least this new: no stream may send rows older than it.
    portal.feed.mark_loaded();
    Some(match reply {
        Ok(Reply::Json(value)) => http::Reply::json(&value),
        Ok(Reply::Bytes { kind, data }) => sandboxed(http::Reply::bytes(kind, data)),
        Err(refusal) => refusal_reply(refusal),
    })
}

/// Reports hold HTML that agents wrote, so bytes never run as this page.
fn sandboxed(mut reply: http::Reply) -> http::Reply {
    reply.headers.push((
        "Content-Security-Policy",
        "sandbox allow-scripts".to_owned(),
    ));
    reply
        .headers
        .push(("X-Content-Type-Options", "nosniff".to_owned()));
    reply
}

/// `POST /api/do`: the action named by `do`, answered with its object and `ok: true`.
fn act(portal: &Arc<Portal>, request: &Request) -> http::Reply {
    let body: Value = match serde_json::from_slice(&request.body) {
        Ok(body) => body,
        Err(_) => {
            return refusal_reply(Refusal::Bad(
                "Frank could not read that request.".to_owned(),
            ));
        }
    };
    let Some(name) = body.get("do").and_then(Value::as_str) else {
        return refusal_reply(Refusal::Bad("The request names no action.".to_owned()));
    };
    let Some((_, run)) = TABS
        .iter()
        .flat_map(|tab| tab.acts)
        .find(|(act, _)| *act == name)
    else {
        return refusal_reply(Refusal::Missing("Frank has no such action.".to_owned()));
    };
    let device = sign_in::device_name(portal, request);
    let say = Say {
        body: &body,
        device: &device,
    };
    match run(portal, &say) {
        Ok(value) => {
            let mut answer = match value {
                Value::Object(fields) => fields,
                _ => Map::new(),
            };
            answer.insert("ok".to_owned(), Value::Bool(true));
            http::Reply::json(&Value::Object(answer))
        }
        Err(refusal) => refusal_reply(refusal),
    }
}

/// The refusal as the page reads it: its status and `{"error": text}`.
fn refusal_reply(refusal: Refusal) -> http::Reply {
    let (status, text) = match refusal {
        Refusal::Bad(text) => ("400 Bad Request", text),
        Refusal::Missing(text) => ("404 Not Found", text),
        Refusal::Down(text) => ("503 Service Unavailable", text),
    };
    http::Reply {
        status,
        kind: JSON_TYPE,
        headers: vec![("Cache-Control", "no-cache".to_owned())],
        body: http::Body::Bytes(json!({ "error": text }).to_string().into_bytes()),
    }
}
