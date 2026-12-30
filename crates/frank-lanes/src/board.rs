//! The shared task board: one board per parent session, holding the tasks that session and its
//! lanes work, the lane that claimed each, and a revision every update compares and sets.
//!
//! A claim, or an edit of a claimed task's write scope, is refused when the scope overlaps another
//! claimed task's.
//!
//! A board is a plain value behind a mutex, so one update runs at a time and a second caller's
//! stale revision is refused rather than lost. The daemon persists one board per parent session as
//! one JSON file under its daemon directory, loads them at start, and writes through on every
//! accepted change.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;

use serde::{Deserialize, Serialize};

/// Where a task stands. `Dropped` is a tombstone: it leaves `list` and refuses every update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Claimed,
    Done,
    Dropped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Claimed => "claimed",
            Self::Done => "done",
            Self::Dropped => "dropped",
        }
    }
}

/// One task. Every accepted change increments `revision`, which is what a caller's update
/// compares against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub title: String,
    /// Ids that must be `done` before this task may be claimed.
    pub deps: Vec<String>,
    /// Workspace-relative path prefixes this task writes.
    pub write_scope: Vec<String>,
    /// The lane, or the parent session, that claimed it.
    pub claimant: Option<String>,
    pub status: Status,
    pub revision: u64,
}

/// Who is calling: the lane a chat answers to, and the parent session that owns the board. The
/// parent session is the board's own id, and it may update any task on it. A lane may also update
/// a task its spawned child claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub lane: String,
    pub parent: String,
}

impl Caller {
    pub fn new(lane: impl Into<String>, parent: impl Into<String>) -> Self {
        Self {
            lane: lane.into(),
            parent: parent.into(),
        }
    }

    /// A task's claimant, the lane that spawned the claimant on this board (per `leads`), and the
    /// parent session, may change it.
    fn owns(&self, task: &Task, leads: &BTreeMap<String, String>) -> bool {
        let Some(claimant) = task.claimant.as_deref() else {
            return self.lane == self.parent;
        };
        self.lane == self.parent || claimant == self.lane || leads.get(claimant) == Some(&self.lane)
    }
}

/// One change to a task. `Claim` is also what the `board_claim` tool sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Claim,
    Release,
    Complete,
    Reopen,
    Edit {
        title: Option<String>,
        write_scope: Option<Vec<String>>,
    },
    SetDeps(Vec<String>),
    Drop,
}

