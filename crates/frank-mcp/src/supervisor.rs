//! The process supervisor (L3): one actor task owns every child process, and `SupervisorHandle` is
//! the only thing callers hold. The actor keeps one record per child key and scope, spawns each child
//! in its own process group, restarts it under its `RestartPolicy`, and stops it in the three-grace
//! order. The types here are the vocabulary; the actor is below them.
//!
//! Source: Frank's own `mcp/stdio.rs` spawn and stop order; old Frank's binary fingerprint
//! (`proto/mux/frank_pane_host/src/supervised.rs:8-24`) and its spawn-before-kill rule; Process
//! Design section 4.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use frank_proc::process_groups::{GroupGuard, Pgid};
use frank_types::Fnv1a64;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, timeout};

mod resolve;

/// The identity a caller re-asks for. A key plus its scope names one instance: two calls with the
/// same key and scope share one child, and `ensure` returns the live connection for the same key,
/// spec and fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChildKey {
    /// An MCP server, named by its `mcp.json` row.
    Mcp(Arc<str>),
    /// An extension process, named by its extension id.
    Ext(Arc<str>),
    /// A language kernel, identified by its tree and interpreter.
    Kernel(KernelKey),
    /// A language server, named by its server row.
    Lsp(Arc<str>),
}

/// The identity of a kernel: which session tree owns it, and which interpreter runs in it.
///
/// `tree` is the session whose tree owns the kernel. Frank has no `SessionId` type; a session
/// id is a `String` today (`session/entries.rs`), so the design's `SessionId` is written as
/// `String` here.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KernelKey {
    /// The session id of the tree that owns the kernel.
    pub tree: String,
    /// The interpreter the kernel runs.
    pub lang: KernelLang,
}

/// The interpreter a kernel runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KernelLang {
    /// A Python kernel.
    Python,
    /// A JavaScript kernel.
    Js,
}

/// How many instances of a child exist.
///
/// The Q3 default is per session.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// One instance per session. The session id is a `String` (Frank has no `SessionId` type).
    Session(String),
    /// One instance shared by every session.
    Host,
}

/// Everything needed to spawn one child and keep it running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildSpec {
    /// The identity a caller re-asks for; a key with its `scope` names one instance (see `ChildKey`).
    pub key: ChildKey,
    /// How many instances exist: one per session, or one for the host.
    pub scope: Scope,
    /// The program and its arguments, the first element being the program.
    pub argv: Vec<String>,
    /// Environment variables for the child. A sorted map, so two specs compare equal regardless
    /// of insertion order.
    pub env: BTreeMap<String, String>,
    /// Inherited variables the child does not get, applied before `env`; left out of `spec_hash`, so a changed list never replaces a running child.
    pub env_remove: Vec<OsString>,
    /// Working directory for the child. Host-local: it is never written to session state (rule
    /// 12).
    pub cwd: PathBuf,
    /// Whether and how the supervisor restarts the child after it exits.
    pub restart: RestartPolicy,
    /// The stop order's grace periods.
    pub stop: StopPolicy,
    /// How many trailing characters of stderr to keep, so a failure has a reason.
    pub stderr_tail_chars: usize,
}

/// Whether the supervisor restarts a child after it exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartPolicy {
    /// Never restart; the child stays stopped after it exits.
    Never,
    /// Restart after a crash, at most `max` times inside `window_ms`, waiting `backoff_ms`
    /// before each restart.
    OnCrash {
        /// The most restarts allowed inside one window.
        max: u32,
        /// The length of the window, in milliseconds.
        window_ms: u64,
        /// The wait before each restart, in milliseconds.
        backoff_ms: u64,
    },
}

/// The stop order's three grace periods: stdin close, then SIGTERM, then group SIGKILL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopPolicy {
    /// How long to wait after closing stdin before sending SIGTERM, in milliseconds.
    pub stdin_close_grace_ms: u64,
    /// How long to wait after SIGTERM before killing the process group, in milliseconds.
    pub term_grace_ms: u64,
    /// How long a process left in the child's group gets after SIGTERM, once the child itself has
    /// exited, before that group is SIGKILLed, in milliseconds.
    pub group_kill_grace_ms: u64,
}

