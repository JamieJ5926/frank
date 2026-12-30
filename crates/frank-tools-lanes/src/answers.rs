//! The answers to `ask` calls the model is not waiting on. Each answer is a user message that
//! waits here until the agent's steering poll or the idle wake takes it, the same two hooks job
//! completions use (`background_jobs` and `WakeWatch`). The inbox is the queue for delivery: a
//! question is hidden only while its answer is queued here, and a chat is held awake only by a queued
//! answer. The job journal is the durable copy of an answer until the transcript has it, so a
//! restart can queue it again.

use std::collections::VecDeque;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use frank_archive::session_archive;
use frank_settings::decision::DecisionSettings;
use frank_settings::judge::JudgeSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_tools::jobs::Jobs;
use frank_types::{Message, UserMessage, UserMessageContent};
use tokio::sync::watch;

use crate::spawn_host::{SpawnHost, SpawnSource};

pub struct AnswerInbox {
    jobs: OnceLock<Arc<Jobs>>,
    /// Each queued answer with the ask it answers, in push order.
    messages: Mutex<Vec<(String, Message)>>,
    /// Bumped on every push, so a waiter wakes when an answer lands.
    generation: watch::Sender<u64>,
}

impl Default for AnswerInbox {
    fn default() -> Self {
        Self {
            jobs: OnceLock::new(),
            messages: Mutex::new(Vec::new()),
            generation: watch::channel(0).0,
        }
    }
}

impl AnswerInbox {
    /// Binds the registry this inbox journals answers to. The ask tool holds this inbox before the
    /// chat's registry exists, so the chat binds it once it has one. A rebuilt chat binds the registry
    /// it reuses, so the first binding stands.
    pub fn bind_jobs(&self, jobs: &Arc<Jobs>) {
        let _ = self.jobs.set(Arc::clone(jobs));
    }

    /// Journals the answer, then queues it.
    pub fn push_answer(&self, ask: &str, body: &str) {
        self.jobs
            .get()
            .expect("an answer reaches an inbox only after its chat binds the job registry")
            .journal_answer(ask, body);
        self.queue(ask, body);
    }

    /// Queues an answer the journal already holds, as a restart finds it. Nothing is written.
    pub fn restore_answer(&self, ask: &str, body: &str) {
        self.queue(ask, body);
    }

    fn queue(&self, ask: &str, body: &str) {
        self.messages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((ask.to_owned(), user_text(body)));
        self.generation.send_modify(|generation| *generation += 1);
    }

    /// Whether any answer is queued and not yet drained.
    pub fn has_queued(&self) -> bool {
        !self
            .messages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }

    /// Whether an answer to `ask` is queued and not yet drained.
    pub fn queued(&self, ask: &str) -> bool {
        self.messages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|(queued, _)| queued == ask)
    }

    /// Every answer pushed since the last drain, in push order.
    pub fn drain(&self) -> Vec<Message> {
        std::mem::take(&mut *self.messages.lock().unwrap_or_else(PoisonError::into_inner))
            .into_iter()
            .map(|(_, message)| message)
            .collect()
    }

    pub fn settled_watch(&self) -> watch::Receiver<u64> {
        self.generation.subscribe()
    }
}

/// A user message holding `body`.
fn user_text(body: &str) -> Message {
    Message::User(UserMessage {
        content: UserMessageContent::Text(body.to_owned()),
        timestamp: frank_types::now_ms(),
    })
}

/// Whether `path` sits exactly one directory below a `sessions` directory.
fn root_transcript(path: &Path) -> bool {
    let components: Vec<Component<'_>> = path.components().collect();
    if components.len() < 3 {
        return false;
    }
    match components[components.len() - 3] {
        Component::Normal(c) => c == "sessions",
        _ => false,
    }
}

/// Runs `work` on tokio's blocking pool, detached, so the turn never waits for it and the daemon's
/// single thread never blocks on the judge or SQLite.
fn detach(work: impl FnOnce() + Send + 'static) {
    drop(tokio::task::spawn_blocking(work));
}