impl Action {
    fn name(&self) -> &'static str {
        match self {
            Self::Claim => "claim",
            Self::Release => "release",
            Self::Complete => "complete",
            Self::Reopen => "reopen",
            Self::Edit { .. } => "edit",
            Self::SetDeps(_) => "set_deps",
            Self::Drop => "drop",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    NotFound(String),
    Dropped(String),
    StaleRevision {
        id: String,
        expected: u64,
        actual: u64,
    },
    AlreadyClaimed {
        id: String,
        lane: String,
    },
    Blocked {
        id: String,
        open: Vec<String>,
    },
    ScopeConflict {
        id: String,
        other: String,
        paths: Vec<String>,
    },
    Unauthorized {
        id: String,
        claimant: Option<String>,
    },
    InvalidTransition {
        id: String,
        status: Status,
        action: &'static str,
    },
    HasDependents {
        id: String,
        dependent: String,
    },
    EmptyEdit,
    MissingDeps,
    UnknownDependency {
        id: String,
        dependency: String,
    },
    DuplicateDependency {
        id: String,
        dependency: String,
    },
    SelfDependency(String),
    Cycle {
        id: String,
    },
    EmptyTitle,
    InvalidScope(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "no task {id} on the board"),
            Self::Dropped(id) => write!(f, "task {id} is dropped"),
            Self::StaleRevision {
                id,
                expected,
                actual,
            } => write!(
                f,
                "task {id} is at revision {actual}, not the {expected} the call named; call board_list and use the revision it shows"
            ),
            Self::AlreadyClaimed { id, lane } => {
                write!(f, "task {id} is claimed by {lane}")
            }
            Self::Blocked { id, open } => {
                write!(f, "task {id} waits on {} still open", open.join(", "))
            }
            Self::ScopeConflict { id, other, paths } => write!(
                f,
                "task {id} writes {} which claimed task {other} also writes",
                paths.join(", ")
            ),
            Self::Unauthorized { id, claimant } => match claimant {
                Some(lane) => write!(
                    f,
                    "task {id} is claimed by {lane}; only that lane or the parent session changes it"
                ),
                None => write!(
                    f,
                    "task {id} has no claimant; only the parent session changes it"
                ),
            },
            Self::InvalidTransition { id, status, action } => write!(
                f,
                "task {id} is {}; {action} does not apply",
                status.as_str()
            ),
            Self::HasDependents { id, dependent } => {
                write!(f, "task {dependent} still depends on {id}")
            }
            Self::EmptyEdit => write!(f, "an edit names a title, a write scope, or both"),
            Self::MissingDeps => write!(f, "set_deps names no dependency list"),
            Self::UnknownDependency { id, dependency } => {
                write!(
                    f,
                    "task {id} names dependency {dependency}, which is not on the board"
                )
            }
            Self::DuplicateDependency { id, dependency } => {
                write!(f, "task {id} names dependency {dependency} twice")
            }
            Self::SelfDependency(id) => write!(f, "task {id} cannot depend on itself"),
            Self::Cycle { id } => write!(f, "task {id} would start a dependency cycle"),
            Self::EmptyTitle => write!(f, "a task needs a title"),
            Self::InvalidScope(path) => {
                write!(
                    f,
                    "invalid write scope {path}: name a path with no `..`, `.` or empty segment"
                )
            }
        }
    }
}

impl std::error::Error for Error {}

/// One parent session's tasks, in creation order. A new task is `pending` at revision 1.
#[derive(Debug, Clone, Default)]
pub struct Board {
    tasks: Vec<Task>,
    next: u64,
    /// Child lane id -> the lane that spawned it on this board; the spawning lane may release its child's claim.
    leads: BTreeMap<String, String>,
}

/// A board as it persists: its tasks and the counter the next task id comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Saved {
    pub tasks: Vec<Task>,
    pub next: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub leads: BTreeMap<String, String>,
}

impl Board {
    pub fn new() -> Self {
        Self {
            tasks: Vec::new(),
            next: 1,
            leads: BTreeMap::new(),
        }
    }

    pub fn saved(&self) -> Saved {
        Saved {
            tasks: self.tasks.clone(),
            next: self.next,
            leads: self.leads.clone(),
        }
    }

    /// Refuse a saved counter that is not above every task id, naming the id. The counter is not repaired.
    fn check_counter(&self, parent: &str) -> Result<(), String> {
        for task in &self.tasks {
            let number = task
                .id
                .strip_prefix("task-")
                .and_then(|n| n.parse::<u64>().ok());
            if number.is_some_and(|number| number >= self.next) {
                return Err(format!(
                    "board of {parent} has counter {} at or below task {}",
                    self.next, task.id
                ));
            }
        }
        Ok(())
    }

    pub fn restore(saved: Saved) -> Self {
        Self {
            tasks: saved.tasks,
            next: saved.next,
            leads: saved.leads,
        }
    }

    /// Record that `lead` spawned `child` on this board. Called when a lane is spawned under another lane on this board.
    pub fn record_lead(&mut self, child: &str, lead: &str) {
        self.leads.insert(child.to_owned(), lead.to_owned());
    }

    /// The (id, revision) of every task claimed by `lane`, in board order.
    pub fn held_by(&self, lane: &str) -> Vec<(String, u64)> {
        self.tasks
            .iter()
            .filter(|task| task.status == Status::Claimed && task.claimant.as_deref() == Some(lane))
            .map(|task| (task.id.clone(), task.revision))
            .collect()
    }