/// Restart and stop settings for the supervised child processes (the MCP servers today), from
/// `[children]`. The stop keys are the grace periods of the stop order; the restart keys bound a
/// restart after a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChildrenConfig {
    /// Characters of a child's stderr kept as the tail shown in its error.
    pub stderr_tail_chars: usize,
    /// Milliseconds a stdio child has to exit after its stdin closes, before SIGTERM.
    pub stdin_close_grace_ms: u64,
    /// Milliseconds a child has after SIGTERM, before SIGKILL.
    pub term_grace_ms: u64,
    /// Milliseconds the process group gets after SIGTERM once its child has exited, before
    /// SIGKILL. Catches a service started through a wrapper that leaves its own children behind.
    pub group_kill_grace_ms: u64,
    /// Most restarts of one child allowed inside `restart_window_ms`. Past it the child stays down.
    pub restart_max: u32,
    /// Length in milliseconds of the window that `restart_max` counts restarts in.
    pub restart_window_ms: u64,
    /// The wait before each restart, in milliseconds.
    pub restart_backoff_ms: u64,
}

impl ChildrenConfig {
    /// The restart policy every supervised child runs under.
    pub fn restart(&self) -> RestartPolicy {
        RestartPolicy::OnCrash {
            max: self.restart_max,
            window_ms: self.restart_window_ms,
            backoff_ms: self.restart_backoff_ms,
        }
    }

    /// The grace periods of the stop order.
    pub fn stop(&self) -> StopPolicy {
        StopPolicy {
            stdin_close_grace_ms: self.stdin_close_grace_ms,
            term_grace_ms: self.term_grace_ms,
            group_kill_grace_ms: self.group_kill_grace_ms,
        }
    }
}

/// The `[children]` section of the app document, which this module owns.
pub fn children_from_doc(doc: &frank_config::app::AppDoc) -> Result<ChildrenConfig> {
    frank_config::app::parse_section(&doc.children, "children")
}

/// One file version, identified by size, mtime, device and inode. The refresh watcher uses the
/// same type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint {
    /// The file size in bytes.
    pub len: u64,
    /// The modification time in nanoseconds.
    pub mtime_ns: i128,
    /// The device number the file lives on.
    pub dev: u64,
    /// The inode number of the file.
    pub ino: u64,
}

impl Fingerprint {
    /// The fingerprint of the file at `path`, or `None` when it cannot be read.
    pub fn of(path: &Path) -> Option<Fingerprint> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Fingerprint {
            len: meta.len(),
            mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
}

/// Where a child is in its life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildState {
    /// The child has been spawned and is not yet ready.
    Starting,
    /// The child is running and serving requests.
    Ready {
        /// The operating-system process id of the running child.
        pid: u32,
    },
    /// The child exited and the supervisor is waiting before the next restart.
    Backoff {
        /// The restart attempt this wait leads to.
        attempt: u32,
        /// The time at which the restart happens, in milliseconds.
        until_ms: u64,
    },
    /// The child exited and will not be restarted.
    Stopped {
        /// The exit code, or `None` if the child was killed by a signal.
        code: Option<i32>,
    },
    /// The child failed and the supervisor gave up on it.
    Failed {
        /// Why the child failed, for the user to read.
        reason: Arc<str>,
    },
}

/// A snapshot of one child's status, as the supervisor reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildStatus {
    /// The identity of the child this status describes.
    pub key: ChildKey,
    /// Where the child is in its life.
    pub state: ChildState,
    /// The connection generation. It rises on every restart, so a holder of the old pipes knows
    /// its connection is stale.
    pub generation: u32,
    /// How many times the supervisor has restarted this child.
    pub restarts: u32,
    /// The fingerprint of the binary the child was started from, if known.
    pub fingerprint: Option<Fingerprint>,
    /// The last `stderr_tail_chars` characters of the child's stderr.
    pub stderr_tail: Arc<str>,
}

/// The fingerprints behind a child's record: the binary it was started from, beside the binary now
/// on disk. `None` means the file could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binary {
    /// The fingerprint of the binary the child was started from.
    pub started: Option<Fingerprint>,
    /// The fingerprint of the binary the child's spec names now.
    pub on_disk: Option<Fingerprint>,
}

/// A spawn failure, or a reason a caller cannot get the child's pipes. `message` is the text a caller
/// shows. `claimed` is set when the pipes are still held by an earlier connection whose exit the
/// supervisor has not reaped yet, so a retry a moment later may succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnError {
    /// What went wrong, in words a caller can show.
    pub message: String,
    /// Whether a retry shortly after may succeed; see the type's doc.
    pub claimed: bool,
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for SpawnError {}

/// One generation's stdio pipes, handed to the caller that connects to it.
pub struct ChildConn {
    /// The generation these pipes belong to; see `ChildStatus::generation`.
    pub generation: u32,
    /// The child's stdin. Dropping it tells the child to exit.
    pub stdin: ChildStdin,
    /// The child's stdout.
    pub stdout: ChildStdout,
}

