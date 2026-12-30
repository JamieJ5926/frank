use frank_proc::process_groups::{GroupGuard, Pgid};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::navigation;
use super::service::{Problem, problems};

const MAX_HEADER_LINE: usize = 8 * 1024;
/// How long pushed errors must stand before they are believed. A server can push the result of a check
/// it began before the last change, or its syntax errors before its type errors; the next push corrects it.
const PUSH_QUIET: Duration = Duration::from_secs(1);

/// What the server last reported in `experimental/serverStatus`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ServerStatus {
    Unknown,
    Busy,
    Quiescent,
}

#[derive(Debug)]
pub(super) enum LspError {
    Io(io::Error),
    Framing(String),
    Protocol { code: Option<i32>, message: String },
    ServerExit(Option<i32>),
    Timeout,
    /// The call got no answer within this long: the server was still busy, or admission or an ask
    /// ran out of time before any status was read.
    Loading(Duration),
    /// The caller gave up before the call finished.
    Cancelled,
}

/// A wait in the units that do not round it away: whole seconds, else milliseconds.
fn waited(wait: Duration) -> String {
    if wait.as_millis() >= 1000 && wait.as_millis() % 1000 == 0 {
        format!("{} s", wait.as_secs())
    } else {
        format!("{} ms", wait.as_millis())
    }
}

impl LspError {
    pub(super) fn is_fatal(&self) -> bool {
        matches!(self, Self::Io(_) | Self::Framing(_) | Self::ServerExit(_))
    }

    fn duplicate(&self) -> Self {
        match self {
            Self::Io(error) => Self::Io(io::Error::new(error.kind(), error.to_string())),
            Self::Framing(message) => Self::Framing(message.clone()),
            Self::Protocol { code, message } => Self::Protocol {
                code: *code,
                message: message.clone(),
            },
            Self::ServerExit(code) => Self::ServerExit(*code),
            Self::Timeout => Self::Timeout,
            Self::Loading(wait) => Self::Loading(*wait),
            Self::Cancelled => Self::Cancelled,
        }
    }
}

impl fmt::Display for LspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "language server I/O error: {error}"),
            Self::Framing(message) => write!(f, "language server framing error: {message}"),
            Self::Protocol {
                code: Some(code),
                message,
            } => write!(f, "language server error {code}: {message}"),
            Self::Protocol {
                code: None,
                message,
            } => write!(f, "language server error: {message}"),
            Self::ServerExit(Some(code)) => write!(f, "language server exited with status {code}"),
            Self::ServerExit(None) => f.write_str("language server exited"),
            Self::Timeout => f.write_str("language server request timed out"),
            Self::Loading(wait) => write!(
                f,
                "the language server is still loading: no answer after {}; ask again once it has loaded",
                waited(*wait)
            ),
            Self::Cancelled => f.write_str("the language server call was cancelled"),
        }
    }
}

impl std::error::Error for LspError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for LspError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

type Waiter = Sender<Result<Value, LspError>>;

/// What the server pushed for one open file.
struct Pushed {
    /// The version of the text last sent.
    version: i64,
    /// The newest errors pushed for that text.
    errors: Option<Vec<Problem>>,
    /// Whether the server has pushed anything for the file since it was opened.
    heard: bool,
    /// When the text last changed or errors last came.
    at: Instant,
}

struct State {
    next_id: u64,
    closed: bool,
    pending: HashMap<u64, Waiter>,
    status: ServerStatus,
    status_changes: u64,
    /// One entry per open file; a push for any other file is dropped.
    pushed: HashMap<PathBuf, Pushed>,
}