    pub fn tasks(&self) -> &[Task] {
        &self.tasks
    }

    pub fn get(&self, id: &str) -> Option<&Task> {
        self.tasks.iter().find(|task| task.id == id)
    }

    /// Add a pending task at revision 1. Its dependencies must already be on the board; nothing
    /// depends on the new task yet, so the graph cannot close a cycle here.
    pub fn add(
        &mut self,
        title: &str,
        deps: &[String],
        write_scope: &[String],
    ) -> Result<Task, Error> {
        let title = title.trim();
        if title.is_empty() {
            return Err(Error::EmptyTitle);
        }
        let mut seen = Vec::new();
        for id in deps {
            let dependency = self.get(id).ok_or_else(|| Error::UnknownDependency {
                id: title.to_owned(),
                dependency: id.clone(),
            })?;
            if dependency.status == Status::Dropped {
                return Err(Error::UnknownDependency {
                    id: title.to_owned(),
                    dependency: id.clone(),
                });
            }
            if seen.contains(id) {
                return Err(Error::DuplicateDependency {
                    id: title.to_owned(),
                    dependency: id.clone(),
                });
            }
            seen.push(id.clone());
        }
        let task = Task {
            id: format!("task-{}", self.next),
            title: title.to_owned(),
            deps: seen,
            write_scope: normalize_scope(write_scope)?,
            claimant: None,
            status: Status::Pending,
            revision: 1,
        };
        self.next += 1;
        self.tasks.push(task.clone());
        Ok(task)
    }

    /// Compare-and-set one change. `expected_revision` must be the task's current revision, so two
    /// lanes that read the same task cannot both land a change on it.
    pub fn update(
        &mut self,
        id: &str,
        expected_revision: u64,
        caller: &Caller,
        action: Action,
    ) -> Result<Task, Error> {
        let current = self
            .get(id)
            .cloned()
            .ok_or_else(|| Error::NotFound(id.to_owned()))?;
        if current.status == Status::Dropped {
            return Err(Error::Dropped(id.to_owned()));
        }
        if current.revision != expected_revision {
            return Err(Error::StaleRevision {
                id: id.to_owned(),
                expected: expected_revision,
                actual: current.revision,
            });
        }
        let mut next = current.clone();
        match &action {
            Action::Claim => {
                if let Some(claimant) = &next.claimant
                    && *claimant != caller.lane
                {
                    return Err(Error::AlreadyClaimed {
                        id: id.to_owned(),
                        lane: claimant.clone(),
                    });
                }
                if next.status != Status::Pending {
                    return Err(invalid(&next, &action));
                }
                let open = self.open_deps(&next);
                if !open.is_empty() {
                    return Err(Error::Blocked {
                        id: id.to_owned(),
                        open,
                    });
                }
                if let Some((other, paths)) = self.scope_conflict(&next) {
                    return Err(Error::ScopeConflict {
                        id: id.to_owned(),
                        other,
                        paths,
                    });
                }
                next.status = Status::Claimed;
                next.claimant = Some(caller.lane.clone());
            }
            Action::Release => {
                authorize(&current, caller, &self.leads)?;
                if next.status != Status::Claimed {
                    return Err(invalid(&next, &action));
                }
                next.status = Status::Pending;
                next.claimant = None;
            }
            Action::Complete => {
                authorize(&current, caller, &self.leads)?;
                if next.status != Status::Claimed {
                    return Err(invalid(&next, &action));
                }
                next.status = Status::Done;
            }
            Action::Reopen => {
                authorize(&current, caller, &self.leads)?;
                if next.status != Status::Done {
                    return Err(invalid(&next, &action));
                }
                next.status = Status::Pending;
                next.claimant = None;
            }
            Action::Edit { title, write_scope } => {
                authorize(&current, caller, &self.leads)?;
                if title.is_none() && write_scope.is_none() {
                    return Err(Error::EmptyEdit);
                }
                if let Some(title) = title {
                    let title = title.trim();
                    if title.is_empty() {
                        return Err(Error::EmptyTitle);
                    }
                    next.title = title.to_owned();
                }
                if let Some(scope) = write_scope {
                    next.write_scope = normalize_scope(scope)?;
                    if next.status == Status::Claimed
                        && let Some((other, paths)) = self.scope_conflict(&next)
                    {
                        return Err(Error::ScopeConflict {
                            id: id.to_owned(),
                            other,
                            paths,
                        });
                    }
                }
            }
            Action::SetDeps(deps) => {
                authorize(&current, caller, &self.leads)?;
                next.deps = self.validate_deps(&current, deps)?;
            }
            Action::Drop => {
                authorize(&current, caller, &self.leads)?;
                if let Some(dependent) = self
                    .tasks
                    .iter()
                    .find(|task| {
                        task.status != Status::Dropped
                            && task.id != current.id
                            && task.deps.contains(&current.id)
                    })
                    .map(|task| task.id.clone())
                {
                    return Err(Error::HasDependents {
                        id: id.to_owned(),
                        dependent,
                    });
                }
                next.status = Status::Dropped;
            }
        }
        next.revision = current.revision + 1;
        let stored = self
            .tasks
            .iter_mut()
            .find(|task| task.id == id)
            .expect("the task was found above");
        *stored = next.clone();
        Ok(next)
    }