/// One spec that `reload_rows` started, with the connection its `ensure` returned.
pub struct StartedRow {
    /// The spec that was started.
    pub spec: ChildSpec,
    /// The live connection, or why the spec could not start.
    pub conn: Result<ChildConn, SpawnError>,
}

/// Bytes per character is at most 4 in UTF-8, so the raw stderr buffer holds `stderr_tail_chars`
/// characters.
const UTF8_MAX_BYTES_PER_CHAR: usize = 4;

type Reply = oneshot::Sender<Result<ChildConn, SpawnError>>;
type Id = (ChildKey, Scope);

enum Msg {
    Ensure {
        spec: ChildSpec,
        reply: Reply,
    },
    Stop {
        key: ChildKey,
        done: oneshot::Sender<()>,
    },
    StopAll {
        done: oneshot::Sender<()>,
    },
    Status {
        reply: oneshot::Sender<Vec<ChildStatus>>,
    },
    Binaries {
        keys: Vec<ChildKey>,
        reply: oneshot::Sender<BTreeMap<ChildKey, Binary>>,
    },
}

/// The only handle callers hold. Every call except `kill_groups` goes to the actor; `kill_groups`
/// stays synchronous so that `Drop` can call it.
#[derive(Clone)]
pub struct SupervisorHandle {
    tx: mpsc::UnboundedSender<Msg>,
    groups: Arc<Mutex<BTreeSet<i32>>>,
}