pub(super) struct Transport {
    // Unbounded so the reader thread never blocks on the writer; a reader blocked on a
    // full queue while the server blocks on our stdout would deadlock.
    frames: Sender<Vec<u8>>,
    state: Arc<Mutex<State>>,
    _group: GroupGuard,
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The guard when the mutex is free, without waiting; a poisoned mutex still hands its guard over.
pub(super) fn try_lock<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(error)) => Some(error.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

impl Transport {
    pub(super) fn spawn(
        program: &str,
        args: &[String],
        cwd: &Path,
        max_payload: usize,
    ) -> io::Result<Self> {
        let mut child = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let group = GroupGuard::track(
            Pgid::new(child.id())
                .ok_or_else(|| io::Error::other("the command has no process group id"))?,
        );
        let state = Arc::new(Mutex::new(State {
            next_id: 1,
            closed: false,
            pending: HashMap::new(),
            status: ServerStatus::Unknown,
            status_changes: 0,
            pushed: HashMap::new(),
        }));
        let (frames, frame_rx) = mpsc::channel();

        let writer_state = Arc::clone(&state);
        thread::spawn(move || write_loop(stdin, frame_rx, writer_state));
        let reader_state = Arc::clone(&state);
        let reader_frames = frames.clone();
        thread::spawn(move || read_loop(stdout, child, reader_state, reader_frames, max_payload));

        Ok(Self {
            frames,
            state,
            _group: group,
        })
    }

    pub(super) fn server_status(&self) -> ServerStatus {
        lock(&self.state).status
    }

    pub(super) fn status_changes(&self) -> u64 {
        lock(&self.state).status_changes
    }

    /// Forgets what was pushed for `path`, whose text is about to be sent as `version`, and keeps what
    /// is pushed from now on.
    pub(super) fn expect_pushes(&self, path: &Path, version: i64) {
        let mut state = lock(&self.state);
        let heard = state.pushed.get(path).is_some_and(|pushed| pushed.heard);
        state.pushed.insert(
            path.to_path_buf(),
            Pushed {
                version,
                errors: None,
                heard,
                at: Instant::now(),
            },
        );
    }

    /// The errors pushed for the current text of `path`; None while they can still change. A server
    /// need not push again for a file that stays clean, and can push an empty list before it has checked
    /// everything, so "no errors" is believed only after `clean_wait` without a push.
    pub(super) fn pushed_errors(
        &self,
        path: &Path,
        clean_wait: Duration,
    ) -> Result<Option<Vec<Problem>>, LspError> {
        let state = lock(&self.state);
        if state.closed {
            return Err(LspError::ServerExit(None));
        }
        let Some(pushed) = state.pushed.get(path) else {
            return Ok(None);
        };
        let quiet = pushed.at.elapsed();
        Ok(match &pushed.errors {
            Some(errors) if !errors.is_empty() => (quiet >= PUSH_QUIET).then(|| errors.clone()),
            _ => (pushed.heard && quiet >= clean_wait).then(Vec::new),
        })
    }

    pub(super) fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        poll: Duration,
        stop: &AtomicBool,
    ) -> Result<Value, LspError> {
        let (waiter, response) = mpsc::channel();
        let id = {
            let mut state = lock(&self.state);
            if state.closed {
                return Err(LspError::ServerExit(None));
            }
            let id = state.next_id;
            state.next_id += 1;
            state.pending.insert(id, waiter);
            id
        };
        if let Err(error) =
            self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
        {
            lock(&self.state).pending.remove(&id);
            return Err(error);
        }
        let deadline = Instant::now() + timeout;
        loop {
            if stop.load(Ordering::Relaxed) {
                lock(&self.state).pending.remove(&id);
                return Err(LspError::Cancelled);
            }
            let slice = poll.min(deadline.saturating_duration_since(Instant::now()));
            match response.recv_timeout(slice) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                Err(RecvTimeoutError::Timeout) => {
                    return if lock(&self.state).pending.remove(&id).is_some() {
                        Err(LspError::Timeout)
                    } else {
                        // The reader took our waiter and always sends on it, so this returns at once.
                        response.recv().unwrap_or(Err(LspError::ServerExit(None)))
                    };
                }
                Err(RecvTimeoutError::Disconnected) => return Err(LspError::ServerExit(None)),
            }
        }
    }

    pub(super) fn notify(&self, method: &str, params: Value) -> Result<(), LspError> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn send(&self, message: &Value) -> Result<(), LspError> {
        if lock(&self.state).closed {
            return Err(LspError::ServerExit(None));
        }
        self.frames
            .send(frame(message))
            .map_err(|_| LspError::ServerExit(None))
    }
}