    /// Whether every dependency of `task` is done: the condition a claim needs.
    pub fn ready(&self, task: &Task) -> bool {
        self.open_deps(task).is_empty()
    }

    /// The dependencies of `task` that are not done yet, in the order it names them.
    fn open_deps(&self, task: &Task) -> Vec<String> {
        task.deps
            .iter()
            .filter(|id| {
                self.get(id)
                    .is_none_or(|dependency| dependency.status != Status::Done)
            })
            .cloned()
            .collect()
    }

    /// The claimed task whose write scope overlaps `task`'s, with the paths both name.
    fn scope_conflict(&self, task: &Task) -> Option<(String, Vec<String>)> {
        for other in &self.tasks {
            if other.id == task.id || other.status != Status::Claimed {
                continue;
            }
            let shared: Vec<String> = task
                .write_scope
                .iter()
                .filter(|left| other.write_scope.iter().any(|right| overlap(left, right)))
                .cloned()
                .collect();
            if !shared.is_empty() {
                return Some((other.id.clone(), shared));
            }
        }
        None
    }

    /// Normalize a replacement dependency list: each id present, no repeats, no self-reference,
    /// and no cycle in the graph that would result.
    fn validate_deps(&self, task: &Task, deps: &[String]) -> Result<Vec<String>, Error> {
        let mut kept = Vec::new();
        for id in deps {
            if *id == task.id {
                return Err(Error::SelfDependency(task.id.clone()));
            }
            let dependency = self.get(id).ok_or_else(|| Error::UnknownDependency {
                id: task.id.clone(),
                dependency: id.clone(),
            })?;
            if dependency.status == Status::Dropped {
                return Err(Error::UnknownDependency {
                    id: task.id.clone(),
                    dependency: id.clone(),
                });
            }
            if kept.contains(id) {
                return Err(Error::DuplicateDependency {
                    id: task.id.clone(),
                    dependency: id.clone(),
                });
            }
            kept.push(id.clone());
        }
        self.assert_acyclic(task, &kept)?;
        Ok(kept)
    }

    /// Walk the graph from each dependency of the candidate, through the list it would hold, and
    /// refuse a walk that comes back to the task.
    fn assert_acyclic(&self, task: &Task, deps: &[String]) -> Result<(), Error> {
        let mut stack: Vec<&str> = deps.iter().map(String::as_str).collect();
        let mut seen: Vec<&str> = Vec::new();
        while let Some(id) = stack.pop() {
            if id == task.id {
                return Err(Error::Cycle {
                    id: task.id.clone(),
                });
            }
            if seen.contains(&id) {
                continue;
            }
            seen.push(id);
            if let Some(next) = self.get(id) {
                stack.extend(next.deps.iter().map(String::as_str));
            }
        }
        Ok(())
    }
}