impl SupervisorHandle {
    /// Starts the actor on the current Tokio runtime. Call it inside a runtime.
    pub fn start() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let groups = Arc::new(Mutex::new(BTreeSet::new()));
        tokio::spawn(run(rx, Arc::clone(&groups)));
        Self { tx, groups }
    }

    /// The live connection for `spec`, spawning or replacing the child as the spec requires.
    pub async fn ensure(&self, spec: ChildSpec) -> Result<ChildConn, SpawnError> {
        let (reply, answer) = oneshot::channel();
        let _ = self.tx.send(Msg::Ensure { spec, reply });
        answer.await.unwrap_or_else(|_| {
            Err(SpawnError {
                message: "the supervisor has stopped".to_owned(),
                claimed: false,
            })
        })
    }

    /// Stops every child with this key, in every scope, and returns once each is down.
    pub async fn stop(&self, key: ChildKey) {
        let (done, stopped) = oneshot::channel();
        let _ = self.tx.send(Msg::Stop { key, done });
        let _ = stopped.await;
    }

    /// Stops every child and returns once all are down. The stops run concurrently.
    pub async fn stop_all(&self) {
        let (done, stopped) = oneshot::channel();
        let _ = self.tx.send(Msg::StopAll { done });
        let _ = stopped.await;
    }

    /// One status per child the supervisor knows, stopped or not.
    pub async fn status(&self) -> Vec<ChildStatus> {
        let (reply, answer) = oneshot::channel();
        let _ = self.tx.send(Msg::Status { reply });
        answer.await.unwrap_or_default()
    }

    /// The fingerprints behind the first record of each asked key. A key with no record is absent,
    /// and no other key's binary is read.
    pub async fn binaries(&self, keys: Vec<ChildKey>) -> BTreeMap<ChildKey, Binary> {
        let (reply, answer) = oneshot::channel();
        let _ = self.tx.send(Msg::Binaries { keys, reply });
        answer.await.unwrap_or_default()
    }

    /// Stops the `stop` keys and waits until every stop has finished, then starts each `start` spec.
    /// A `ChildKey::Kernel` in either list is skipped. The caller must adopt each `Ok` connection,
    /// since dropping a `ChildConn` closes the child's stdin.
    pub async fn reload_rows(&self, stop: Vec<ChildKey>, start: Vec<ChildSpec>) -> Vec<StartedRow> {
        let mut stopping = Vec::new();
        for key in stop
            .into_iter()
            .filter(|key| !matches!(key, ChildKey::Kernel(_)))
        {
            let (done, stopped) = oneshot::channel();
            let _ = self.tx.send(Msg::Stop { key, done });
            stopping.push(stopped);
        }
        for stopped in stopping {
            let _ = stopped.await;
        }
        let mut rows = Vec::new();
        for spec in start
            .into_iter()
            .filter(|spec| !matches!(spec.key, ChildKey::Kernel(_)))
        {
            let conn = self.ensure(spec.clone()).await;
            rows.push(StartedRow { spec, conn });
        }
        rows
    }

    /// SIGKILLs the process group of every child the supervisor still runs.
    pub fn kill_groups(&self) {
        let groups: Vec<i32> = lock(&self.groups).iter().copied().collect();
        for pgid in groups {
            signal_group(pgid, libc::SIGKILL);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn run(mut requests: mpsc::UnboundedReceiver<Msg>, groups: Arc<Mutex<BTreeSet<i32>>>) {
    let (wake, mut exits) = mpsc::unbounded_channel();
    let mut actor = Actor {
        records: BTreeMap::new(),
        groups,
        wake,
    };
    loop {
        let due = actor.next_restart();
        tokio::select! {
            request = requests.recv() => match request {
                Some(msg) => actor.handle(msg),
                None => return,
            },
            Some(id) = exits.recv() => actor.settle(&id),
            () = restart_at(due) => actor.restart_due(),
        }
    }
}

async fn restart_at(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(tokio::time::Instant::from_std(at)).await,
        None => std::future::pending().await,
    }
}

/// One child across its generations. Its `phase` carries the process, if any, and the state the
/// caller reads back.
struct Record {
    spec: ChildSpec,
    hash: u64,
    fingerprint: Option<Fingerprint>,
    /// The generation of the current process. It rises on every spawn.
    generation: u32,
    /// How many times the supervisor restarted this child under its restart policy.
    restarts: u32,
    /// When each restart counted against the policy's `max` happened, oldest first.
    restart_times: VecDeque<Instant>,
    phase: Phase,
    /// A caller waiting for the next generation's pipes while the child is in backoff.
    pending: Option<Reply>,
    /// The newest generation's stderr tail. It outlives the process, so a stopped child still
    /// reports why it stopped.
    stderr: Arc<Mutex<Vec<u8>>>,
}

enum Phase {
    Running(Box<Instance>),
    Backoff { attempt: u32, at: Instant },
    Stopped { code: Option<i32> },
    Failed { reason: Arc<str> },
}

/// One spawned generation: the leader, its process group, and its stderr drain.
struct Instance {
    /// Set once the leader has exited.
    exit: watch::Receiver<Option<ExitStatus>>,
    /// Dropping it makes the waiter kill and reap the leader, as kill_on_drop did.
    cancel: oneshot::Sender<()>,
    pid: u32,
    guard: GroupGuard,
    /// The pipes, while no caller holds them.
    pipes: Option<(ChildStdin, ChildStdout)>,
    stderr_drain: JoinHandle<()>,
}

struct Actor {
    records: BTreeMap<Id, Record>,
    groups: Arc<Mutex<BTreeSet<i32>>>,
    wake: mpsc::UnboundedSender<Id>,
}

impl Actor {
    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Ensure { spec, reply } => self.ensure(spec, reply),
            Msg::Stop { key, done } => {
                let handles = self.stop_matching(|candidate| *candidate == key);
                finish_when(handles, done);
            }
            Msg::StopAll { done } => {
                let handles = self.stop_matching(|_| true);
                finish_when(handles, done);
            }
            Msg::Status { reply } => {
                let _ = reply.send(self.status());
            }
            Msg::Binaries { keys, reply } => {
                let _ = reply.send(self.binaries(&keys));
            }
        }
    }

    fn status(&self) -> Vec<ChildStatus> {
        self.records
            .iter()
            .map(|((key, _), record)| record.status(key.clone()))
            .collect()
    }

    fn binaries(&self, keys: &[ChildKey]) -> BTreeMap<ChildKey, Binary> {
        keys.iter()
            .filter_map(|key| {
                let (_, record) = self
                    .records
                    .iter()
                    .find(|((candidate, _), _)| candidate == key)?;
                let binary = Binary {
                    started: record.fingerprint,
                    on_disk: fingerprint_of(&record.spec),
                };
                Some((key.clone(), binary))
            })
            .collect()
    }

    fn ensure(&mut self, spec: ChildSpec, reply: Reply) {
        let id = (spec.key.clone(), spec.scope.clone());
        self.settle(&id);
        let hash = spec_hash(&spec);
        let fingerprint = fingerprint_of(&spec);
        let Some(record) = self.records.get_mut(&id) else {
            return self.replace(id, spec, hash, fingerprint, reply);
        };
        if record.hash != hash || record.fingerprint != fingerprint {
            return self.replace(id, spec, hash, fingerprint, reply);
        }
        let generation = record.generation;
        match &mut record.phase {
            Phase::Running(instance) => match instance.pipes.take() {
                Some((stdin, stdout)) => {
                    let conn = ChildConn {
                        generation,
                        stdin,
                        stdout,
                    };
                    if let Some(conn) = deliver(reply, conn) {
                        instance.pipes = Some((conn.stdin, conn.stdout));
                    }
                }
                None => {
                    let _ = reply.send(Err(SpawnError {
                        message: format!(
                            "the child is already connected at generation {generation}"
                        ),
                        claimed: true,
                    }));
                }
            },
            Phase::Backoff { .. } => {
                if record
                    .pending
                    .as_ref()
                    .is_some_and(|waiting| !waiting.is_closed())
                {
                    let _ = reply.send(Err(SpawnError {
                        message: "the child is already waiting to restart".to_owned(),
                        claimed: false,
                    }));
                } else {
                    record.pending = Some(reply);
                }
            }
            Phase::Failed { reason } => {
                let _ = reply.send(Err(SpawnError {
                    message: reason.to_string(),
                    claimed: false,
                }));
            }
            Phase::Stopped { .. } => self.replace(id, spec, hash, fingerprint, reply),
        }
    }

    /// Spawns a fresh generation for `spec` and installs it. A running child of the old spec is
    /// stopped only after the new one is up.
    fn replace(
        &mut self,
        id: Id,
        spec: ChildSpec,
        hash: u64,
        fingerprint: Option<Fingerprint>,
        reply: Reply,
    ) {
        let stderr: Arc<Mutex<Vec<u8>>> = Arc::default();
        let generation = self
            .records
            .get(&id)
            .map_or(1, |record| record.generation + 1);
        let (mut instance, stdin, stdout) =
            match spawn_child(&spec, &stderr, &self.groups, id.clone(), &self.wake) {
                Ok(spawned) => spawned,
                Err(error) => {
                    let _ = reply.send(Err(error));
                    return;
                }
            };
        if let Some(conn) = deliver(
            reply,
            ChildConn {
                generation,
                stdin,
                stdout,
            },
        ) {
            instance.pipes = Some((conn.stdin, conn.stdout));
        }
        match self.records.get_mut(&id) {
            Some(record) => {
                let stop = record.spec.stop;
                let previous =
                    std::mem::replace(&mut record.phase, Phase::Running(Box::new(instance)));
                if let Some(waiting) = record.pending.take() {
                    let _ = waiting.send(Err(SpawnError {
                        message: "the child's spec changed while it waited to restart".to_owned(),
                        claimed: false,
                    }));
                }
                if record.hash != hash || record.fingerprint != fingerprint {
                    record.restarts = 0;
                    record.restart_times.clear();
                }
                record.spec = spec;
                record.hash = hash;
                record.fingerprint = fingerprint;
                record.generation = generation;
                record.stderr = stderr;
                if let Phase::Running(old) = previous {
                    retire(*old, stop, Arc::clone(&self.groups));
                }
            }
            None => {
                self.records.insert(
                    id,
                    Record {
                        spec,
                        hash,
                        fingerprint,
                        generation,
                        restarts: 0,
                        restart_times: VecDeque::new(),
                        phase: Phase::Running(Box::new(instance)),
                        pending: None,
                        stderr,
                    },
                );
            }
        }
    }

    /// Reaps the child if it has exited, so the exit is recorded before the caller acts on the pipes.
    fn settle(&mut self, id: &Id) {
        let Some(record) = self.records.get_mut(id) else {
            return;
        };
        let Phase::Running(instance) = &mut record.phase else {
            return;
        };
        let Some(status) = *instance.exit.borrow() else {
            return;
        };
        self.on_exit(id, status);
    }

    /// Moves a running child that exited into its next phase. The old process group is cleared in
    /// the background, so no grandchild of the exited leader outlives it.
    fn on_exit(&mut self, id: &Id, status: ExitStatus) {
        let Some(record) = self.records.get_mut(id) else {
            return;
        };
        let now = Instant::now();
        let next = match record.spec.restart {
            RestartPolicy::Never => Phase::Stopped {
                code: status.code(),
            },
            RestartPolicy::OnCrash {
                max,
                window_ms,
                backoff_ms,
            } => {
                prune(
                    &mut record.restart_times,
                    Duration::from_millis(window_ms),
                    now,
                );
                let within = record.restart_times.len();
                if within as u64 >= u64::from(max) {
                    let reason = format!(
                        "{}; gave up after {max} restarts within {window_ms} ms",
                        describe_exit(status)
                    );
                    Phase::Failed {
                        reason: reason.into(),
                    }
                } else {
                    Phase::Backoff {
                        attempt: within as u32 + 1,
                        at: now + Duration::from_millis(backoff_ms),
                    }
                }
            }
        };
        let stop = record.spec.stop;
        if let Phase::Running(instance) = std::mem::replace(&mut record.phase, next) {
            retire(*instance, stop, Arc::clone(&self.groups));
        }
    }

    /// Spawns the next generation of a child in backoff, handing its pipes to a waiting caller.
    fn restart(&mut self, id: &Id) {
        let Some(record) = self.records.get_mut(id) else {
            return;
        };
        let generation = record.generation + 1;
        let stderr: Arc<Mutex<Vec<u8>>> = Arc::default();
        let fingerprint = fingerprint_of(&record.spec);
        if record.fingerprint != fingerprint {
            record.restarts = 0;
            record.restart_times.clear();
        }
        record.fingerprint = fingerprint;
        match spawn_child(&record.spec, &stderr, &self.groups, id.clone(), &self.wake) {
            Ok((mut instance, stdin, stdout)) => {
                record.generation = generation;
                record.restarts += 1;
                record.restart_times.push_back(Instant::now());
                record.stderr = stderr;
                let unclaimed = match record.pending.take() {
                    Some(waiting) => deliver(
                        waiting,
                        ChildConn {
                            generation,
                            stdin,
                            stdout,
                        },
                    ),
                    None => Some(ChildConn {
                        generation,
                        stdin,
                        stdout,
                    }),
                };
                if let Some(conn) = unclaimed {
                    instance.pipes = Some((conn.stdin, conn.stdout));
                }
                record.phase = Phase::Running(Box::new(instance));
            }
            Err(error) => {
                if let Some(waiting) = record.pending.take() {
                    let _ = waiting.send(Err(error.clone()));
                }
                record.phase = Phase::Failed {
                    reason: error.message.into(),
                };
            }
        }
    }

    /// Earliest backoff deadline across all records, or None.
    fn next_restart(&self) -> Option<Instant> {
        self.records
            .values()
            .filter_map(|record| match record.phase {
                Phase::Backoff { at, .. } => Some(at),
                _ => None,
            })
            .min()
    }

    /// Starts every child whose backoff has ended.
    fn restart_due(&mut self) {
        if self.records.is_empty() {
            return;
        }
        let ids: Vec<Id> = self.records.keys().cloned().collect();
        let now = Instant::now();
        for id in &ids {
            let due = matches!(
                self.records.get(id),
                Some(Record { phase: Phase::Backoff { at, .. }, .. }) if *at <= now
            );
            if due {
                self.restart(id);
            }
        }
    }

    /// Stops every record whose key matches, and returns the handles of the stops that began.
    fn stop_matching(&mut self, wanted: impl Fn(&ChildKey) -> bool) -> Vec<JoinHandle<()>> {
        let ids: Vec<Id> = self
            .records
            .keys()
            .filter(|(key, _)| wanted(key))
            .cloned()
            .collect();
        ids.iter().filter_map(|id| self.stop_record(id)).collect()
    }

    /// Ends a child's process, if it has one, and keeps the record so status still reports it.
    fn stop_record(&mut self, id: &Id) -> Option<JoinHandle<()>> {
        let record = self.records.get_mut(id)?;
        if let Some(waiting) = record.pending.take() {
            let _ = waiting.send(Err(SpawnError {
                message: "the child was stopped while it waited to restart".to_owned(),
                claimed: false,
            }));
        }
        match std::mem::replace(&mut record.phase, Phase::Stopped { code: None }) {
            Phase::Running(instance) => Some(retire(
                *instance,
                record.spec.stop,
                Arc::clone(&self.groups),
            )),
            Phase::Backoff { .. } => None,
            other => {
                record.phase = other;
                None
            }
        }
    }
}

