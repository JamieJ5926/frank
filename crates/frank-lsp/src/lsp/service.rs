use super::navigation;
use super::pool::{self, Slot};
use super::transport::{LspError, ServerStatus, Transport, lock, try_lock};
use anyhow::{Context, anyhow, bail};
use frank_settings::lsp::{LspServer, LspSettings};
use globset::{GlobBuilder, GlobMatcher};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const SETTLE_POLL: Duration = Duration::from_millis(500);
/// The pause between two looks at the errors a server pushes.
const PUSH_POLL: Duration = Duration::from_millis(100);
const CONTENT_MODIFIED: i32 = -32801;
const METHOD_NOT_FOUND: i32 = -32601;
/// The protocol's DiagnosticSeverity of an error.
const ERROR_SEVERITY: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Definition,
    References,
    Hover,
    Symbols,
    Diagnostics,
    Rename,
    WorkspaceSymbols,
}

impl Action {
    fn method(self) -> &'static str {
        match self {
            Self::Definition => "textDocument/definition",
            Self::References => "textDocument/references",
            Self::Hover => "textDocument/hover",
            Self::Symbols => "textDocument/documentSymbol",
            Self::Diagnostics => "textDocument/diagnostic",
            Self::Rename => "textDocument/rename",
            Self::WorkspaceSymbols => "workspace/symbol",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Location {
    pub path: String,
    pub line: u32,
    pub column: u32,
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.path, self.line, self.column)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolRow {
    pub depth: usize,
    pub at: Location,
    pub kind: &'static str,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Locations(Vec<Location>),
    Hover(String),
    Symbols(Vec<SymbolRow>),
    Raw(Value),
}

/// One error of a diagnostics answer; line and column are one-based.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub line: u32,
    pub column: u32,
    pub message: String,
}

/// Error answer for one file.
pub struct FileErrors {
    /// Relative to the working directory inside it, absolute outside.
    pub path: String,
    /// The text the server answered for.
    pub text: String,
    pub errors: Vec<Problem>,
    /// The text of the last different version of the file the server answered for, and its errors then.
    pub before: Option<(String, Vec<Problem>)>,
}

/// What one ask about a file's errors came to.
enum Asked {
    Answered(FileErrors),
    /// The server pushes its errors, and those for the current text are not settled yet.
    Later,
}

/// The errors in a list of protocol diagnostics; None when `items` is not a list.
pub(super) fn problems(items: &Value) -> Option<Vec<Problem>> {
    let one_based =
        |value: &Value| -> Option<u32> { u32::try_from(value.as_u64()?).ok()?.checked_add(1) };
    Some(
        items
            .as_array()?
            .iter()
            .filter(|item| item["severity"].as_u64() == Some(ERROR_SEVERITY))
            .filter_map(|item| {
                let start = &item["range"]["start"];
                Some(Problem {
                    line: one_based(&start["line"])?,
                    column: one_based(&start["character"])?,
                    message: item["message"].as_str()?.to_owned(),
                })
            })
            .collect(),
    )
}

pub struct LspService {
    root: PathBuf,
    request_timeout: Duration,
    startup_wait: Duration,
    ready_wait: Duration,
    max_payload: usize,
    idle_stop: Duration,
    servers: Vec<Server>,
}

struct Server {
    key: String,
    program: String,
    args: Vec<String>,
    /// The argv the pool keys this server by.
    command: Vec<String>,
    globs: Vec<Pattern>,
    /// Sent as `initializationOptions` in the `initialize` request, when the row sets it.
    initialization_options: Option<Value>,
    /// Whether an edit of one of its files starts it.
    start_on_edit: bool,
    /// One slot per checkout root. Each is taken on the first use for that root, not when the tool
    /// set is built: a tool set that never calls this server holds no slot, so it cannot keep a
    /// server alive after the lane that started it ends.
    slots: Mutex<HashMap<PathBuf, Arc<Mutex<Slot>>>>,
}

#[derive(Clone)]
struct Pattern {
    matcher: GlobMatcher,
    file_name_only: bool,
}

/// The compiled patterns by glob text. A glob compiles to the same matcher every time, and compiling
/// it was most of the cost of building the `lsp` tool, which every lane build pays.
static COMPILED: Mutex<BTreeMap<String, Pattern>> = Mutex::new(BTreeMap::new());

impl Pattern {
    fn new(glob: &str) -> Result<Self, globset::Error> {
        if let Some(compiled) = lock(&COMPILED).get(glob) {
            return Ok(compiled.clone());
        }
        let matcher = GlobBuilder::new(glob)
            .literal_separator(true)
            .build()?
            .compile_matcher();
        let pattern = Self {
            matcher,
            file_name_only: !glob.contains('/'),
        };
        lock(&COMPILED).insert(glob.to_owned(), pattern.clone());
        Ok(pattern)
    }