fn invalid(task: &Task, action: &Action) -> Error {
    Error::InvalidTransition {
        id: task.id.clone(),
        status: task.status,
        action: action.name(),
    }
}

fn authorize(task: &Task, caller: &Caller, leads: &BTreeMap<String, String>) -> Result<(), Error> {
    if caller.owns(task, leads) {
        return Ok(());
    }
    Err(Error::Unauthorized {
        id: task.id.clone(),
        claimant: task.claimant.clone(),
    })
}

/// Two normalized prefixes overlap when either contains the other, compared by path component.
fn overlap(left: &str, right: &str) -> bool {
    left == right
        || left.starts_with(&format!("{right}/"))
        || right.starts_with(&format!("{left}/"))
}

/// Trim a write scope to normalized, de-duplicated prefixes.
fn normalize_scope(values: &[String]) -> Result<Vec<String>, Error> {
    let mut kept: Vec<String> = Vec::with_capacity(values.len());
    for value in values {
        let rooted = value.starts_with(['/', '\\']);
        let normalized = value
            .replace('\\', "/")
            .trim_end_matches('/')
            .trim_start_matches("./")
            .to_owned();
        // A leading `/` is the root of an absolute path, not an empty segment: check what follows it.
        let below_root = normalized.strip_prefix('/').unwrap_or(&normalized);
        let invalid = normalized.is_empty()
            || (!rooted && normalized.starts_with('/'))
            || below_root
                .split('/')
                .any(|segment| segment.is_empty() || segment == "." || segment == "..")
            || normalized
                .split_once(':')
                .is_some_and(|(head, _)| head.len() == 1);
        if invalid {
            return Err(Error::InvalidScope(value.clone()));
        }
        if !kept.contains(&normalized) {
            kept.push(normalized);
        }
    }
    Ok(kept)
}

/// One task and whether a claim could take it now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    #[serde(flatten)]
    pub task: Task,
    pub ready: bool,
}

/// One board operation, as the tools and the wire carry it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "call", rename_all = "snake_case")]
pub enum Call {
    List,
    Add {
        title: String,
        #[serde(default)]
        deps: Vec<String>,
        #[serde(default)]
        write_scope: Vec<String>,
    },
    Claim {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<u64>,
    },
    Update {
        id: String,
        revision: u64,
        action: UpdateAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        write_scope: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deps: Option<Vec<String>>,
    },
}

/// The named actions `Call::Update` carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateAction {
    Release,
    Complete,
    Reopen,
    Edit,
    SetDeps,
    Drop,
}

impl UpdateAction {
    fn action(
        self,
        title: Option<String>,
        write_scope: Option<Vec<String>>,
        deps: Option<Vec<String>>,
    ) -> Result<Action, Error> {
        Ok(match self {
            Self::Release => Action::Release,
            Self::Complete => Action::Complete,
            Self::Reopen => Action::Reopen,
            Self::Edit => Action::Edit { title, write_scope },
            Self::SetDeps => Action::SetDeps(deps.ok_or(Error::MissingDeps)?),
            Self::Drop => Action::Drop,
        })
    }
}

/// Where a run's board operations go. A chat on the daemon it calls is served by [`Local`]; a chat
/// in another process reaches the daemon's board through `frank_rpc::board::WireBoard`.
pub trait BoardLink {
    /// Run one call against `parent`'s board as `lane`. The whole board comes back, so the caller
    /// sees the task it changed and its revision without a second call.
    fn call(&self, parent: &str, lane: &str, call: Call) -> Result<Vec<View>, String>;
}