impl Record {
    fn status(&self, key: ChildKey) -> ChildStatus {
        ChildStatus {
            key,
            state: self.state(),
            generation: self.generation,
            restarts: self.restarts,
            fingerprint: self.fingerprint,
            stderr_tail: stderr_tail(&self.stderr, self.spec.stderr_tail_chars),
        }
    }

    fn state(&self) -> ChildState {
        match &self.phase {
            Phase::Running(instance) => ChildState::Ready { pid: instance.pid },
            Phase::Backoff { attempt, at } => ChildState::Backoff {
                attempt: *attempt,
                until_ms: unix_ms_at(*at),
            },
            Phase::Stopped { code } => ChildState::Stopped { code: *code },
            Phase::Failed { reason } => ChildState::Failed {
                reason: Arc::clone(reason),
            },
        }
    }
}

/// The last `chars` characters of the buffer, trimmed.
fn stderr_tail(buffer: &Mutex<Vec<u8>>, chars: usize) -> Arc<str> {
    let buffer = lock(buffer);
    let text = String::from_utf8_lossy(&buffer);
    let text = text.trim();
    let skip = text.chars().count().saturating_sub(chars);
    Arc::from(text.chars().skip(skip).collect::<String>())
}

/// Hands a stop's result to the caller once every stop in `handles` has finished.
fn finish_when(handles: Vec<JoinHandle<()>>, done: oneshot::Sender<()>) {
    tokio::spawn(async move {
        for handle in handles {
            let _ = handle.await;
        }
        let _ = done.send(());
    });
}