    fn matches(&self, relative: &Path) -> bool {
        if self.file_name_only {
            relative
                .file_name()
                .is_some_and(|name| self.matcher.is_match(name))
        } else {
            self.matcher.is_match(relative)
        }
    }
}

impl Server {
    fn new(key: &str, server: &LspServer) -> anyhow::Result<Self> {
        let (program, args) = match server.command.split_first() {
            Some((program, args)) if !program.is_empty() => (program.clone(), args.to_vec()),
            _ => bail!("lsp.servers.{key}.command must name a program"),
        };
        let globs = server
            .globs
            .iter()
            .map(|glob| {
                Pattern::new(glob)
                    .with_context(|| format!("lsp.servers.{key}.globs: invalid glob `{glob}`"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Self {
            key: key.to_owned(),
            program,
            args,
            globs,
            command: server.command.clone(),
            initialization_options: server.initialization_options.clone(),
            start_on_edit: server.start_on_edit,
            slots: Mutex::default(),
        })
    }
}

pub(super) struct Session {
    transport: Transport,
    documents: HashMap<PathBuf, Document>,
    settle_until: Instant,
    /// Whether it may answer pull diagnostics; false once it refused the method.
    pulls: bool,
}

struct Document {
    version: i64,
    text: String,
    /// The last diagnostics answer for `text`.
    errors: Option<Vec<Problem>>,
    /// An earlier text that was answered for, and its errors.
    before: Option<(String, Vec<Problem>)>,
}

impl Session {
    fn start(
        server: &Server,
        root: &Path,
        startup_wait: Duration,
        request_timeout: Duration,
        poll: Duration,
        stop: &AtomicBool,
        max_payload: usize,
    ) -> anyhow::Result<Self> {
        let transport = Transport::spawn(&server.program, &server.args, root, max_payload)
            .with_context(|| format!("failed to start language server `{}`", server.program))?;
        let uri = navigation::file_uri(root);
        let mut initialize = json!({
            "processId": std::process::id(),
            "rootUri": uri,
            "workspaceFolders": [{"uri": uri, "name": root.display().to_string()}],
            "capabilities": {
                "experimental": {"serverStatusNotification": true},
                "textDocument": {
                    "synchronization": {},
                    "definition": {"linkSupport": true},
                    "references": {},
                    "hover": {"contentFormat": ["markdown", "plaintext"]},
                    "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
                    // typescript-language-server pushes nothing to a client that does not name this.
                    "publishDiagnostics": {"versionSupport": true}
                }
            }
        });
        if let Some(options) = &server.initialization_options {
            initialize["initializationOptions"] = options.clone();
        }
        transport
            .request("initialize", initialize, request_timeout, poll, stop)
            .with_context(|| format!("initializing language server `{}`", server.program))?;
        transport
            .notify("initialized", json!({}))
            .with_context(|| format!("initializing language server `{}`", server.program))?;
        Ok(Self {
            transport,
            documents: HashMap::new(),
            settle_until: Instant::now() + startup_wait,
            pulls: true,
        })
    }

    fn sync_document(
        &mut self,
        path: &Path,
        language_id: &str,
        text: &str,
    ) -> Result<(), LspError> {
        let version = match self.documents.get(path) {
            Some(document) if document.text == text => return Ok(()),
            Some(document) => document.version + 1,
            None => 1,
        };
        let uri = navigation::file_uri(path);
        self.transport.expect_pushes(path, version);
        if version == 1 {
            self.transport.notify(
                "textDocument/didOpen",
                json!({"textDocument": {"uri": uri, "languageId": language_id, "version": version, "text": text}}),
            )?;
        } else {
            self.transport.notify(
                "textDocument/didChange",
                json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": [{"text": text}]}),
            )?;
        }
        // Only after the notify, so a failed one leaves the entry at the text last sent.
        let before = match self.documents.remove(path) {
            Some(Document {
                text,
                errors: Some(errors),
                ..
            }) => Some((text, errors)),
            Some(document) => document.before,
            None => None,
        };
        self.documents.insert(
            path.to_path_buf(),
            Document {
                version,
                text: text.to_owned(),
                errors: None,
                before,
            },
        );
        Ok(())
    }

    /// The errors the server has for the text of `path` last sent: pulled where it answers that, else
    /// pushed. None when they are pushed and not settled yet.
    fn current_errors(
        &mut self,
        path: &Path,
        clean_wait: Duration,
        until: Instant,
        stop: &AtomicBool,
    ) -> Result<Option<Vec<Problem>>, LspError> {
        if self.pulls {
            let params = json!({"textDocument": {"uri": navigation::file_uri(path)}});
            let left = until.saturating_duration_since(Instant::now());
            let method = Action::Diagnostics.method();
            match self.settled(method, &params, left, left, until, stop) {
                Ok(reply) => {
                    return problems(&reply["items"])
                        .map(Some)
                        .ok_or_else(|| LspError::Protocol {
                            code: None,
                            message: "the diagnostics answer has no items".to_owned(),
                        });
                }
                Err(LspError::Protocol {
                    code: Some(METHOD_NOT_FOUND),
                    ..
                }) => self.pulls = false,
                Err(error) => return Err(error),
            }
        }
        self.transport.pushed_errors(path, clean_wait)
    }

    /// Keeps a diagnostics answer on the document. An answer from a loading server is not trusted.
    fn record_errors(&mut self, path: &Path, errors: Option<Vec<Problem>>) -> Option<&Document> {
        if self.transport.server_status() == ServerStatus::Busy {
            return None;
        }
        let document = self.documents.get_mut(path)?;
        document.errors = errors;
        Some(document)
    }

    // The whole call - admission, each ask and the retry sleep - is bounded by `ready_wait`, as
    // the absolute `ready_until`. An ask sent to a quiescent server gets all the time left, as one
    // ask: a first answer can still take longer than one request timeout, and an abandoned ask is
    // not cancelled, so repeats would pile up. Any other ask gets one request timeout, and is asked
    // again if it times out while the server is busy or after it became quiescent. Null or empty
    // answers are retried while the server is busy, and once when it changed status in flight,
    // since they can predate readiness. A server that never reports status gets one request
    // timeout per ask. `stop` ends the loop as soon as the caller gives up.
    fn settled(
        &self,
        method: &str,
        params: &Value,
        timeout: Duration,
        ready_wait: Duration,
        ready_until: Instant,
        stop: &AtomicBool,
    ) -> Result<Value, LspError> {
        let mut was_busy = false;
        loop {
            // Checked before every ask, so a cancelled call issues no further query.
            if stop.load(Ordering::Relaxed) {
                return Err(LspError::Cancelled);
            }
            let left = ready_until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(LspError::Loading(ready_wait));
            }
            // Read before the status, so a change after that read is always counted.
            let changes = self.transport.status_changes();
            let ask_timeout = if self.transport.server_status() == ServerStatus::Quiescent {
                left
            } else {
                timeout.min(left)
            };
            let result =
                self.transport
                    .request(method, params.clone(), ask_timeout, SETTLE_POLL, stop);
            if stop.load(Ordering::Relaxed) {
                return result;
            }
            // An ask that had all the time left and ran out of it is the bound being reached.
            if ask_timeout == left && matches!(&result, Err(LspError::Timeout)) {
                return Err(LspError::Loading(ready_wait));
            }
            let status = self.transport.server_status();
            let retry = match &result {
                Ok(Value::Null) => true,
                Ok(Value::Array(items)) => items.is_empty(),
                Err(LspError::Protocol {
                    code: Some(CONTENT_MODIFIED),
                    ..
                }) => true,
                Err(LspError::Timeout) => status != ServerStatus::Unknown,
                _ => false,
            };
            if !retry {
                return result;
            }
            let now = Instant::now();
            match status {
                ServerStatus::Busy if now < ready_until => {}
                // An empty reply can predate the server finishing: it was in flight when the server
                // changed status, or the last reply arrived while it was busy, so ask once more.
                ServerStatus::Quiescent
                    if was_busy || self.transport.status_changes() != changes => {}
                ServerStatus::Busy => return Err(LspError::Loading(ready_wait)),
                ServerStatus::Quiescent => return result,
                ServerStatus::Unknown if now < self.settle_until => {}
                ServerStatus::Unknown => return result,
            }
            was_busy = status == ServerStatus::Busy;
            let pause = SETTLE_POLL.min(ready_until.saturating_duration_since(Instant::now()));
            thread::sleep(pause);
        }
    }
}

impl LspService {
    pub fn new(cwd: &Path, settings: &LspSettings) -> anyhow::Result<Self> {
        let root = cwd
            .canonicalize()
            .with_context(|| format!("resolving working directory {}", cwd.display()))?;
        let servers = settings
            .servers
            .iter()
            .map(|(key, server)| Server::new(key, server))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Self {
            root,
            request_timeout: Duration::from_millis(settings.request_timeout_ms.max(1)),
            startup_wait: Duration::from_millis(settings.startup_wait_ms.max(1)),
            ready_wait: Duration::from_millis(settings.ready_wait_ms.max(1)),
            max_payload: settings.max_payload_bytes,
            idle_stop: Duration::from_secs(settings.idle_stop_secs),
            servers,
        })
    }

    pub fn execute(
        &self,
        action: Action,
        file: &str,
        symbol: Option<&str>,
        line: Option<u32>,
        column: Option<u32>,
        extra: (Option<&str>, Option<&str>),
        stop: &AtomicBool,
    ) -> anyhow::Result<Answer> {
        let (path, root) = self.resolve_file(file)?;
        let server = self.server_for(&path, &root)?;
        let text = fs::read_to_string(&path).with_context(|| format!("reading {file}"))?;
        let position = match action {
            Action::Symbols | Action::Diagnostics | Action::WorkspaceSymbols => None,
            _ => Some(resolve_position(&text, file, symbol, line, column)?),
        };
        let mut params = json!({"textDocument": {"uri": navigation::file_uri(&path)}});
        if let Some((line, character)) = position {
            params["position"] = json!({"line": line, "character": character});
        }
        if action == Action::References {
            params["context"] = json!({"includeDeclaration": true});
        }
        if action == Action::Rename {
            params["newName"] = json!(extra.1.ok_or_else(|| anyhow!("rename needs new_name"))?);
        }
        if action == Action::WorkspaceSymbols {
            params =
                json!({"query": extra.0.ok_or_else(|| anyhow!("workspace symbols needs query"))?});
        }
        let value =
            self.round_trip(server, &root, &path, &text, action.method(), &params, stop)?;
        Ok(match action {
            Action::Definition | Action::References => {
                Answer::Locations(navigation::locations(&value, &self.root))
            }
            Action::Hover => Answer::Hover(navigation::hover_text(&value)),
            Action::Diagnostics | Action::Rename | Action::WorkspaceSymbols => Answer::Raw(value),
            Action::Symbols => Answer::Symbols(navigation::symbol_rows(&value, &path, &self.root)),
        })
    }

    /// Whether an edit of `file` starts its server (`startOnEdit`).
    pub fn starts_on_edit(&self, file: &str) -> bool {
        self.edit_target(file).is_some()
    }

    /// The canonical path of `file`, its root and its server, when that server is one an edit starts.
    fn edit_target(&self, file: &str) -> Option<(PathBuf, PathBuf, &Server)> {
        let (path, root) = self.resolve_file(file).ok()?;
        let server = self.server_for(&path, &root).ok()?;
        server.start_on_edit.then_some((path, root, server))
    }

    /// Starts the server of `file` when an edit starts it and it is not running, and sends it the file's
    /// text, so its analysis is under way before the first question. Says nothing when it cannot start:
    /// the program may not be installed.
    pub fn start_for_edit(&self, file: &str, stop: &AtomicBool) {
        let Some((path, root, server)) = self.edit_target(file) else {
            return;
        };
        let shared = self.slot(server, &root);
        // A held lock means another call is starting the server or using it.
        let Some(mut slot) = try_lock(&shared) else {
            return;
        };
        // Read under the lock, so a slower thread cannot send an older text after a newer one.
        let Ok(text) = fs::read_to_string(&path) else {
            return;
        };
        let language_id = language_id_for(&server.key, &path);
        if let Some(session) = slot.session.as_mut() {
            if session.sync_document(&path, &language_id, &text).is_err() {
                slot.session = None;
            }
            return;
        }
        let Ok(mut session) = Session::start(
            server,
            &root,
            self.startup_wait,
            self.request_timeout,
            SETTLE_POLL,
            stop,
            self.max_payload,
        ) else {
            return;
        };
        if session.sync_document(&path, &language_id, &text).is_err() {
            return;
        }
        slot.session = Some(session);
        slot.last_used = Instant::now();
        slot.idle_stop = self.idle_stop;
        pool::arm(&shared, &mut slot);
    }

    /// Asks the running servers about `files` and hands `tell` each file's answer: None when no running
    /// server covers the file or it gave no usable answer in time. `open` is called just before the first
    /// ask about a file and returns its deadline. A file whose pushed errors are not settled is looked at
    /// again after the others, with its server free for other calls meanwhile. Ends early when `tell`
    /// returns false. Never starts a server, and leaves its idle time alone.
    pub fn running_errors<'a>(
        &self,
        files: impl Iterator<Item = &'a Path>,
        stop: &AtomicBool,
        mut open: impl FnMut(&str) -> Instant,
        mut tell: impl FnMut(&'a Path, Option<FileErrors>) -> bool,
    ) {
        let mut waiting: Vec<(&'a Path, Option<Instant>)> =
            files.map(|path| (path, None)).collect();
        loop {
            let mut later = Vec::new();
            for (path, until) in waiting {
                let file = path.to_string_lossy();
                let until = until.unwrap_or_else(|| open(&file));
                let answer = match self.ask_errors(&file, until, stop) {
                    Some(Asked::Answered(answer)) => Some(answer),
                    None => None,
                    Some(Asked::Later) => {
                        later.push((path, Some(until)));
                        continue;
                    }
                };
                if !tell(path, answer) {
                    return;
                }
            }
            if later.is_empty() {
                return;
            }
            waiting = later;
            thread::sleep(PUSH_POLL);
        }
    }

    /// One ask about `file`; None when there is no answer to wait for.
    fn ask_errors(&self, file: &str, until: Instant, stop: &AtomicBool) -> Option<Asked> {
        let (path, root) = self.resolve_file(file).ok()?;
        let server = self.server_for(&path, &root).ok()?;
        let shared = pool::running(
            &root,
            &server.key,
            &server.command,
            server.initialization_options.as_ref().map(Value::to_string),
            self.max_payload,
        )?;
        let mut slot = loop {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            if let Some(slot) = try_lock(&shared) {
                break slot;
            }
            thread::sleep(SETTLE_POLL.min(left));
        };
        let session = slot.session.as_mut()?;
        let text = fs::read_to_string(&path).ok()?;
        let result = session
            .sync_document(&path, &language_id_for(&server.key, &path), &text)
            .and_then(|()| session.current_errors(&path, self.startup_wait, until, stop));
        match result {
            Ok(None) => Some(Asked::Later),
            Ok(errors) => {
                let document = session.record_errors(&path, errors)?;
                Some(Asked::Answered(FileErrors {
                    path: navigation::display_path(&path, &self.root),
                    errors: document.errors.clone()?,
                    before: document.before.clone(),
                    text,
                }))
            }
            Err(error) => {
                if error.is_fatal() {
                    slot.session = None;
                }
                None
            }
        }
    }

    /// The canonical path of `file` and the root whose server answers for it: the working
    /// directory, or for a file outside it the root of the git checkout that holds it.
    fn resolve_file(&self, file: &str) -> anyhow::Result<(PathBuf, PathBuf)> {
        let resolved = self
            .root
            .join(file)
            .canonicalize()
            .with_context(|| format!("{file} does not exist"))?;
        if !resolved.is_file() {
            bail!("{file} is not a file");
        }
        let root = if resolved.starts_with(&self.root) {
            self.root.clone()
        } else {
            resolved
                .ancestors()
                .skip(1)
                .find(|dir| dir.join(".git").exists())
                .ok_or_else(|| {
                    anyhow!("{file} is outside the workspace and in no git checkout")
                })?
                .to_path_buf()
        };
        Ok((resolved, root))
    }

    fn server_for(&self, path: &Path, root: &Path) -> anyhow::Result<&Server> {
        let relative = path.strip_prefix(root).unwrap_or(path);
        self.servers
            .iter()
            .find(|server| server.globs.iter().any(|glob| glob.matches(relative)))
            .ok_or_else(|| {
                let covered = self
                    .servers
                    .iter()
                    .flat_map(|server| server.globs.iter().map(|glob| glob.matcher.glob().glob()))
                    .collect::<Vec<_>>()
                    .join(", ");
                anyhow!(
                    "no language server matches {}; servers cover {covered}",
                    relative.display()
                )
            })
    }

    /// The slot of `server` for `root`, held by this service from its first use on. The map lock ends
    /// with the call: waiting for one checkout's slot must not block a call to another.
    fn slot(&self, server: &Server, root: &Path) -> Arc<Mutex<Slot>> {
        Arc::clone(
            lock(&server.slots)
                .entry(root.to_path_buf())
                .or_insert_with(|| {
                    pool::shared(
                        root,
                        &server.key,
                        &server.command,
                        server.initialization_options.as_ref().map(Value::to_string),
                        self.max_payload,
                    )
                }),
        )
    }

    fn round_trip(
        &self,
        server: &Server,
        root: &Path,
        path: &Path,
        text: &str,
        method: &str,
        params: &Value,
        stop: &AtomicBool,
    ) -> anyhow::Result<Value> {
        let ready_until = Instant::now() + self.ready_wait;
        let language_id = language_id_for(&server.key, path);
        let shared = self.slot(server, root);
        // Admission is part of the call's budget: the slot is shared with every other live holder,
        // so a call that cannot reach the server inside `ready_wait` reports the bound instead of
        // queueing past it, and a call whose caller gave up stops waiting.
        let mut slot = loop {
            if stop.load(Ordering::Relaxed) {
                return Err(anyhow::Error::from(LspError::Cancelled));
            }
            let left = ready_until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(anyhow::Error::from(LspError::Loading(self.ready_wait)));
            }
            if let Some(slot) = try_lock(&shared) {
                break slot;
            }
            thread::sleep(SETTLE_POLL.min(left));
        };
        slot.idle_stop = self.idle_stop;
        // Armed on every call: idle_stop can differ between sessions that share this slot.
        pool::arm(&shared, &mut slot);
        let mut session = match slot.session.take() {
            Some(session) => session,
            None => Session::start(
                server,
                root,
                self.startup_wait,
                self.request_timeout
                    .min(ready_until.saturating_duration_since(Instant::now())),
                SETTLE_POLL,
                stop,
                self.max_payload,
            )?,
        };
        let result = session
            .sync_document(path, &language_id, text)
            .and_then(|()| {
                session.settled(
                    method,
                    params,
                    self.request_timeout,
                    self.ready_wait,
                    ready_until,
                    stop,
                )
            });
        slot.last_used = Instant::now();
        match result {
            Ok(value) => {
                if method == Action::Diagnostics.method() {
                    session.record_errors(path, problems(&value["items"]));
                }
                slot.session = Some(session);
                Ok(value)
            }
            Err(error) if error.is_fatal() => Err(anyhow::Error::from(error).context(format!(
                "language server `{}` stopped; it restarts on the next request",
                server.program
            ))),
            Err(error) => {
                slot.session = Some(session);
                Err(anyhow::Error::from(error))
            }
        }
    }
}

fn language_id_for(key: &str, path: &Path) -> String {
    if key == "typescript" && path.extension().is_some_and(|extension| extension == "tsx") {
        "typescriptreact".to_owned()
    } else {
        key.to_owned()
    }
}

fn resolve_position(
    text: &str,
    file: &str,
    symbol: Option<&str>,
    line: Option<u32>,
    column: Option<u32>,
) -> anyhow::Result<(u32, u32)> {
    match (symbol, line, column) {
        // A position is exact and a symbol name is a lookup, so line and column win when both come.
        (_, Some(line), Some(column)) => {
            if line == 0 || column == 0 {
                bail!("line and column are one-based");
            }
            if line as usize > text.lines().count() {
                bail!("line {line} is past the end of {file}");
            }
            let target_line = text.lines().nth((line - 1) as usize).unwrap_or_default();
            let len = target_line.encode_utf16().count();
            if column as usize > len + 1 {
                bail!("column {column} is past the end of line {line} in {file} (line length {len})");
            }
            Ok((line - 1, column - 1))
        }
        (_, Some(_), None) => bail!("column is missing; line and column must be given together"),
        (_, None, Some(_)) => bail!("line is missing; line and column must be given together"),
        (Some(symbol), None, None) => {
            let target = navigation::parse_symbol_target(symbol)
                .map_err(|reason| anyhow!("symbol `{symbol}`: {reason}"))?;
            navigation::symbol_position(text, &target).ok_or_else(|| {
                anyhow!(
                    "symbol `{}` occurrence {} not found in {file}",
                    target.symbol,
                    target.occurrence
                )
            })
        }
        (None, None, None) => bail!("a position action needs a symbol, or a line and column"),
    }
}