fn frame(message: &Value) -> Vec<u8> {
    let body = message.to_string();
    let mut bytes = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

fn write_loop(mut stdin: ChildStdin, frames: Receiver<Vec<u8>>, state: Arc<Mutex<State>>) {
    for frame in frames {
        if let Err(error) = stdin.write_all(&frame) {
            fail_all(&state, &LspError::Io(error));
            return;
        }
    }
}

// The reader owns the child so it can reap it after stdout closes. Drop of the
// transport kills the process group, which closes stdout and ends this loop.
fn read_loop(
    stdout: ChildStdout,
    mut child: Child,
    state: Arc<Mutex<State>>,
    frames: Sender<Vec<u8>>,
    max_payload: usize,
) {
    let mut reader = BufReader::new(stdout);
    let failure = loop {
        match read_frame(&mut reader, max_payload) {
            Ok(Some(payload)) => match serde_json::from_slice::<Value>(&payload) {
                Ok(message) => route(&state, &frames, message),
                Err(error) => break Some(LspError::Framing(format!("body is not JSON: {error}"))),
            },
            Ok(None) => break None,
            Err(error) => break Some(error),
        }
    };
    let error = match failure {
        None => LspError::ServerExit(child.wait().ok().and_then(|status| status.code())),
        Some(error) => {
            let _ = child.kill();
            let _ = child.wait();
            error
        }
    };
    fail_all(&state, &error);
}

fn route(state: &Mutex<State>, frames: &Sender<Vec<u8>>, message: Value) {
    let method = message.get("method").and_then(Value::as_str);
    match (method, message.get("id")) {
        (Some(method), Some(id)) => {
            let reply = match method {
                "window/workDoneProgress/create"
                | "client/registerCapability"
                | "client/unregisterCapability" => {
                    json!({"jsonrpc": "2.0", "id": id, "result": null})
                }
                _ => {
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found"}})
                }
            };
            let _ = frames.send(frame(&reply));
        }
        (Some("experimental/serverStatus"), None) => {
            let quiescent = message
                .get("params")
                .and_then(|params| params.get("quiescent"))
                .and_then(Value::as_bool);
            if let Some(quiescent) = quiescent {
                let next = if quiescent {
                    ServerStatus::Quiescent
                } else {
                    ServerStatus::Busy
                };
                let mut state = lock(state);
                if next != state.status {
                    state.status = next;
                    state.status_changes += 1;
                }
            }
        }
        (Some("textDocument/publishDiagnostics"), None) => keep_pushed(state, &message["params"]),
        (Some(_), None) => {}
        (None, Some(id)) => {
            let Some(id) = id.as_u64() else { return };
            let waiter = lock(state).pending.remove(&id);
            if let Some(waiter) = waiter {
                let _ = waiter.send(response_result(&message));
            }
        }
        (None, None) => {}
    }
}

/// Keeps the errors of a push for an open file, unless it names another version than the one last sent.
fn keep_pushed(state: &Mutex<State>, params: &Value) {
    let Some(path) = params["uri"].as_str().and_then(navigation::uri_to_path) else {
        return;
    };
    let Some(errors) = problems(&params["diagnostics"]) else {
        return;
    };
    let mut state = lock(state);
    let Some(pushed) = state.pushed.get_mut(&path) else {
        return;
    };
    pushed.heard = true;
    if params["version"]
        .as_i64()
        .is_none_or(|version| version == pushed.version)
    {
        pushed.errors = Some(errors);
        pushed.at = Instant::now();
    }
}

fn response_result(message: &Value) -> Result<Value, LspError> {
    if let Some(error) = message.get("error") {
        return Err(LspError::Protocol {
            code: error
                .get("code")
                .and_then(Value::as_i64)
                .and_then(|code| i32::try_from(code).ok()),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_owned(),
        });
    }
    Ok(message.get("result").cloned().unwrap_or(Value::Null))
}

fn fail_all(state: &Mutex<State>, error: &LspError) {
    let mut state = lock(state);
    state.closed = true;
    for (_, waiter) in state.pending.drain() {
        let _ = waiter.send(Err(error.duplicate()));
    }
}

fn read_frame<R: BufRead>(reader: &mut R, max_payload: usize) -> Result<Option<Vec<u8>>, LspError> {
    let mut length = None;
    let mut first = true;
    loop {
        let mut line = Vec::new();
        let read = reader
            .by_ref()
            .take(MAX_HEADER_LINE as u64)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return if first {
                Ok(None)
            } else {
                Err(LspError::Framing("stream ended inside a header".into()))
            };
        }
        if !line.ends_with(b"\n") {
            let reason = if line.len() >= MAX_HEADER_LINE {
                "header line exceeds 8 KiB"
            } else {
                "stream ended inside a header"
            };
            return Err(LspError::Framing(reason.into()));
        }
        first = false;
        let text = std::str::from_utf8(&line)
            .map_err(|_| LspError::Framing("header is not UTF-8".into()))?
            .trim_end();
        if text.is_empty() {
            break;
        }
        if let Some((name, value)) = text.split_once(':')
            && name.eq_ignore_ascii_case("Content-Length")
        {
            let parsed = value
                .trim()
                .parse::<usize>()
                .map_err(|_| LspError::Framing("invalid Content-Length".into()))?;
            length = Some(parsed);
        }
    }
    let length = length.ok_or_else(|| LspError::Framing("missing Content-Length header".into()))?;
    if length > max_payload {
        return Err(LspError::Framing(format!(
            "payload exceeds lsp.maxPayloadBytes ({max_payload} bytes)"
        )));
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}