/// Sends `conn` to the caller. A caller that stopped waiting hands the pipes back, so the child
/// keeps them for the next `ensure`.
fn deliver(reply: Reply, conn: ChildConn) -> Option<ChildConn> {
    match reply.send(Ok(conn)) {
        Ok(()) => None,
        Err(Ok(conn)) => Some(conn),
        Err(Err(_)) => None,
    }
}

/// Spawns one generation: the leader in its own process group, its stdio pipes, and a stderr drain.
fn spawn_child(
    spec: &ChildSpec,
    stderr: &Arc<Mutex<Vec<u8>>>,
    groups: &Mutex<BTreeSet<i32>>,
    id: Id,
    wake: &mpsc::UnboundedSender<Id>,
) -> Result<(Instance, ChildStdin, ChildStdout), SpawnError> {
    let Some((program, args)) = spec.argv.split_first() else {
        return Err(SpawnError {
            message: "spawning: argv is empty".to_owned(),
            claimed: false,
        });
    };
    let mut command = Command::new(resolve::resolve_program(program));
    // Removals first, so a variable the child's own `env` adds survives.
    for name in &spec.env_remove {
        command.env_remove(name);
    }
    let mut child = command
        .args(args)
        .envs(&spec.env)
        .current_dir(&spec.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own group, so the stop order and kill_groups reach everything the leader started.
        .process_group(0)
        // Safety net: the waiter drops the child when the runtime shuts down, and kill_on_drop still kills it.
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| SpawnError {
            message: format!("spawning {program}: {error}"),
            claimed: false,
        })?;
    let Some(pid) = child.id() else {
        return Err(SpawnError {
            message: format!("spawning {program}: process has no id"),
            claimed: false,
        });
    };
    let Some(pgid) = Pgid::new(pid) else {
        return Err(SpawnError {
            message: format!("spawning {program}: process has no id"),
            claimed: false,
        });
    };
    let (Some(stdin), Some(stdout), Some(stderr_pipe)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(SpawnError {
            message: format!("spawning {program}: stdio pipes were not created"),
            claimed: false,
        });
    };
    let stderr_drain = tokio::spawn(drain_stderr(
        stderr_pipe,
        Arc::clone(stderr),
        spec.stderr_tail_chars
            .saturating_mul(UTF8_MAX_BYTES_PER_CHAR),
    ));
    lock(groups).insert(pid as i32);
    let (exit_tx, exit) = watch::channel(None);
    let (cancel, cancelled) = oneshot::channel();
    tokio::spawn(watch_exit(child, id, exit_tx, wake.clone(), cancelled));
    let instance = Instance {
        exit,
        cancel,
        pid,
        guard: GroupGuard::track(pgid),
        pipes: None,
        stderr_drain,
    };
    Ok((instance, stdin, stdout))
}