/// Where a board persists. The daemon attaches one at start: it loads every board the store holds
/// and saves each accepted change to it. A process with no store attached keeps its boards in
/// memory.
pub trait BoardStore: Send + Sync {
    /// Every board the store holds, keyed by its parent session.
    fn load(&self) -> Result<Vec<(String, Board)>, String>;
    /// Write the whole of `parent`'s board.
    fn save(&self, parent: &str, board: &Saved) -> Result<(), String>;
}

/// One unit of work for the ordered board writer.
type Job = Box<dyn FnOnce() + Send + 'static>;

/// The one background thread that runs every board save, in the order the saves were submitted.
struct BoardWriter {
    tx: Sender<Job>,
}

impl BoardWriter {
    fn global() -> &'static BoardWriter {
        static WRITER: OnceLock<BoardWriter> = OnceLock::new();
        WRITER.get_or_init(BoardWriter::start)
    }

    fn start() -> BoardWriter {
        let (tx, rx) = mpsc::channel::<Job>();
        // A failed spawn drops `rx`, so every save then fails with "board writer thread is gone".
        if let Err(error) = thread::Builder::new()
            .name("frank-board-writer".into())
            .spawn(move || writer_loop(rx))
        {
            eprintln!("frank-lanes: cannot start the board writer thread: {error}");
        }
        BoardWriter { tx }
    }
}

/// Run queued saves in order. A panicking job is reported and the loop keeps running the rest.
fn writer_loop(rx: mpsc::Receiver<Job>) {
    while let Ok(job) = rx.recv() {
        if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(job)) {
            let message = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            eprintln!("frank-lanes: board writer job panicked: {message}");
        }
    }
}

/// Queue one job on the board writer thread.
fn submit(job: Job) -> Result<(), ()> {
    BoardWriter::global().tx.send(job).map_err(|_| ())
}

/// Queue one job on the board writer thread and wait for its result. `None` when the writer thread
/// is gone or the job panicked.
fn submit_and_wait<R: Send + 'static>(job: impl FnOnce() -> R + Send + 'static) -> Option<R> {
    let (reply, result) = mpsc::channel();
    submit(Box::new(move || {
        let _ = reply.send(job());
    }))
    .ok()?;
    result.recv().ok()
}

/// Wait until every board save queued before this call has run. Board changes never wait for
/// their own save, so call this before a process exit or self-reload exec, which runs no
/// destructors.
pub fn flush() {
    let _ = submit_and_wait(|| ());
}

/// Every board the process holds, one per parent session. A change takes effect in memory at once
/// and is saved behind it: a save error reaches the next [`BoardService::apply`] on that board,
/// and a later successful save clears it.
pub struct BoardService {
    boards: Mutex<BTreeMap<String, Arc<Mutex<Board>>>>,
    store: Mutex<Option<Arc<dyn BoardStore>>>,
    /// Parent session -> the last save error of its board, written by the board writer thread.
    unsaved: Arc<Mutex<BTreeMap<String, String>>>,
}