/// Records what the reply that just finished did with each ask of the message it answered; a root session file only; a failure is the warning it returns, never a failed turn.
pub fn record_ask_outcomes(setup: &dyn SpawnHost, session_file: &Path) -> Option<String> {
    if !root_transcript(session_file) {
        return None;
    }

    let search = setup.settings().get::<SessionSearchSettings>();
    if !search.enabled {
        return None;
    }
    // The archive pass keys a file by its canonical path, so a second spelling of the same file
    // (`/tmp` for `/private/tmp`, a symlinked project) must resolve to that path first.
    // A new session's first write may still be queued for the transcript writer.
    frank_session::session::store::flush_transcript_writer();
    let session_file = match std::fs::canonicalize(session_file) {
        Ok(path) => path,
        Err(error) => {
            return Some(format!(
                "ask outcomes: {}: {error:#}",
                session_file.display()
            ))
        }
    };
    let session_file = session_file.as_path();
    let decision = setup.settings().get::<DecisionSettings>();
    let judge = setup.settings().get::<JudgeSettings>();

    let archive =
        match session_archive::archive_path(setup.agent_dir(), search.archive_path.as_deref()) {
            Ok(path) => path,
            Err(error) => return Some(format!("ask outcomes: {error:#}")),
        };

    let conn = match session_archive::open(&archive, search.archive_busy_timeout_ms) {
        Ok(conn) => conn,
        Err(error) => return Some(format!("ask outcomes: {error:#}")),
    };

    if let Err(error) = session_archive::archive_one(
        &conn, session_file, setup.agent_dir(), setup.settings()
    ) {
        return Some(format!("ask outcomes: {error:#}"));
    }

    session_archive::ask_outcomes::record(
        &conn,
        decision,
        judge,
        &|| setup.open_judge(),
        &session_file.to_string_lossy(),
    )
}

/// Ask outcome writes running at once; each may wait for the archive write lock on a blocking thread.
const ASK_WORKERS: usize = 4;
/// Finished turns waiting for a worker.
const ASK_QUEUE: usize = 65536;

struct AskQueue {
    jobs: VecDeque<(Arc<dyn SpawnSource + Send + Sync>, PathBuf)>,
    workers: usize,
}

static ASKS: Mutex<AskQueue> = Mutex::new(AskQueue {
    jobs: VecDeque::new(),
    workers: 0,
});

/// When the runtime began to stop.
static STOPPED: OnceLock<Instant> = OnceLock::new();

fn asks() -> MutexGuard<'static, AskQueue> {
    ASKS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Held by a task that never finishes, so it drops when the runtime stops, before the runtime waits
/// for the running blocking tasks.
struct StopWatch;

impl Drop for StopWatch {
    fn drop(&mut self) {
        let _ = STOPPED.set(Instant::now());
    }
}

/// Frees the slot of a worker that panicked, so the next job can start another.
struct WorkerSlot;

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        if std::thread::panicking() {
            asks().workers -= 1;
        }
    }
}

/// Records queued jobs until none are left. Once the runtime has been stopping for longer than the
/// archive busy timeout, the rest are left to the next archive pass, so they do not hold the stop.
fn drain_asks() {
    let _slot = WorkerSlot;
    loop {
        let (setup, session_file) = {
            let mut asks = asks();
            let Some(job) = asks.jobs.pop_front() else {
                asks.workers -= 1;
                return;
            };
            job
        };
        let host = setup.current();
        if let Some(stopped) = STOPPED.get() {
            let search = host.settings().get::<SessionSearchSettings>();
            if stopped.elapsed() > Duration::from_millis(search.archive_busy_timeout_ms) {
                let left = {
                    let mut asks = asks();
                    let left = 1 + asks.jobs.len();
                    asks.jobs.clear();
                    left
                };
                eprintln!(
                    "frank: warning: ask outcomes: stopping, {left} ask outcomes are left to the next archive pass"
                );
                continue;
            }
        }
        if let Some(warning) = record_ask_outcomes(&*host, &session_file) {
            eprintln!("frank: warning: {warning}");
        }
    }
}

/// Queues `record_ask_outcomes` for at most `ASK_WORKERS` detached blocking tasks; its warning is printed, since nothing waits for it.
pub fn record_ask_outcomes_detached(
    setup: std::sync::Arc<dyn SpawnSource + Send + Sync>,
    session_file: std::path::PathBuf,
) {
    if !root_transcript(&session_file) {
        return;
    }
    static WATCH: Once = Once::new();
    WATCH.call_once(|| {
        let watch = StopWatch;
        drop(tokio::spawn(async move {
            let _watch = watch;
            std::future::pending::<()>().await;
        }));
    });
    let start = {
        let mut asks = asks();
        if asks.jobs.len() >= ASK_QUEUE {
            drop(asks);
            eprintln!(
                "frank: warning: ask outcomes: {}: the queue is full, left to the next archive pass",
                session_file.display()
            );
            return;
        }
        asks.jobs.push_back((setup, session_file));
        let start = asks.workers < ASK_WORKERS;
        if start {
            asks.workers += 1;
        }
        start
    };
    if start {
        detach(drain_asks);
    }
}