/// Watches a child leader process until it exits or cancellation is requested.
/// An Err from wait leaves the record Running, as a failed wait did, because the status is gone.
async fn watch_exit(
    mut child: Child,
    id: Id,
    exit: watch::Sender<Option<ExitStatus>>,
    wake: mpsc::UnboundedSender<Id>,
    cancel: oneshot::Receiver<()>,
) {
    tokio::select! {
        status = child.wait() => {
            if let Ok(status) = status {
                exit.send_replace(Some(status));
                let _ = wake.send(id);
            }
        }
        _ = cancel => {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }
}

/// Reads stderr so the child never blocks on a full pipe, and keeps only the newest `max_bytes`.
async fn drain_stderr(mut stderr: ChildStderr, buffer: Arc<Mutex<Vec<u8>>>, max_bytes: usize) {
    let mut chunk = [0u8; 4096];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                let mut buffer = lock(&buffer);
                buffer.extend_from_slice(&chunk[..read]);
                let excess = buffer.len().saturating_sub(max_bytes);
                if excess > 0 {
                    *buffer = buffer.split_off(excess);
                }
            }
        }
    }
}

/// Ends one instance in the background. It runs even when the instance has already exited, so the
/// group of an exited leader is still cleared.
fn retire(
    instance: Instance,
    policy: StopPolicy,
    groups: Arc<Mutex<BTreeSet<i32>>>,
) -> JoinHandle<()> {
    tokio::spawn(async move { shutdown(instance, policy, &groups).await })
}