impl BoardService {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            boards: Mutex::new(BTreeMap::new()),
            store: Mutex::new(None),
            unsaved: Arc::default(),
        })
    }

    /// Attach the store and load every board it holds. A board already in memory is kept; a store
    /// that fails to load fails the attach.
    pub fn attach(self: &Arc<Self>, store: Arc<dyn BoardStore>) -> Result<(), String> {
        let loaded = store.load()?;
        for (parent, board) in &loaded {
            board.check_counter(parent)?;
        }
        *lock(&self.store) = Some(Arc::clone(&store));
        let mut boards = lock(&self.boards);
        for (parent, board) in loaded {
            boards
                .entry(parent)
                .or_insert_with(|| Arc::new(Mutex::new(board)));
        }
        Ok(())
    }

    /// The board of `parent`, made on first use.
    pub fn board(&self, parent: &str) -> Arc<Mutex<Board>> {
        let mut boards = lock(&self.boards);
        Arc::clone(
            boards
                .entry(parent.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(Board::new()))),
        )
    }

    /// Run one call against `parent`'s board as `lane`, and answer the whole board. When the last
    /// save of this board failed, a call that writes is not applied: the board is queued to be
    /// saved again and the error is returned, so the caller repeats the call. [`Call::List`]
    /// answers the board in memory, leaving the error for the next write and queuing no save.
    pub fn apply(&self, parent: &str, lane: &str, call: Call) -> Result<Vec<View>, String> {
        let board = self.board(parent);
        let mut board = board.lock().unwrap_or_else(PoisonError::into_inner);
        let writes = !matches!(call, Call::List);
        let unsaved = if writes {
            lock(&self.unsaved).remove(parent)
        } else {
            None
        };
        if let Some(error) = unsaved {
            let current = board.clone();
            self.commit(parent, &mut board, current)?;
            return Err(format!(
                "the board of {parent} was not saved: {error}; it is being saved again, repeat the call"
            ));
        }
        let caller = Caller::new(lane, parent);
        let mut next = board.clone();
        match call {
            Call::List => {}
            Call::Add {
                title,
                deps,
                write_scope,
            } => {
                next.add(&title, &deps, &write_scope)
                    .map_err(|error| error.to_string())?;
            }
            Call::Claim { id, revision } => {
                let revision = match revision {
                    Some(revision) => revision,
                    None => next
                        .get(&id)
                        .map(|task| task.revision)
                        .ok_or_else(|| Error::NotFound(id.clone()).to_string())?,
                };
                next.update(&id, revision, &caller, Action::Claim)
                    .map_err(|error| error.to_string())?;
            }
            Call::Update {
                id,
                revision,
                action,
                title,
                write_scope,
                deps,
            } => {
                let action = action
                    .action(title, write_scope, deps)
                    .map_err(|error| error.to_string())?;
                next.update(&id, revision, &caller, action)
                    .map_err(|error| error.to_string())?;
            }
        }
        if writes {
            self.commit(parent, &mut board, next)?;
        }
        Ok(views(&board))
    }

    /// Queue the save of `next` as `parent`'s board on the ordered board writer thread, then make
    /// it the in-memory board at once without waiting for the write. Every board save runs on the
    /// one FIFO writer thread, so a save queued earlier lands before this one. A failed save is
    /// logged and recorded for the next [`Self::apply`] on this board; a later successful save
    /// clears it. A gone writer thread is returned at once and leaves the board as it was.
    ///
    /// A board with no tasks is not saved. Tasks are never removed, only marked
    /// [`Status::Dropped`], so such a board never had one; the first task's save writes the whole
    /// board, including the lineage held in memory. Lineage of a board without tasks does not
    /// survive a restart.
    fn commit(&self, parent: &str, board: &mut Board, next: Board) -> Result<(), String> {
        let store = lock(&self.store).clone();
        if let Some(store) = store
            && !next.tasks.is_empty()
        {
            let saved = next.saved();
            let board_parent = parent.to_owned();
            let unsaved = Arc::clone(&self.unsaved);
            submit(Box::new(move || match store.save(&board_parent, &saved) {
                Ok(()) => {
                    lock(&unsaved).remove(&board_parent);
                }
                Err(error) => {
                    eprintln!("frank-lanes: board {board_parent} save failed: {error}");
                    lock(&unsaved).insert(board_parent, error);
                }
            }))
            .map_err(|()| format!("board {parent} save failed: the board writer thread is gone"))?;
        }
        *board = next;
        Ok(())
    }

    /// Record that `lead` spawned `child` on `parent`'s board. Idempotent: an existing lineage is left as it is.
    /// The save is only queued: a failed write reaches the next [`Self::apply`] on this board.
    pub fn record_lead(&self, parent: &str, child: &str, lead: &str) -> Result<(), String> {
        let handle = self.board(parent);
        let mut board = lock(&handle);
        if board.leads.get(child).map(String::as_str) == Some(lead) {
            return Ok(());
        }
        let mut next = board.clone();
        next.record_lead(child, lead);
        self.commit(parent, &mut board, next)
    }

    /// Release every claim `lane` holds on every board. A lane that settles without completing its
    /// claimed task releases it; a claimant id is unique, so only that lane's own claims match.
    pub fn release_lane(&self, lane: &str) -> Result<(), String> {
        let boards: Vec<(String, Arc<Mutex<Board>>)> = lock(&self.boards)
            .iter()
            .map(|(parent, board)| (parent.clone(), Arc::clone(board)))
            .collect();
        // Every board is attempted: one failed save must not leave the lane's claims on the others held.
        let mut failed = None;
        for (parent, handle) in boards {
            let mut board = lock(&handle);
            let held = board.held_by(lane);
            if held.is_empty() {
                continue;
            }
            let mut next = board.clone();
            let released = held
                .into_iter()
                .try_for_each(|(id, revision)| {
                    next.update(&id, revision, &Caller::new(lane, &parent), Action::Release)
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                })
                .and_then(|()| self.commit(&parent, &mut board, next));
            if let Err(message) = released {
                failed.get_or_insert(message);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Every board with its tasks, ordered by parent session id.
    pub fn snapshot(&self) -> Vec<Snapshot> {
        let boards: Vec<(String, Arc<Mutex<Board>>)> = lock(&self.boards)
            .iter()
            .map(|(parent, board)| (parent.clone(), Arc::clone(board)))
            .collect();
        boards
            .into_iter()
            .map(|(parent, board)| {
                let board = lock(&board);
                Snapshot {
                    parent,
                    tasks: views(&board),
                }
            })
            .collect()
    }
}

/// One parent session's board as the wire and `frank lane board` read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub parent: String,
    pub tasks: Vec<View>,
}

/// Every live task on `board`, in creation order, with its readiness.
fn views(board: &Board) -> Vec<View> {
    board
        .tasks()
        .iter()
        .filter(|task| task.status != Status::Dropped)
        .map(|task| View {
            ready: task.status == Status::Pending && board.ready(task),
            task: task.clone(),
        })
        .collect()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The boards of the process that hosts the sessions: under the daemon, every session it serves.
static SHARED: LazyLock<Arc<BoardService>> = LazyLock::new(BoardService::new);

pub fn shared() -> Arc<BoardService> {
    Arc::clone(&SHARED)
}

/// The link a chat hosted by the process that owns the boards uses.
pub fn local() -> Rc<dyn BoardLink> {
    Rc::new(Local { service: shared() })
}

/// The in-process link: the one the daemon serves its own lanes and sessions with.
pub struct Local {
    service: Arc<BoardService>,
}

impl BoardLink for Local {
    fn call(&self, parent: &str, lane: &str, call: Call) -> Result<Vec<View>, String> {
        self.service.apply(parent, lane, call)
    }
}

/// The link cell a chat, its subagents and its board tools share. A chat fills it from the lane
/// spawner it was built with, because the board lives on the daemon those lanes live on.
pub type Slot = Rc<RefCell<Option<Rc<dyn BoardLink>>>>;

/// The board as one agent's tools see it: the link, the parent session whose board it acts on, and
/// the lane it answers to.
#[derive(Clone)]
pub struct Mount {
    pub link: Slot,
    pub parent: String,
    pub lane: String,
}

impl Mount {
    pub fn new(parent: impl Into<String>, lane: impl Into<String>) -> Self {
        Self {
            link: Rc::default(),
            parent: parent.into(),
            lane: lane.into(),
        }
    }

    /// Run one call against this mount's board.
    pub fn call(&self, call: Call) -> Result<Vec<View>, String> {
        let Some(link) = self.link.borrow().clone() else {
            return Err("the board is on the daemon, and this run has no lane spawner".to_owned());
        };
        link.call(&self.parent, &self.lane, call)
    }
}