/// The stop order. Wait the stdin-close grace for the leader to exit on its own, then SIGTERM its
/// group and wait the term grace, then SIGKILL the group. Whatever outlived the leader in the group
/// then gets the same escalation within the group-kill grace.
async fn shutdown(instance: Instance, policy: StopPolicy, groups: &Mutex<BTreeSet<i32>>) {
    let Instance {
        mut exit,
        cancel: _cancel,
        pid,
        mut guard,
        pipes,
        stderr_drain,
    } = instance;
    // Unclaimed pipes go first, so the leader sees EOF on stdin.
    drop(pipes);
    let pgid = pid as i32;
    let stdin_close_grace = Duration::from_millis(policy.stdin_close_grace_ms);
    if timeout(stdin_close_grace, exited(&mut exit)).await.is_err() {
        signal_group(pgid, libc::SIGTERM);
        if timeout(
            Duration::from_millis(policy.term_grace_ms),
            exited(&mut exit),
        )
        .await
        .is_err()
        {
            signal_group(pgid, libc::SIGKILL);
            exited(&mut exit).await;
        }
    }
    guard
        .stop_stragglers(Duration::from_millis(policy.group_kill_grace_ms))
        .await;
    lock(groups).remove(&pgid);
    // A grandchild that kept the pipe open must not hold up the stop.
    let _ = timeout(stdin_close_grace, stderr_drain).await;
}

async fn exited(exit: &mut watch::Receiver<Option<ExitStatus>>) {
    let _ = exit.wait_for(Option::is_some).await;
}

/// Errors are ignored: ESRCH (the group already exited) is the expected outcome.
fn signal_group(pgid: i32, signal: libc::c_int) {
    // SAFETY: killpg only sends a signal to a process group; it reads no memory.
    unsafe { libc::killpg(pgid, signal) };
}

/// Drops the restarts that fell out of the window.
fn prune(times: &mut VecDeque<Instant>, window: Duration, now: Instant) {
    while times
        .front()
        .is_some_and(|front| now.duration_since(*front) > window)
    {
        times.pop_front();
    }
}

fn describe_exit(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exited with code {code}"),
        (None, Some(signal)) => format!("killed by signal {signal}"),
        (None, None) => "exited".to_owned(),
    }
}

/// The wall-clock time at which `at` falls, in milliseconds since the Unix epoch.
fn unix_ms_at(at: Instant) -> u64 {
    let now = frank_types::since_epoch(SystemTime::now()).unwrap_or_default();
    let until = now + at.saturating_duration_since(Instant::now());
    u64::try_from(until.as_millis()).unwrap_or(u64::MAX)
}

/// The binary a spec runs, as stat sees it. `None` when it cannot be read.
fn fingerprint_of(spec: &ChildSpec) -> Option<Fingerprint> {
    let program = spec.argv.first()?;
    Fingerprint::of(&resolve::fingerprint_path(program, &spec.cwd, &spec.env)?)
}

/// Identifies the spec a child was started from. A changed spec replaces the child.
fn spec_hash(spec: &ChildSpec) -> u64 {
    let mut hash = Fnv1a64::new();
    hash.number(spec.argv.len() as u64);
    for arg in &spec.argv {
        hash.field(arg.as_bytes());
    }
    hash.number(spec.env.len() as u64);
    for (name, value) in &spec.env {
        hash.field(name.as_bytes());
        hash.field(value.as_bytes());
    }
    hash.field(spec.cwd.as_os_str().as_encoded_bytes());
    match spec.restart {
        RestartPolicy::Never => hash.number(0),
        RestartPolicy::OnCrash {
            max,
            window_ms,
            backoff_ms,
        } => {
            hash.number(1);
            hash.number(u64::from(max));
            hash.number(window_ms);
            hash.number(backoff_ms);
        }
    }
    hash.number(spec.stop.stdin_close_grace_ms);
    hash.number(spec.stop.term_grace_ms);
    hash.number(spec.stop.group_kill_grace_ms);
    hash.number(spec.stderr_tail_chars as u64);
    hash.finish()
}

