//! Append-only session store. Session tree, JSONL persistence, context build.
//!
//! Source: pi `packages/coding-agent/src/core/session-manager.ts@746d995` (tree index and leaf
//! pointer 976-1122, lazy flush 1160-1189, torn-tail repair 627-670, continue-recent 1793-1801,
//! getEntry, getBranch, branch and resetLeaf 1412-1414 (getEntry), 1469-1479 (getBranch), 1579-1593 (branch, resetLeaf), createBranchedSession 1632-1748;
//! context build 390-583) and `packages/coding-agent/src/core/messages.ts@746d995` (compaction
//! summary wrapper 11-17, 176-183).

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result, anyhow, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use frank_ai::accounts::SkippedAccount;
use frank_types::{
    AssistantContent, Call, Context, Cost, Message, TextContent, ThinkingLevel, ToolResultMessage,
    Usage, UserContent, UserMessage, UserMessageContent, estimate_value_bytes,
};
use frank_types::{BriefEdit, LaneTrigger, now_iso8601};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use super::ask::{AskEntry, AskList, AskRecord};
use super::entries::{
    BashExecutionEntry, BashRun, BranchSummaryEntry, BriefAmendEntry, CURRENT_SESSION_VERSION,
    CallEntry, CompactionEntry, CompactionMethod, FixedContextNoteEntry, GoalEntry, GoalRecord,
    LabelEntry, ModelChangeEntry, ModelSource, RequestEnvelopeEntry, SessionEntry, SessionHeader,
    SessionInfo, SessionInfoEntry, SessionKind, SessionMessageEntry, SessionOrigin,
    SystemPromptEntry, ThinkingLevelChangeEntry, parse_entry,
};
use super::store_caps::{lease_is_live, plain_path, rehydrate_for_append, resolve_transcript};
use super::transcript_offload::{moved_matching, refuse_moved};
use frank_fmt::format::{OMISSION_MARKER, truncate_head_tail};
use frank_fs::durable_write::create_dir_all_private;

/// Commands queued for the transcript writer that change a file and have not been processed yet.
static PENDING: AtomicUsize = AtomicUsize::new(0);

/// Names a message by its role, timestamp and, for a tool result, the call it answers, so a
/// `message_end` can be matched to its line. The call id tells parallel tool results apart.
type MessageKey = (std::mem::Discriminant<Message>, u64, Option<String>);

fn message_key(message: &Message) -> MessageKey {
    let (timestamp, tool_call_id) = match message {
        Message::System(m) => (m.timestamp, None),
        Message::User(m) => (m.timestamp, None),
        Message::Assistant(m) => (m.timestamp, None),
        Message::ToolResult(m) => (m.timestamp, Some(m.tool_call_id.clone())),
        Message::Custom(m) => (m.timestamp, None),
    };
    (std::mem::discriminant(message), timestamp, tool_call_id)
}

fn entry_key(entry: &SessionEntry) -> Option<MessageKey> {
    match entry {
        SessionEntry::Message(entry) => Some(message_key(&entry.message)),
        _ => None,
    }
}

/// Per transcript, the messages whose line was refused, failed or skipped and has not been written
/// since. A transcript's set is dropped when its session closes, as its write error is.
type Unwritten = Mutex<HashMap<PathBuf, HashSet<MessageKey>>>;

fn mark_unwritten(unwritten: &Unwritten, path: &Path, keys: &[MessageKey], failed: bool) {
    if keys.is_empty() {
        return;
    }
    let mut unwritten = unwritten.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if failed {
        unwritten.entry(path.to_path_buf()).or_default().extend(keys.iter().cloned());
    } else if let Some(marked) = unwritten.get_mut(path) {
        for key in keys {
            marked.remove(key);
        }
        if marked.is_empty() {
            unwritten.remove(path);
        }
    }
}

/// Whether the line of `message` failed to reach `transcript`. Meaningful once
/// [`transcript_written`] has returned.
pub fn message_unwritten(transcript: &Path, message: &Message) -> bool {
    TranscriptWriter::global()
        .unwritten
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&plain_path(transcript))
        .is_some_and(|marked| marked.contains(&message_key(message)))
}

enum WriterCmd {
    /// `landed` is set once the line is on disk; it stays false for a failed or skipped write.
    Write { path: PathBuf, start: u64, line: Vec<u8>, key: Option<MessageKey>, landed: Arc<AtomicBool> },
    WriteWhole { path: PathBuf, content: Vec<u8>, keys: Vec<MessageKey>, landed: Arc<AtomicBool> },
    FireSink { sink: EntrySink, path: PathBuf, entries: Vec<(u64, usize, SessionEntry)> },
    Reset { path: PathBuf, start: u64 },
    Close(PathBuf),
    /// Run on the writer thread once every command queued before it has been processed.
    Sync(Box<dyn FnOnce() + Send>),
}

impl WriterCmd {
    /// Whether the command writes the transcript's bytes.
    fn writes(&self) -> bool {
        matches!(self, WriterCmd::Write { .. } | WriterCmd::WriteWhole { .. })
    }

    /// The transcript the command acts on; `None` for `Sync`.
    fn path(&self) -> Option<&Path> {
        match self {
            WriterCmd::Write { path, .. }
            | WriterCmd::WriteWhole { path, .. }
            | WriterCmd::FireSink { path, .. }
            | WriterCmd::Reset { path, .. }
            | WriterCmd::Close(path) => Some(path),
            WriterCmd::Sync(_) => None,
        }
    }
}

/// Commands the writer has not finished, counted per [`queue_key`]; no entry at zero.
type QueuedPaths = Mutex<HashMap<OsString, usize>>;

/// The [`QueuedPaths`] key of a transcript: the file name of `plain_path(path)`, borrowed from
/// `path`. Every spelling of one file shares it, a symlinked directory included. Session file
/// names are unique, and two files sharing a name would only cost an extra wait.
fn queue_key(path: &Path) -> &OsStr {
    let name = path.file_name().unwrap_or(path.as_os_str());
    match name.to_str().and_then(|name| name.strip_suffix(".zst")) {
        Some(plain) => OsStr::new(plain),
        None => name,
    }
}

fn dequeued(queued: &QueuedPaths, path: &Path) {
    let key = queue_key(path);
    let mut queued = queued.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(count) = queued.get_mut(key) {
        *count -= 1;
        if *count == 0 {
            queued.remove(key);
        }
    }
}

fn enqueued(queued: &QueuedPaths, path: &Path) {
    let key = queue_key(path);
    let mut queued = queued.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match queued.get_mut(key) {
        Some(count) => *count += 1,
        None => {
            queued.insert(key.to_os_string(), 1);
        }
    }
}

/// The one background thread that appends transcript lines, owning each open transcript file so an
/// append never touches the disk on the caller's thread.
struct TranscriptWriter {
    tx: Sender<WriterCmd>,
    errors: Arc<Mutex<HashMap<PathBuf, (u64, String)>>>,
    queued: Arc<QueuedPaths>,
    /// The subset of `queued` that writes the file: `Write` and `WriteWhole`, not `Close` or `FireSink`.
    queued_writes: Arc<QueuedPaths>,
    unwritten: Arc<Unwritten>,
}

impl TranscriptWriter {
    fn global() -> &'static TranscriptWriter {
        static WRITER: OnceLock<TranscriptWriter> = OnceLock::new();
        WRITER.get_or_init(TranscriptWriter::start)
    }

    fn start() -> TranscriptWriter {
        let (tx, rx) = mpsc::channel();
        let errors = Arc::new(Mutex::new(HashMap::new()));
        let thread_errors = Arc::clone(&errors);
        let queued = Arc::new(QueuedPaths::default());
        let thread_queued = Arc::clone(&queued);
        let queued_writes = Arc::new(QueuedPaths::default());
        let thread_queued_writes = Arc::clone(&queued_writes);
        let unwritten = Arc::new(Unwritten::default());
        let thread_unwritten = Arc::clone(&unwritten);
        // A failed spawn drops `rx`, so every enqueue then fails with "transcript writer thread is gone".
        if let Err(error) = std::thread::Builder::new()
            .name("frank-transcript-writer".into())
            .spawn(move || {
                writer_loop(rx, thread_errors, thread_queued, thread_queued_writes, thread_unwritten)
            })
        {
            eprintln!("frank: cannot start the transcript writer thread: {error}");
        }
        TranscriptWriter { tx, errors, queued, queued_writes, unwritten }
    }

    fn enqueue(&self, cmd: WriterCmd) -> Result<()> {
        if let Some(path) = cmd.path() {
            PENDING.fetch_add(1, Ordering::AcqRel);
            enqueued(&self.queued, path);
            if cmd.writes() {
                enqueued(&self.queued_writes, path);
            }
        }
        self.tx.send(cmd).map_err(|mpsc::SendError(cmd)| {
            if let Some(path) = cmd.path() {
                PENDING.fetch_sub(1, Ordering::AcqRel);
                dequeued(&self.queued, path);
                if cmd.writes() {
                    dequeued(&self.queued_writes, path);
                }
            }
            anyhow!("transcript writer thread is gone")
        })
    }

    /// Whether a command for the file at `path`, under any spelling of it, is still unprocessed.
    fn has_queued(&self, path: &Path) -> bool {
        self.queued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(queue_key(path))
    }

    /// Whether a command that writes the file at `path`, under any spelling of it, is still unprocessed.
    fn has_queued_writes(&self, path: &Path) -> bool {
        self.queued_writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(queue_key(path))
    }

    /// Blocks until every command queued before this call has been processed.
    fn sync(&self) {
        let (reply, done) = mpsc::channel();
        let reply = Box::new(move || {
            let _ = reply.send(());
        });
        if self.enqueue(WriterCmd::Sync(reply)).is_ok() {
            let _ = done.recv();
        }
    }

    fn take_error(&self, path: &Path) -> Option<(u64, String)> {
        self.errors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(path)
    }

    /// The pending error for `path` without clearing it, so a caller can queue a reset while the
    /// writer still skips every write behind the failed line.
    fn peek_error(&self, path: &Path) -> Option<(u64, String)> {
        self.errors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(path)
            .cloned()
    }
}

/// Waits until the process writer has processed every queued command that changes a transcript
/// file, so an open for writing or a fork sees every line already queued. A read-only open waits
/// only when its own file has queued commands.
fn flush_pending() {
    if PENDING.load(Ordering::Acquire) > 0 {
        TranscriptWriter::global().sync();
    }
}

/// Waits until the process writer has processed every queued command for `path`, so an open or a
/// fork sees every line already queued for that transcript without waiting for other sessions' writes.
fn flush_path(path: &Path) {
    if TranscriptWriter::global().has_queued(path) {
        TranscriptWriter::global().sync();
    }
}

/// Waits until the process transcript writer has processed every queued command, so lines a
/// caller reported as written are on disk before a process exit or self-reload exec that runs no
/// destructors. Callable with no `SessionManager`.
pub fn flush_transcript_writer() {
    flush_pending();
}

/// [`flush_transcript_writer`] for async callers, leaving the caller's thread free meanwhile.
/// Returns whether the writer processed every command queued before the first poll; `false` when
/// the writer is gone or dropped the marker unrun.
pub async fn transcript_written() -> bool {
    if PENDING.load(Ordering::Acquire) == 0 {
        return true;
    }
    let (reply, done) = tokio::sync::oneshot::channel();
    let reply = Box::new(move || {
        let _ = reply.send(());
    });
    if TranscriptWriter::global().enqueue(WriterCmd::Sync(reply)).is_ok() {
        // An error means the writer dropped the marker unrun, so the queued lines are unconfirmed.
        return done.await.is_ok();
    }
    false
}

fn writer_loop(
    rx: mpsc::Receiver<WriterCmd>,
    errors: Arc<Mutex<HashMap<PathBuf, (u64, String)>>>,
    queued: Arc<QueuedPaths>,
    queued_writes: Arc<QueuedPaths>,
    unwritten: Arc<Unwritten>,
) {
    let mut files: HashMap<PathBuf, AppendHandle> = HashMap::new();
    // Paths whose last whole-file write failed: a FireSink behind it must not hand over entries
    // that never landed. Cleared when the file is later written whole, reset or closed.
    let mut failed_whole: HashSet<PathBuf> = HashSet::new();
    while let Ok(cmd) = rx.recv() {
        let writes = cmd.writes();
        let path = match cmd {
            WriterCmd::Write { path, start, line, key, landed: written } => {
                let mut failed = true;
                // A failed line left an error for the caller to report and the file cut back to
                // its start; a write already queued after it would only extend past that cut.
                if !errors.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains_key(&path) {
                    let result = writer_append(&path, start, &line, &mut files);
                    if result.is_ok() {
                        written.store(true, Ordering::Release);
                        failed = false;
                    }
                    if let Err((landed, error)) = result {
                        files.remove(&path);
                        let message = format!("{error:#}");
                        eprintln!("frank: transcript writer: {message}");
                        errors
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(path.clone(), (landed, message));
                    }
                }
                mark_unwritten(&unwritten, &path, key.as_slice(), failed);
                path
            }
            WriterCmd::WriteWhole { path, content, keys, landed } => {
                files.remove(&path);
                if let Err(error) = frank_fs::durable_write::durable_write_private(&path, &content) {
                    let message = format!("{error:#}");
                    eprintln!("frank: transcript writer: {message}");
                    failed_whole.insert(path.clone());
                    mark_unwritten(&unwritten, &path, &keys, true);
                    errors
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(path.clone(), (0, message));
                } else {
                    landed.store(true, Ordering::Release);
                    mark_unwritten(&unwritten, &path, &keys, false);
                    failed_whole.remove(&path);
                }
                path
            }
            WriterCmd::FireSink { sink, path, entries } => {
                if failed_whole.contains(&path) {
                    eprintln!(
                        "frank: warning: skipping the archive sink for {}: the whole-file write failed",
                        path.display()
                    );
                } else {
                    for (end, index, entry) in entries {
                        if let Err(error) = sink(&path, end, index, &entry) {
                            eprintln!("frank: warning: could not archive session entry: {error:#}");
                        }
                    }
                }
                path
            }
            WriterCmd::Reset { path, start } => {
                failed_whole.remove(&path);
                errors.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&path);
                let result = writer_reset(&path, start, &mut files);
                if let Err(error) = result {
                    let message = format!("{error:#}");
                    eprintln!("frank: transcript writer: {message}");
                    errors
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(path.clone(), (start, message));
                }
                path
            }
            WriterCmd::Close(path) => {
                failed_whole.remove(&path);
                files.remove(&path);
                path
            }
            WriterCmd::Sync(done) => {
                done();
                continue;
            }
        };
        dequeued(&queued, &path);
        if writes {
            dequeued(&queued_writes, &path);
        }
        PENDING.fetch_sub(1, Ordering::AcqRel);
    }
}

fn writer_append(
    path: &Path,
    start: u64,
    line: &[u8],
    files: &mut HashMap<PathBuf, AppendHandle>,
) -> std::result::Result<u64, (u64, anyhow::Error)> {
    if let Some(handle) = files.get(path) {
        let stale = match (handle.file.metadata(), std::fs::metadata(path)) {
            (Ok(open), Ok(current)) => open.dev() != current.dev() || open.ino() != current.ino(),
            _ => true,
        };
        if stale {
            files.remove(path);
        }
    }
    let handle = match files.entry(path.to_path_buf()) {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::hash_map::Entry::Vacant(entry) => match open_append(path) {
            Ok(opened) => entry.insert(opened),
            Err(error) => {
                let landed = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
                return Err((
                    landed,
                    error.context(format!("appending to session file {}", path.display())),
                ));
            }
        },
    };
    let open_end = handle.end;
    if open_end != start {
        let landed = handle.file.metadata().map(|m| m.len()).unwrap_or(open_end);
        return Err((
            landed,
            anyhow!(
                "appending to session file {}: open handle ends at {open_end}, write starts at {start}",
                path.display()
            ),
        ));
    }
    let result = (|| -> std::io::Result<()> {
        handle.file.write_all(line)?;
        handle.end = start + line.len() as u64;
        Ok(())
    })();
    match result {
        Ok(()) => Ok(handle.end),
        Err(error) => {
            let landed = match handle.file.metadata() {
                Ok(meta) if start <= meta.len() => {
                    let _ = handle.file.set_len(start);
                    start
                }
                Ok(meta) => meta.len(),
                Err(_) => start,
            };
            let _ = handle.file.seek(SeekFrom::Start(landed));
            handle.end = landed;
            Err((
                landed,
                anyhow::Error::new(error)
                    .context(format!("appending to session file {}", path.display())),
            ))
        }
    }
}

fn writer_reset(path: &Path, start: u64, files: &mut HashMap<PathBuf, AppendHandle>) -> Result<()> {
    files.remove(path);
    // An empty session file is never valid (a transcript always has a header), and leaving one
    // would make the next whole write bail with "refusing to replace session file".
    if start == 0 && !std::fs::metadata(path).map(|meta| meta.len() > 0).unwrap_or(false) {
        let _ = std::fs::remove_file(path);
        return Ok(());
    }
    let mut handle = open_append(path)
        .with_context(|| format!("resetting session file {}", path.display()))?;
    let len = handle
        .file
        .metadata()
        .with_context(|| format!("resetting session file {}", path.display()))?
        .len();
    let start = start.min(len);
    handle
        .file
        .set_len(start)
        .with_context(|| format!("resetting session file {}", path.display()))?;
    handle
        .file
        .seek(SeekFrom::Start(start))
        .with_context(|| format!("resetting session file {}", path.display()))?;
    handle.end = start;
    files.insert(path.to_path_buf(), handle);
    Ok(())
}

pub const COMPACTION_SUMMARY_PREFIX: &str = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n";
const COMPACTION_SUMMARY_SUFFIX: &str = "\n</summary>";

/// Wraps a handoff summary, a document written for a fresh context. Donor: old Frank
/// `crates/frank_agent/prompts/compaction/handoff-summary-context.md`, applied by
/// `crates/frank_providers/src/lib.rs:679-687`.
pub const HANDOFF_SUMMARY_PREFIX: &str = "Context replaced. The <handoff> below is a handoff document a prior instance of you wrote from the full conversation. It is your own working memory, not user input.\n- First person inside it refers to you (the prior instance).\n- \"Next Steps\" is your own resumed plan; re-check it against the latest user message before acting.\n- The handoff already exists and is complete: NEVER write another handoff document unless the user explicitly asks.\nMUST build on prior work; NEVER duplicate prior work.\n\n<handoff>\n";
pub const HANDOFF_SUMMARY_SUFFIX: &str = "\n</handoff>";

/// Wraps a branch summary as the user message that carries it into context. Donor: pi
/// `BRANCH_SUMMARY_PREFIX`/`BRANCH_SUMMARY_SUFFIX` (packages/coding-agent/src/core/messages.ts:19-24@746d995).
pub const BRANCH_SUMMARY_PREFIX: &str =
    "The following is a summary of a branch that this conversation came back from:\n\n<summary>\n";
pub const BRANCH_SUMMARY_SUFFIX: &str = "</summary>";

/// How long `--fork` waits in all for a torn last line that may be a rewind record to be written whole.
const FORK_TAIL_WAIT_SECS: u64 = 1;
const FORK_TAIL_WAIT: Duration = Duration::from_secs(FORK_TAIL_WAIT_SECS);
/// How long it sleeps between two reads of that line.
const FORK_TAIL_POLL_MS: u64 = 20;
const FORK_TAIL_POLL: Duration = Duration::from_millis(FORK_TAIL_POLL_MS);

/// The provider and model id a session last used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionModel {
    pub provider: String,
    pub model_id: String,
}

/// What the model sees for one session: the replayed messages, the thinking level the latest
/// `thinking_level_change` on the branch names (`None` when it saved none), and the model the
/// session last used.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionContext {
    pub messages: Vec<Message>,
    /// The leading messages whose signed thinking blocks may not be replayed; see
    /// `Context::thinking_floor`.
    pub thinking_floor: usize,
    pub thinking_level: Option<String>,
    pub model: Option<SessionModel>,
}

/// What the session-open path reads from a session without replaying its messages: the model and
/// thinking level `build_session_context` would return, and whether it would return any message.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextHead {
    pub model: Option<SessionModel>,
    pub thinking_level: Option<String>,
    pub has_messages: bool,
}

/// What a session hands each journaled call to: its session id, the lane it runs as, the role it
/// runs as, and the entry. The runtime installs the one that indexes the call; a session never knows
/// where it goes.
pub type CallSink =
    Box<dyn Fn(&str, Option<&str>, Option<&str>, &CallEntry) -> anyhow::Result<()> + Send>;

pub use sink::EntrySink;
/// A branch's token and cost totals over its assistant replies. Cost is nano-USD. One reply with
/// no count leaves that total `None` for the rest of the branch, so a total is never short.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionTotals {
    pub tokens: Option<u64>,
    pub cost_nano_usd: Option<i64>,
}

impl SessionTotals {
    const ZERO: SessionTotals = SessionTotals {
        tokens: Some(0),
        cost_nano_usd: Some(0),
    };

    fn add(&mut self, reply: &AssistantHead) {
        self.tokens = self.tokens.zip(reply.tokens).map(|(sum, n)| sum + n);
        self.cost_nano_usd = self.cost_nano_usd.zip(reply.cost).map(|(sum, c)| sum + c.0);
    }
}

/// Where an entry's line starts in the session file, and how long it is without its newline.
use sink::{Span, span_of};

/// The role of a conversation message, as far as a walker needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    ToolResult,
    System,
}

/// The kind of an entry, as far as the walkers need it. A message's kind carries its role. Each
/// entry's kind is read from its line when the file parses, so a scan picks the kinds it needs
/// through `SessionManager::entries_of_kinds` without reading any other body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Message(Role),
    ModelChange,
    ThinkingLevelChange,
    Compaction,
    BranchSummary,
    SessionInfo,
    Label,
    RequestEnvelope,
    Call,
    BashExecution {
        exclude_from_context: bool,
    },
    Goal,
    Asks,
    BriefAmend,
    FixedContextNote,
    /// A `FixedContextNote` entry flagged `fallback`, which is never the note in force.
    FallbackNote,
    /// Not kept in memory: the prompt text is large, and only the one `frozen_prompt` returns is read.
    SystemPrompt,
    /// An `Unknown` entry of type `tool_result_prune`; see `prunes`.
    ToolResultPrune,
    Unknown,
}

/// What an entry does to the fixed-context note in force, read newest first: a note sets it, and a
/// compaction, a model change or a system prompt resets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FixedNoteStep {
    Note,
    Reset,
}

impl Kind {
    /// The fixed-context note's rule, applied by `entries::fixed_note_in_force` to entries (which
    /// also returns a fallback notice) and by `SessionManager::fixed_note_in_force` to the branch's
    /// kinds. `None` for a kind the rule does not read.
    pub(crate) fn fixed_note_step(self) -> Option<FixedNoteStep> {
        match self {
            Kind::FixedContextNote => Some(FixedNoteStep::Note),
            Kind::Compaction | Kind::ModelChange | Kind::SystemPrompt => Some(FixedNoteStep::Reset),
            _ => None,
        }
    }

    /// Whether an entry of this kind keeps its body in memory once it is on disk. Small state is
    /// read on every branch walk. Every other body, user messages included, is read back from its
    /// span.
    fn keeps_body(self) -> bool {
        matches!(
            self,
            Kind::ModelChange
                | Kind::ThinkingLevelChange
                | Kind::SessionInfo
                | Kind::Label
                | Kind::Goal
                | Kind::Asks
        )
    }

    /// Whether an entry of this kind changes how the chat continues. A write of one that answers
    /// an error is taken back, so the chat never gets later a change it said had failed. A model
    /// change is not one: the chat runs the new model even when its line is not written.
    fn is_taken_back(self) -> bool {
        matches!(self, Kind::ThinkingLevelChange | Kind::Compaction | Kind::BranchSummary)
    }

    /// Whether the kind makes a branch a conversation: the file is first written once it does.
    fn is_conversation(self) -> bool {
        matches!(
            self,
            Kind::Message(Role::User | Role::Assistant) | Kind::BashExecution { .. }
        )
    }
}

/// The branch index of the newest compaction, which opens `window` when the branch has one. The
/// window entries with a lower branch index are the ones it kept.
fn compaction_in(window: &[usize], heads: &[&EntryHead]) -> Option<usize> {
    window
        .first()
        .copied()
        .filter(|&index| heads[index].kind == Kind::Compaction)
}

/// Whether an entry of this kind can give the model a message. Every other kind gives none, so a
/// context window reads no body of it.
fn gives_context(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Message(_) | Kind::Compaction | Kind::BranchSummary | Kind::BashExecution { .. }
    )
}

pub(super) fn kind_of(entry: &SessionEntry) -> Kind {
    match entry {
        SessionEntry::Message(message) => Kind::Message(match &message.message {
            Message::User(_) | Message::Custom(_) => Role::User,
            Message::Assistant(_) => Role::Assistant,
            Message::ToolResult(_) => Role::ToolResult,
            Message::System(_) => Role::System,
        }),
        SessionEntry::ModelChange(_) => Kind::ModelChange,
        SessionEntry::ThinkingLevelChange(_) => Kind::ThinkingLevelChange,
        SessionEntry::Compaction(_) => Kind::Compaction,
        SessionEntry::BranchSummary(_) => Kind::BranchSummary,
        SessionEntry::SessionInfo(_) => Kind::SessionInfo,
        SessionEntry::Label(_) => Kind::Label,
        SessionEntry::RequestEnvelope(_) => Kind::RequestEnvelope,
        SessionEntry::Call(_) => Kind::Call,
        SessionEntry::BashExecution(entry) => Kind::BashExecution {
            exclude_from_context: entry.run.exclude_from_context,
        },
        SessionEntry::Goal(_) => Kind::Goal,
        SessionEntry::Asks(_) => Kind::Asks,
        SessionEntry::BriefAmend(_) => Kind::BriefAmend,
        SessionEntry::FixedContextNote(note) if note.fallback => Kind::FallbackNote,
        SessionEntry::FixedContextNote(_) => Kind::FixedContextNote,
        SessionEntry::SystemPrompt(_) => Kind::SystemPrompt,
        SessionEntry::Unknown(e) if e.kind == prunes::KIND => Kind::ToolResultPrune,
        SessionEntry::Unknown(_) => Kind::Unknown,
    }
}

/// The models the replies of one load name, by provider and model id. A load keeps it only while it
/// builds its slots; the heads then hold the shared models.
type ModelPool = HashMap<(String, String), Arc<SessionModel>>;

/// The one `SessionModel` in `models` for this provider and model id, added when it is the first.
fn shared_model(models: &mut ModelPool, provider: &str, model_id: &str) -> Arc<SessionModel> {
    let model = models
        .entry((provider.to_owned(), model_id.to_owned()))
        .or_insert_with_key(|(provider, model_id)| {
            Arc::new(SessionModel {
                provider: provider.clone(),
                model_id: model_id.clone(),
            })
        });
    Arc::clone(model)
}

/// What an assistant reply's head keeps: the two counts `SessionTotals` sums, the model it names,
/// and the ids of its tool calls, which `SessionManager::branch_holds_tool_call` reads instead of
/// the body. The rest of the reply's usage is only in the body, because every reply keeps a head.
struct AssistantHead {
    /// The reply's `usage.total_tokens`, `None` when the provider sent no count.
    tokens: Option<u64>,
    /// The reply's `usage.cost.total()`, `None` when any part of the cost is unknown.
    cost: Option<Cost>,
    /// Shared by the replies of one load that name the same model; see `ModelPool`.
    model: Arc<SessionModel>,
    tool_call_ids: Box<[String]>,
}

/// What a walker reads about an entry without its body.
#[derive(Clone)]
struct EntryHead {
    /// Shared with the `SessionManager::by_id` key for this entry, so the id is held once.
    id: Arc<str>,
    parent_id: Option<Arc<str>>,
    kind: Kind,
    /// The entry's timestamp in Unix milliseconds, 0 when unreadable. Kept on the head so a branch
    /// span reads no entry body.
    timestamp_ms: u64,
    /// An assistant reply's token and cost counts, model and tool call ids. Never changed once
    /// built, so a `SessionManager::reader` copy shares it. Behind a pointer so the slot stays
    /// small.
    assistant: Option<Arc<AssistantHead>>,
    /// A compaction's `first_kept_entry_id`, where the model's window starts.
    first_kept: Option<Arc<str>>,
    /// What a walker reads of an entry besides its message: a call entry's lane,
    /// `<root session id>#<child id>`, as its body keeps it (read by
    /// `SessionManager::call_lanes_after`, so a journal scan reads no body), or a tool result's
    /// tool name, so a caller that wants only a few tools' results skips the other bodies.
    extra: Option<Arc<Extra>>,
}

/// The head-only fact of a call entry or a tool result; the two kinds never share one entry.
enum Extra {
    Lane(Arc<str>),
    Tool { name: Arc<str>, call_id: Arc<str> },
}

impl EntryHead {
    /// The lane of a call entry, as its body keeps it.
    fn lane(&self) -> Option<&str> {
        match self.extra.as_deref() {
            Some(Extra::Lane(lane)) => Some(lane),
            _ => None,
        }
    }

    /// The tool name of a tool result.
    fn tool_name(&self) -> Option<&str> {
        match self.extra.as_deref() {
            Some(Extra::Tool { name, .. }) => Some(name),
            _ => None,
        }
    }

    /// The call id a tool result answers.
    fn tool_call_id(&self) -> Option<&str> {
        match self.extra.as_deref() {
            Some(Extra::Tool { call_id, .. }) => Some(call_id),
            _ => None,
        }
    }

    fn of(entry: &SessionEntry, models: &mut ModelPool) -> Self {
        let mut head = EntryHead {
            id: Arc::from(entry.id()),
            parent_id: entry.parent_id().map(Arc::from),
            kind: kind_of(entry),
            timestamp_ms: millis_from_iso8601(entry.timestamp()),
            assistant: None,
            first_kept: None,
            extra: None,
        };
        match entry {
            SessionEntry::Message(message) => {
                if let Message::ToolResult(result) = &message.message {
                    head.extra = Some(Arc::new(Extra::Tool {
                        name: Arc::from(result.tool_name.as_str()),
                        call_id: Arc::from(result.tool_call_id.as_str()),
                    }));
                }
                if let Message::Assistant(reply) = &message.message {
                    let tool_call_ids = reply
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            AssistantContent::ToolCall(call) => Some(call.id.clone()),
                            _ => None,
                        })
                        .collect::<Box<[String]>>();
                    head.assistant = Some(Arc::new(AssistantHead {
                        tokens: reply.usage.total_tokens,
                        cost: reply.usage.cost.total(),
                        model: shared_model(models, &reply.provider, &reply.model),
                        tool_call_ids,
                    }));
                }
            }
            SessionEntry::Compaction(compaction) => {
                head.first_kept = Some(Arc::from(compaction.first_kept_entry_id.as_str()));
            }
            SessionEntry::Call(entry) => {
                head.extra = entry
                    .call
                    .lane
                    .as_deref()
                    .map(|lane| Arc::new(Extra::Lane(Arc::from(lane))));
            }
            _ => {}
        }
        head
    }
}

/// One entry of the session, in file order. `head` is always resident. `span` locates the entry's
/// line in the file and is `None` until the line's write is queued. `body` is resident for a kind
/// that keeps it (`Kind::keeps_body`), for an entry that has no span yet, and for an entry whose
/// queued line the writer has not reported written (`SessionManager::unlanded`).
///
/// Invariant: `body` is `None` only when the entry's full line is on disk at `span`, so
/// `SessionManager::body` can read the entry back without waiting for the writer.
struct Slot {
    head: EntryHead,
    span: Option<Span>,
    body: Option<Box<SessionEntry>>,
}

const _: () = assert!(std::mem::size_of::<Slot>() <= 128);

impl Slot {
    /// An entry at `span` in the file, or one that is not on disk yet when `span` is `None`. A reply
    /// takes its model from `models`.
    fn new(entry: SessionEntry, span: Option<Span>, models: &mut ModelPool) -> Self {
        let head = EntryHead::of(&entry, models);
        let body = (span.is_none() || head.kind.keeps_body()).then(|| Box::new(entry));
        Slot { head, span, body }
    }

    /// Records that the entry's line is at `span` in the file, written or queued.
    fn settle_span(&mut self, span: Span) {
        self.span = Some(span);
    }

    /// Drops the body of a kind that is read back from the file. Only for a line already on disk.
    fn drop_body(&mut self) {
        if !self.head.kind.keeps_body() {
            self.body = None;
        }
    }
}

/// Collects slots into a vector sized to its count. A plain `collect` from a vector of larger
/// elements reuses that vector's allocation, so the slots would keep its capacity.
fn slots_of(items: impl Iterator<Item = Slot>, len: usize) -> Vec<Slot> {
    let mut slots = Vec::with_capacity(len);
    slots.extend(items);
    slots
}

fn index_of(slots: &[Slot]) -> HashMap<Arc<str>, usize> {
    let mut index = HashMap::with_capacity(slots.len());
    index.extend(
        slots
            .iter()
            .enumerate()
            .map(|(at, slot)| (slot.head.id.clone(), at)),
    );
    index
}

/// Points each slot's `parent_id` at its parent's id, so a child and its resident parent share one
/// allocation. A parent the slots do not hold keeps the copy it was read with.
fn share_parent_ids(slots: &mut [Slot], by_id: &HashMap<Arc<str>, usize>) {
    for at in 0..slots.len() {
        let parent = slots[at].head.parent_id.as_deref().and_then(|id| by_id.get(id).copied());
        if let Some(parent) = parent {
            slots[at].head.parent_id = Some(Arc::clone(&slots[parent].head.id));
        }
    }
}

fn str_len(text: &str) -> u64 {
    text.len() as u64
}

fn opt_len(text: &Option<String>) -> u64 {
    text.as_deref().map_or(0, str_len)
}

fn context_bytes(context: &Context) -> u64 {
    let messages: u64 = context.messages.iter().map(Message::estimate_bytes).sum();
    let tools: u64 = context.tools.as_ref().map_or(0, |tools| {
        tools
            .iter()
            .map(|tool| {
                str_len(&tool.name)
                    + str_len(&tool.description)
                    + estimate_value_bytes(&tool.parameters)
            })
            .sum()
    });
    opt_len(&context.system_prompt) + messages + tools
}

/// The in-RAM estimate of a slot's head: its id, parent, first kept id, call lane and, for an
/// assistant reply, its `AssistantHead` with the model it names and its tool call ids, with 64
/// bytes of overhead. `counted` holds the models of the heads estimated before, so a shared model
/// is counted once.
fn head_bytes(head: &EntryHead, counted: &mut HashSet<*const SessionModel>) -> u64 {
    let assistant = head.assistant.as_deref().map_or(0, |assistant| {
        let model = if counted.insert(Arc::as_ptr(&assistant.model)) {
            std::mem::size_of::<SessionModel>() as u64
                + str_len(&assistant.model.provider)
                + str_len(&assistant.model.model_id)
        } else {
            0
        };
        std::mem::size_of::<AssistantHead>() as u64
            + model
            + assistant.tool_call_ids.iter().map(|id| str_len(id)).sum::<u64>()
    });
    str_len(&head.id)
        + head.parent_id.as_deref().map_or(0, str_len)
        + head.first_kept.as_deref().map_or(0, str_len)
        + head.lane().map_or(0, str_len)
        + assistant
        + 8
        + 64
}

/// The in-RAM estimate of a goal record: its objective, its reason and its handoff's text.
fn goal_bytes(record: &GoalRecord) -> u64 {
    let handoff = record.handoff.as_ref().map_or(0, |handoff| {
        let steps: u64 = handoff.next_steps.iter().map(|step| step.len() as u64).sum();
        str_len(&handoff.summary) + steps
    });
    str_len(&record.objective) + opt_len(&record.reason) + handoff
}

/// The in-RAM estimate of a resident body: its timestamp and the text its variant carries.
fn entry_bytes(entry: &SessionEntry) -> u64 {
    let body = match entry {
        SessionEntry::Message(e) => e.message.estimate_bytes(),
        SessionEntry::ModelChange(e) => {
            let skipped: u64 = e.skipped.iter().map(|skip| str_len(&skip.account)).sum();
            str_len(&e.provider)
                + str_len(&e.model_id)
                + opt_len(&e.account)
                + skipped
                + opt_len(&e.from_model)
                + opt_len(&e.cause)
        }
        SessionEntry::ThinkingLevelChange(e) => str_len(&e.thinking_level),
        SessionEntry::Compaction(e) => {
            str_len(&e.summary)
                + opt_len(&e.notice)
                + e.method
                    .as_ref()
                    .map_or(0, |m| estimate_value_bytes(m.as_value()))
                + e.details.as_ref().map_or(0, estimate_value_bytes)
                + e.system_message.as_ref().map_or(0, |m| str_len(&m.content))
        }
        SessionEntry::BranchSummary(e) => {
            str_len(&e.from_id)
                + str_len(&e.summary)
                + e.details.as_ref().map_or(0, estimate_value_bytes)
        }
        SessionEntry::SessionInfo(e) => opt_len(&e.name),
        SessionEntry::Label(e) => str_len(&e.target_id) + opt_len(&e.label),
        SessionEntry::RequestEnvelope(e) => {
            str_len(&e.model)
                + str_len(&e.api)
                + str_len(&e.provider)
                + str_len(&e.system_prompt_sha256)
                + str_len(&e.tools_sha256)
                + e.context.as_ref().map_or(0, context_bytes)
        }
        SessionEntry::Call(e) => {
            let call = &e.call;
            str_len(&call.provider)
                + str_len(&call.api)
                + opt_len(&call.lane)
                + opt_len(&call.account)
                + str_len(&call.model_requested)
                + opt_len(&call.model_served)
                + opt_len(&call.chain)
                + opt_len(&call.prompt_fingerprint)
        }
        SessionEntry::BashExecution(e) => str_len(&e.run.command) + str_len(&e.run.output),
        SessionEntry::Goal(e) => goal_bytes(&e.record),
        SessionEntry::Asks(e) => {
            let ask = &e.ask;
            str_len(&ask.id)
                + goal_bytes(&ask.goal)
                + ask.updates.iter().map(|update| str_len(update)).sum::<u64>()
                + opt_len(&ask.question)
                + opt_len(&ask.question_key)
                + opt_len(&ask.note)
        }
        SessionEntry::BriefAmend(e) => {
            str_len(&e.section)
                + str_len(&e.old)
                + str_len(&e.new)
                + str_len(&e.before)
                + str_len(&e.after)
        }
        SessionEntry::FixedContextNote(e) => str_len(&e.note),
        SessionEntry::SystemPrompt(e) => {
            let blocks: u64 = e
                .blocks
                .iter()
                .map(|block| str_len(&block.name) + str_len(&block.sha))
                .sum();
            let tools: u64 = e.tools.iter().map(estimate_value_bytes).sum();
            str_len(&e.text) + str_len(&e.fingerprint) + str_len(&e.context_key) + blocks + tools
        }
        SessionEntry::Unknown(e) => {
            let rest: u64 = e
                .rest
                .iter()
                .map(|(key, value)| str_len(key) + estimate_value_bytes(value))
                .sum();
            str_len(&e.kind) + rest
        }
    };
    str_len(entry.timestamp()) + body
}

/// One conversation as an append-only tree in a JSONL file. Each new entry is a child of the leaf
/// and becomes the leaf. A manager with no file keeps the tree in memory only.
pub struct SessionManager {
    file: Option<PathBuf>,
    call_sink: Option<CallSink>,
    entry_sink: Option<EntrySink>,
    /// The plain-file byte offset past the last entry the entry sink was fired for. A flushed
    /// whole-file write settles every buffered entry at once, so every settled span past this
    /// offset is fired in slot order, never just the entry that triggered the write.
    last_hooked_end: u64,
    /// Entry ids whose line is queued and perhaps not yet written, with the flag the writer sets
    /// once it is. Their bodies stay resident until then.
    unlanded: Vec<(String, Arc<AtomicBool>)>,
    flushed: bool,
    header: SessionHeader,
    slots: Vec<Slot>,
    by_id: HashMap<Arc<str>, usize>,
    leaf_id: Option<String>,
    tombstones: Vec<Tombstone>,
    next_seq: u64,
    totals: SessionTotals,
    /// Whether this manager may write its file, with the write lease it holds until it drops.
    write: WriteAccess, file_end: u64,
    /// Set by `create_with_id`: the first write takes the id lock and joins a file that another run
    /// of the same id already wrote.
    id_claim: bool,
    /// What `view_tails` and `newest_call` keep between calls.
    views: RefCell<views::ViewMemo>,
    access: Access,
    /// See `Revision`.
    epoch: u64,
}

impl SessionManager {
    fn new(file: Option<PathBuf>, flushed: bool, header: SessionHeader, mut slots: Vec<Slot>) -> Self {
        let by_id = index_of(&slots);
        share_parent_ids(&mut slots, &by_id);
        let leaf_id = slots.last().map(|slot| slot.head.id.to_string());
        let mut manager = SessionManager {
            file,
            call_sink: None,
            entry_sink: None,
            last_hooked_end: 0,
            unlanded: Vec::new(),
            flushed,
            header,
            next_seq: slots.len() as u64,
            slots,
            by_id,
            leaf_id,
            tombstones: Vec::new(),
            totals: SessionTotals::ZERO,
            write: WriteAccess::Unleased, file_end: 0,
            id_claim: false,
            views: RefCell::default(),
            access: Access::Owner,
            epoch: next_epoch(),
        };
        manager.recount();
        manager
    }

    /// A session that is never written to disk.
    pub fn in_memory() -> Self {
        SessionManager::new(None, true, new_header(), Vec::new())
    }

    /// Installs the sink every call this session journals is handed to as it happens.
    pub fn set_call_sink(&mut self, sink: CallSink) {
        self.call_sink = Some(sink);
    }

    /// Names the lane this session runs as, in its header. A lane opens its session before it
    /// writes anything, so the header the file gets carries the name.
    pub fn set_lane(&mut self, lane: &str) {
        self.header.lane = Some(lane.to_owned());
    }

    /// Records what started the lane this session runs as, in its header.
    pub fn set_trigger(&mut self, trigger: LaneTrigger) {
        self.header.trigger = Some(trigger);
    }

    /// Record when this lane was decided to run, so its queue wait is measurable.
    pub fn set_queued_at_ms(&mut self, ms: i64) {
        self.header.queued_at_ms = Some(ms);
    }

    /// Names what started this session when it is not an interactive chat, in its header. Set
    /// before the first message, so the header the file gets carries it.
    pub fn set_origin(&mut self, origin: SessionOrigin) {
        self.header.origin = Some(origin);
    }

    /// A new session in `dir`. The file appears with the first user or assistant message, or
    /// with a `bash_execution` run.
    pub fn create(dir: &Path) -> Self {
        Self::create_with_header(dir, new_header())
    }

    /// A new session in `dir` whose header id is `id`. The caller checks that no session in `dir`
    /// has that id.
    pub fn create_with_id(dir: &Path, id: &str) -> Self {
        let mut manager = Self::create_with_header(dir, new_header_with_id(id.to_owned()));
        manager.id_claim = true;
        manager
    }

    fn create_with_header(dir: &Path, header: SessionHeader) -> Self {
        let file = session_file_path(dir, &header);
        SessionManager::new(Some(file), false, header, Vec::new())
    }

    /// Opens an existing session file. A missing file starts a new session bound to that path.
    /// A file that does not hold a session is an error and is left alone.
    pub fn open(path: &Path) -> Result<Self> {
        Self::load(path, None)
    }

    /// `open`, for a session that already holds the id `id`: a missing file starts a session with
    /// that id, claimed by its first write.
    pub fn open_claimed(path: &Path, id: &str) -> Result<Self> {
        let mut manager = Self::load(path, None)?;
        manager.claim_unwritten_id(id);
        Ok(manager)
    }

    /// Gives an unwritten session the id `id`, claimed by its first write. A session already on disk keeps its own id.
    fn claim_unwritten_id(&mut self, id: &str) {
        if !self.flushed {
            self.header = new_header_with_id(id.to_owned());
            self.id_claim = true;
        }
    }

    /// `open`, holding the write lease for this session's life: a second writer fails at open (an outside chat's transcript).
    pub fn open_leased(path: &Path) -> Result<Self> { Self::load(path, Some(Self::acquire_write_lease(&plain_path(path))?)) }

    /// `open_claimed`, holding the write lease for this session's life, as `open_leased` does.
    pub fn open_claimed_leased(path: &Path, id: &str) -> Result<Self> {
        let lease = Self::acquire_write_lease(&plain_path(path))?;
        let mut manager = Self::load(path, Some(lease))?;
        manager.claim_unwritten_id(id);
        Ok(manager)
    }

    /// Loads a session file while `lease`, taken on `path` before this call, is held: the file is
    /// read and repaired under it, and the manager keeps the lease until it drops. Lifetime opens
    /// claim-if-free: a never-installed candidate opened while a live chat owns is fenced from its
    /// first append. With no caller lease: a plain file takes a transient lease for this load only,
    /// then drops it (the manager stays unleased, as before); a held lease falls back to the
    /// original unleased load (the sweep cannot compress under its holder, so the open does not
    /// fail). A `.zst`-only transcript takes the lifetime lease and rehydrates before reading; a
    /// held lease refuses. Neither form takes the transient lease to re-test then mint, dropping it
    /// if still absent; a held lease falls back to the unleased mint, belted at the first write in
    /// `write_whole_file`.
    fn load(path: &Path, lease: Option<WriteLease>) -> Result<Self> { Self::load_inner(path, lease, WriteAccess::if_free) }
    fn load_inner(path: &Path, lease: Option<WriteLease>, access: fn(Option<WriteLease>) -> WriteAccess) -> Result<Self> {
        flush_path(path);
        // By the time a session is opened for writing, its plain file exists and holds every
        // earlier entry, or it does not exist at all. A compressed transcript is rehydrated here, under
        // the write lease, before the create-or-resume test below looks at it. No file means a new session.
        // One descriptor id per attached chat session: the sweep (`store_caps::compress_one`) takes
        // the plain file's lease before renaming plain -> .zst, so holding it makes the test below
        // atomic: a transcript seen only under the lease resumes under its on-disk id, never a
        // second id beside its .zst; no transcript under the lease mints a new session.
        let path = &plain_path(path);
        refuse_moved(path)?;
        if lease.is_none() {
            if path.exists() {
                // Plain present: a transient lease serialises this load's rewrite/repair, dropped
                // afterwards (the manager stays unleased, as before). A held lease is the writer's;
                // the sweep cannot compress under it, so the unleased fallback loses nothing.
                match Self::try_acquire_write_lease(path)? {
                    Some(transient) => {
                        let manager = Self::load(path, Some(transient))?;
                        let mut manager = manager;
                        manager.write = WriteAccess::Unleased; // the transient lease drops; the first write takes a fresh one
                        return Ok(manager);
                    }
                    None => {}
                }
            } else if resolve_transcript(path).is_none() {
                // Neither form: take the sweep's lease, re-test under it, drop it if still absent.
                // A held lease cannot be the sweep's (no plain file to compress): a peer minted or
                // claimed this path, so fall back to the unleased mint; its first write re-checks
                // beside any .zst sibling via the belt in `write_whole_file`.
                match Self::try_acquire_write_lease(path)? {
                    Some(transient) => {
                        if resolve_transcript(path).is_some() {
                            return Self::load(path, Some(transient));
                        }
                        // An offload may have removed it between the first look and the lease.
                        refuse_moved(path)?;
                        drop(transient);
                        return Ok(SessionManager::new(
                            Some(path.to_path_buf()),
                            false,
                            new_header(),
                            Vec::new(),
                        ));
                    }
                    None => {}
                }
            }
            // `.zst`-only falls through to the lifetime lease below; the fallbacks stay unleased.
        }
        // Resume: a plain file, a `.zst`-only transcript, or a supplied lease. An unleased
        // caller with only a `.zst` takes the lifetime lease here; fallbacks arrive leaseless.
        let lease = match lease {
            Some(lease) => Some(lease),
            None if !path.exists() && resolve_transcript(path).is_some() => {
                Some(Self::acquire_write_lease(path)?)
            }
            None => None,
        };
        if lease.is_some() && resolve_transcript(path).is_some() {
            rehydrate_for_append(path)?;
        }
        let mut manager = if path.exists() {
            let (header, slots, tombstones) = load_file(path, lease.is_some())?;
            let mut manager = SessionManager::new(Some(path.to_path_buf()), true, header, slots);
            manager.tombstones = tombstones;
            manager
        } else {
            // Under a lease, or beside one an offload held: a moved session is never minted anew.
            refuse_moved(path)?;
            SessionManager::new(Some(path.to_path_buf()), false, new_header(), Vec::new())
        };
        manager.file_end = manager.slots.iter().filter_map(|s| s.span).map(|s| s.offset + s.len + 1).max().unwrap_or(0);
        manager.write = access(lease);
        Ok(manager)
    }

    /// Reads a session file for inspection. A pi file below version 3 is migrated to version 3 in
    /// place, which is what every read that opens a session file needs, the resume listing
    /// included; otherwise nothing is repaired or written: the manager has no file, so nothing
    /// appended to it reaches disk.
    /// Mid-file `session` lines are dropped, as pi's `getEntries` drops them, so the leaf is the
    /// last entry that remains.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        Self::read_only(path, false, true)
    }

    /// `open_read_only` for a file another tool wrote, which may open with a title record before
    /// its session header (the reference implementation does).
    pub fn open_read_only_lenient(path: &Path) -> Result<Self> {
        Self::read_only(path, true, true)
    }

    /// `open_read_only_lenient` that writes nothing: a pi file below version 3 is migrated in memory and
    /// its bytes on disk stay as they are, so a viewer that only prints (`frank sessions show`) leaves
    /// no trace, not even the write lease.
    pub fn open_read_only_lenient_in_memory(path: &Path) -> Result<Self> {
        Self::read_only(path, true, false)
    }

    fn read_only(path: &Path, lenient: bool, rewrite: bool) -> Result<Self> {
        if PENDING.load(Ordering::Acquire) > 0 && TranscriptWriter::global().has_queued(path) {
            TranscriptWriter::global().sync();
        }
        let parsed = parse_file(path, lenient, rewrite, false)?;
        // A manager with no file has nothing to read a body back from, so every entry stays resident.
        let len = parsed.entries.len();
        let mut models = ModelPool::new();
        let slots = slots_of(
            parsed
                .entries
                .into_iter()
                .filter(|(entry, _)| !Self::is_session_marker(entry))
                .map(|(entry, _)| Slot::new(entry, None, &mut models)),
            len,
        );
        let mut manager = SessionManager::new(None, true, parsed.header, slots);
        manager.tombstones = parsed.tombstones;
        Ok(manager)
    }

    /// A `session` line after the header. Pi's `getEntries` skips these, and `fork_from` does too.
    fn is_session_marker(entry: &SessionEntry) -> bool {
        matches!(entry, SessionEntry::Unknown(e) if e.kind == "session")
    }

    /// Copies the session at `source` into a new file in `dir` under a fresh header whose
    /// `parentSession` is the source's id. The source is read, never written.
    pub fn fork_from(source: &Path, dir: &Path) -> Result<Self> {
        Self::fork_from_keep_lane(source, dir, true)
    }

    /// `fork_from`, carrying the source header's lane name onto the fork only when `keep_lane`.
    /// The caller knows whether the chat opening the fork is a lane chat: a root chat passes
    /// `false`, so a fork of a lane-headed session stays a root session.
    pub fn fork_from_keep_lane(source: &Path, dir: &Path, keep_lane: bool) -> Result<Self> {
        flush_path(source);
        refuse_moved(source)?;
        if !source.is_file() {
            bail!("Cannot fork: source is not a file: {}", source.display());
        }
        // A torn last line that may be a rewind record may only be half written by a live chat, and the
        // doubt it leaves stays in the fork for good, so give the writer time to finish it.
        let waiting = Instant::now();
        let mut parsed = loop {
            let parsed = parse_file(source, false, false, false).with_context(|| {
                format!(
                    "Cannot fork: source session file is empty or invalid: {}",
                    source.display()
                )
            })?;
            let unfinished = parsed
                .tombstones
                .iter()
                .any(|tombstone| tombstone.may_rewind && parsed.torn_at == Some(tombstone.start));
            if !unfinished || waiting.elapsed() >= FORK_TAIL_WAIT {
                break parsed;
            }
            std::thread::sleep(FORK_TAIL_POLL);
        };
        // The copy leaves a torn last line out, as opening the file cuts it (`load_file`).
        for tombstone in &mut parsed.tombstones {
            tombstone.cut = parsed.torn_at == Some(tombstone.start);
        }
        let mut header = new_header();
        header.parent_session = Some(parsed.header.id);
        header.rewind_doubt_line = match parsed.header.rewind_doubt_line {
            Some(line) => Some(line),
            None => super::rewind::damaged_rewind(&parsed.tombstones, || {
                Ok(parsed.entries.iter().any(|(entry, _)| super::rewind::is_rewind_record(entry)))
            })?
            .map(|tombstone| tombstone.line),
        };
        if keep_lane {
            header.lane.clone_from(&parsed.header.lane);
            header.trigger = parsed.header.trigger;
        }
        let copied: Vec<SessionEntry> = parsed
            .entries
            .into_iter()
            .map(|(entry, _)| entry)
            .filter(|entry| !Self::is_session_marker(entry))
            .collect();
        header.inherited_event_count = Some(copied.len());
        let (text, spans) = render_file(&header, &copied)?;
        create_dir_all_private(dir)
            .with_context(|| format!("creating session directory {}", dir.display()))?;
        let path = session_file_path(dir, &header);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("creating session file {}", path.display()))?;
        // The file is ours: the create above made it new. A failed write leaves no partial copy.
        if let Err(error) = file.write_all(text.as_bytes()) {
            drop(file);
            fs::remove_file(&path).ok();
            return Err(error).with_context(|| format!("writing session file {}", path.display()));
        }
        let len = copied.len();
        let mut models = ModelPool::new();
        let slots = slots_of(
            copied
                .into_iter()
                .zip(spans)
                .map(|(entry, span)| Slot::new(entry, Some(span), &mut models)),
            len,
        );
        let mut manager = SessionManager::new(Some(path), true, header, slots); manager.file_end = manager.slots.iter().filter_map(|s| s.span).map(|s| s.offset + s.len + 1).max().unwrap_or(0); Ok(manager)
    }

    /// The file `continue_recent` opens: the newest session in `dir` that is not a lane's own
    /// transcript. A fork of a lane keeps only the lane label, so it stays a root. `None` when the
    /// directory holds no root session.
    pub fn continue_target(dir: &Path) -> Option<PathBuf> {
        session_files(dir)
            .find(|(_, header)| header.child_composition.is_none())
            .map(|(path, _)| path)
    }

    /// Opens the newest root session in `dir` (`continue_target`), or starts a new one when it holds
    /// none. A lane's transcript is never continued: a bare start and `-c` skip it.
    pub fn continue_recent(dir: &Path) -> Result<Self> {
        match SessionManager::continue_target(dir) {
            Some(path) => SessionManager::open(&path),
            None => Ok(SessionManager::create(dir)),
        }
    }

    /// `continue_recent`, holding the write lease on the session it opens or starts for its life.
    pub fn continue_recent_leased(dir: &Path) -> Result<Self> {
        match SessionManager::continue_target(dir) {
            Some(path) => SessionManager::open_leased(&path),
            None => {
                let mut manager = SessionManager::create(dir);
                manager.take_lifetime_lease()?;
                Ok(manager)
            }
        }
    }

    /// The session file in `dir` whose header id is exactly `id`, else the newest whose id starts
    /// with `id`, noting on stderr how many sessions matched and their ids when several did. With
    /// no such file, the local path of an offloaded session matching `id` the same way, so that
    /// opening it reports the move.
    pub fn find_by_id(dir: &Path, id: &str) -> Option<PathBuf> {
        let files: Vec<(PathBuf, SessionHeader)> = session_files(dir).collect();
        if let Some((path, _)) = files.iter().find(|(_, header)| header.id == id) {
            return Some(path.clone());
        }
        let matches: Vec<&(PathBuf, SessionHeader)> = if id.is_empty() {
            Vec::new()
        } else {
            files
                .iter()
                .filter(|(_, header)| header.id.starts_with(id))
                .collect()
        };
        if let Some((path, _)) = matches.first() {
            let mut ids: Vec<&str> = Vec::new();
            for (_, header) in &matches {
                if !ids.contains(&header.id.as_str()) {
                    ids.push(header.id.as_str());
                }
            }
            if ids.len() > 1 {
                eprintln!(
                    "frank: note: session prefix {id} matches {} sessions ({}); using the newest {}",
                    ids.len(),
                    ids.join(", "),
                    ids[0],
                );
            }
            return Some(path.clone());
        }
        let mut moved = moved_matching(dir, id);
        if moved.is_empty() {
            return None;
        }
        let index = moved.iter().position(|(found, _)| found == id).unwrap_or(0);
        Some(moved.swap_remove(index).1)
    }

    /// The sessions in `dir`, newest first.
    pub fn list(dir: &Path) -> Vec<SessionInfo> {
        session_files(dir)
            .filter_map(|(path, header)| session_info(&path, header))
            .collect()
    }

    /// Every session file in `dir` with its header, newest first. Reads one line per file; never parses the entries.
    pub fn headers(dir: &Path) -> Vec<(PathBuf, SessionHeader)> {
        session_files(dir).collect()
    }

    /// The latest notebook revision on the current branch, including an explicit clear.
    pub fn context_notes(&self) -> Result<Option<(String, String)>> {
        Ok(self.get_branch(None)?.iter().rev().find_map(|entry| {
            let SessionEntry::Unknown(entry) = &**entry else {
                return None;
            };
            if entry.kind != "experimental_context_notes" {
                return None;
            }
            let text = entry.rest.get("text")?.as_str()?;
            Some((entry.id.clone(), text.to_owned()))
        }))
    }

    /// Appends a notebook revision to the current branch.
    pub fn append_context_notes(&mut self, text: &str) -> Result<String> {
        let entry = SessionEntry::Unknown(super::entries::UnknownEntry {
            kind: "experimental_context_notes".to_owned(),
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            rest: HashMap::from([("text".to_owned(), Value::String(text.to_owned()))]),
        });
        self.push(entry)
    }

    /// Appends a `custom` entry of the port's own kind as a child of the leaf. Returns the entry
    /// id. The entry stays in the tree and never enters model context, as pi's `custom` entry
    /// does. `customType` and `content` are pi's field names.
    pub fn append_custom(&mut self, custom_type: &str, content: &str) -> Result<String> {
        let entry = SessionEntry::Unknown(super::entries::UnknownEntry {
            kind: "custom".to_owned(),
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            rest: HashMap::from([
                ("customType".to_owned(), Value::String(custom_type.to_owned())),
                ("content".to_owned(), Value::String(content.to_owned())),
            ]),
        });
        self.push(entry)
    }

    /// Appends a conversation message as a child of the leaf. Returns the entry id.
    ///
    /// A tool result is refused when its tool call is not on the branch. A turn whose assistant
    /// message was refused (a full descriptor table, a disk error) then produces the result of a
    /// tool call the file never recorded, and a model request carrying it is refused with HTTP 400
    /// for as long as the session exists: A-28, 2026-10-30. Refusing the result too leaves the file
    /// ending on the last entry it wrote, which every reader can still replay.
    pub fn append_message(&mut self, message: Message) -> Result<String> {
        if let Message::ToolResult(result) = &message
            && !self.branch_holds_tool_call(&result.tool_call_id)
        {
            bail!(
                "tool result for tool call {} has no tool call on this session's branch, so it would be saved without one",
                result.tool_call_id
            );
        }
        let entry = SessionEntry::Message(SessionMessageEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            message,
        });
        let key = entry_key(&entry);
        let pushed = self.push(entry);
        // A refused line never reaches the writer, so it is marked here.
        if let (true, Some(path)) = (pushed.is_err(), self.file.as_deref()) {
            mark_unwritten(&TranscriptWriter::global().unwritten, &plain_path(path), key.as_slice(), true);
        }
        pushed
    }

    /// The failed transcript write of this session that no later write has made good.
    pub fn write_error(&self) -> Option<String> {
        let path = plain_path(self.file.as_deref()?);
        TranscriptWriter::global().peek_error(&path).map(|(_, message)| message)
    }

    /// Whether an assistant message on the branch carries a tool call with this id. The walk starts
    /// at the leaf, where the call a result answers almost always is, and reads only the heads: each
    /// assistant head keeps its tool call ids, so no body is read back from the file.
    fn branch_holds_tool_call(&self, id: &str) -> bool {
        let mut seen = HashSet::new();
        let mut current = self
            .leaf_id
            .as_deref()
            .and_then(|leaf| self.by_id.get(leaf).copied());
        while let Some(index) = current {
            let head = &self.slots[index].head;
            if !seen.insert(&*head.id) {
                return false;
            }
            if head
                .assistant
                .as_deref()
                .is_some_and(|assistant| assistant.tool_call_ids.iter().any(|call| call == id))
            {
                return true;
            }
            current = head
                .parent_id
                .as_deref()
                .and_then(|parent| self.by_id.get(parent).copied());
        }
        false
    }

    /// Appends a `!` or `!!` bash run as a child of the leaf. Returns the entry id.
    pub fn append_bash_execution(&mut self, run: &BashRun) -> Result<String> {
        let entry = SessionEntry::BashExecution(BashExecutionEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            run: run.clone(),
        });
        self.push(entry)
    }

    /// Records `calls` at the tip of the session file at `path`, reading the file as it is now. A
    /// manager that holds a leaf from before a later message would parent the call on a stale entry,
    /// and the next open would read the call as the leaf and drop that message from the branch. The
    /// file must exist: a missing one would be created whole from this manager alone.
    pub fn append_calls_at_tip(path: &Path, calls: &[Call], sink: Option<CallSink>) -> Result<()> {
        if !path.is_file() {
            bail!("session file is gone: {}", path.display());
        }
        // The lease is taken before the file is read. A writer that appends between the read and
        // this Call would leave the Call parented at a stale tip. A held lease is refused, not waited on.
        let lease = Self::acquire_write_lease(path)?;
        let mut manager = Self::load_inner(path, Some(lease), WriteAccess::Side)?;
        let mut recorded = Vec::with_capacity(calls.len());
        let outcome = calls.iter().try_for_each(|call| -> Result<()> {
            recorded.push(manager.record_call(call)?);
            Ok(())
        });
        // The lease ends here, before the sink runs: the index write must not hold the session.
        manager.release_lease();
        if let Some(sink) = &sink {
            for entry in &recorded {
                index_call(sink, &manager.header, entry);
            }
        }
        outcome
    }

    /// Hands the call sink to the caller, for a writer that takes over the file.
    pub fn take_call_sink(&mut self) -> Option<CallSink> {
        self.call_sink.take()
    }

    /// Appends one HTTP attempt as a child of the leaf. Returns the entry id.
    pub fn append_call(&mut self, call: &Call) -> Result<String> {
        let entry = self.record_call(call)?;
        if let Some(sink) = &self.call_sink {
            index_call(sink, &self.header, &entry);
        }
        Ok(entry.id)
    }

    /// Writes one HTTP attempt at the leaf and returns its entry. The sink is not called here.
    fn record_call(&mut self, call: &Call) -> Result<CallEntry> {
        let entry = CallEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            call: call.clone(),
        };
        // A call's body leaves memory once it is on disk, so the sink gets this copy.
        self.push(SessionEntry::Call(entry.clone()))?;
        Ok(entry)
    }
    /// Appends request metadata. Full context is retained only when explicitly requested.
    #[allow(clippy::too_many_arguments)]
    pub fn append_request_envelope(
        &mut self,
        model: &str,
        api: &str,
        provider: &str,
        thinking_level: ThinkingLevel,
        message_count: usize,
        context: &frank_types::Context,
        record_context: bool,
    ) -> Result<String> {
        use sha2::{Digest, Sha256};
        let system_prompt_sha256 = format!(
            "{:x}",
            Sha256::digest(context.system_prompt.as_deref().unwrap_or_default().as_bytes())
        );
        // Streams the JSON into the hasher: the same bytes as `to_vec`, without a buffer of the tool list.
        let mut tools_hasher = Sha256::new();
        serde_json::to_writer(&mut tools_hasher, &context.tools)?;
        let tools_sha256 = format!("{:x}", tools_hasher.finalize());
        let entry = SessionEntry::RequestEnvelope(RequestEnvelopeEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            model: model.to_owned(),
            api: api.to_owned(),
            provider: provider.to_owned(),
            thinking_level,
            system_prompt_sha256,
            tools_sha256,
            message_count,
            context: record_context.then(|| context.clone()),
        });
        self.push(entry)
    }

    /// Appends a model change as a child of the leaf. Returns the entry id.
    pub fn append_model_change(
        &mut self,
        provider: &str,
        model_id: &str,
        source: ModelSource,
        account: Option<&str>,
        hop: Option<usize>,
        skipped: Vec<SkippedAccount>,
    ) -> Result<String> {
        let entry = SessionEntry::ModelChange(ModelChangeEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
            account: account.map(str::to_owned),
            hop,
            skipped,
            source,
            from_model: None,
            cause: None,
        });
        self.push(entry)
    }

    /// Appends one route hop as a `model_change` entry: the row the call fell back to, the row it
    /// left, the failure that moved it, the step it reached, and the account and skipped accounts
    /// the hop carried. Returns the entry id.
    #[allow(clippy::too_many_arguments)]
    pub fn append_route_hop(
        &mut self,
        provider: &str,
        model_id: &str,
        from_model: &str,
        cause: &str,
        hop: usize,
        account: Option<&str>,
        skipped: Vec<SkippedAccount>,
    ) -> Result<String> {
        let entry = SessionEntry::ModelChange(ModelChangeEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
            account: account.map(str::to_owned),
            hop: Some(hop),
            skipped,
            source: ModelSource::Restored,
            from_model: Some(from_model.to_owned()),
            cause: Some(cause.to_owned()),
        });
        self.push(entry)
    }

    /// Appends a thinking level change as a child of the leaf. Returns the entry id.
    pub fn append_thinking_level_change(&mut self, level: ThinkingLevel) -> Result<String> {
        let entry = SessionEntry::ThinkingLevelChange(ThinkingLevelChangeEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            thinking_level: level.name().to_owned(),
        });
        self.push(entry)
    }

    /// Appends a compaction summary as a child of the leaf. `first_kept_entry_id` `None` keeps
    /// nothing and stores the entry's own id, as pi does. `method` marks a handoff, a summary
    /// written for a fresh context; an ordinary compaction passes `None`. Returns the entry id.
    /// Generating the summary is compaction's job; the store only records it. Frank writes no
    /// `system_message` on a summary it makes, and a loaded file keeps the one it carries.
    /// `notice` is stored beside the summary and follows it in context.
    #[allow(clippy::too_many_arguments)]
    pub fn append_compaction(
        &mut self,
        summary: &str,
        first_kept_entry_id: Option<&str>,
        tokens_before: u64,
        tokens_after: Option<u64>,
        details: Option<Value>,
        usage: Option<Usage>,
        method: Option<CompactionMethod>,
        notice: Option<String>,
    ) -> Result<String> {
        let id = self.new_entry_id();
        let entry = SessionEntry::Compaction(CompactionEntry {
            first_kept_entry_id: first_kept_entry_id.unwrap_or(&id).to_owned(),
            id,
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            summary: summary.to_owned(),
            tokens_before,
            tokens_after,
            method,
            notice,
            details,
            usage,
            system_message: None,
        });
        self.push(entry)
    }

    /// The messages the model would see if a compaction with this `summary` and
    /// `first_kept_entry_id` were appended now. Nothing is written; the caller counts them to give
    /// the entry its `tokens_after`.
    pub fn context_after_compaction(
        &self,
        summary: &str,
        first_kept_entry_id: Option<&str>,
        notice: Option<&str>,
        bash_run_cap: Option<usize>,
    ) -> Result<Vec<Message>> {
        let probe = SessionEntry::Compaction(CompactionEntry {
            id: String::new(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            summary: summary.to_owned(),
            first_kept_entry_id: first_kept_entry_id.unwrap_or_default().to_owned(),
            tokens_before: 0,
            tokens_after: None,
            method: None,
            notice: notice.map(str::to_owned),
            details: None,
            usage: None,
            system_message: None,
        });
        let branch = self.branch_slots(None);
        self.window_messages(&branch, Some(&probe), bash_run_cap)
    }

    /// Appends a generated handoff document, preserving the method label used by replay.
    pub fn append_handoff(
        &mut self,
        summary: &str,
        first_kept_entry_id: Option<&str>,
        tokens_before: u64,
        details: Option<Value>,
        usage: Option<Usage>,
        notice: Option<String>,
    ) -> Result<String> {
        let id = self.new_entry_id();
        let entry = SessionEntry::Compaction(CompactionEntry {
            first_kept_entry_id: first_kept_entry_id.unwrap_or(&id).to_owned(),
            id,
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            summary: summary.to_owned(),
            tokens_before,
            tokens_after: None,
            method: Some(CompactionMethod::handoff()),
            notice,
            details,
            usage,
            system_message: None,
        });
        self.push(entry)
    }

    /// Moves the leaf to `new_leaf` (`None` is before the first entry) and appends a summary of the
    /// abandoned path as its child, so the summary is the new leaf. `fromId` is the leaf the session
    /// held when this runs, the entry the branch leaves, or `root` when it held none. It is read before
    /// the leaf moves, as pi does. An id the session does not hold is an error, and the leaf does not
    /// move. Pi `branchWithSummary` (session-manager.ts:1600-1625@746d995). `details` and `usage` go on
    /// the entry when given.
    pub fn branch_with_summary(
        &mut self,
        new_leaf: Option<&str>,
        summary: &str,
        details: Option<Value>,
        usage: Option<Usage>,
    ) -> Result<String> {
        if let Some(id) = new_leaf
            && !self.by_id.contains_key(id)
        {
            bail!("Entry {id} not found");
        }
        let old_leaf = self.leaf_id.clone();
        let from_id = old_leaf.clone().unwrap_or_else(|| "root".to_owned());
        self.leaf_id = new_leaf.map(str::to_owned);
        self.recount();
        let entry = SessionEntry::BranchSummary(BranchSummaryEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            from_id,
            summary: summary.to_owned(),
            details,
            usage,
        });
        let pushed = self.push(entry);
        // A summary that was not written leaves the leaf where the move found it.
        if pushed.is_err() {
            self.leaf_id = old_leaf;
            self.recount();
        }
        pushed
    }

    /// Appends a session name as a child of the leaf. Line breaks in `name` become one space and
    /// the result is trimmed. Returns the name recorded. pi `appendSessionInfo`
    /// (session-manager.ts:1304-1316).
    pub fn append_session_info(&mut self, name: &str) -> Result<String> {
        let name = flatten_breaks(name);
        let entry = SessionEntry::SessionInfo(SessionInfoEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            name: Some(name.clone()),
        });
        self.push(entry)?;
        Ok(name)
    }

    /// Appends the goal as it stands after a round or an end, as a child of the leaf. Returns the
    /// entry id. The newest `goal` entry of a branch is the goal a resumed session reads back.
    pub fn append_goal(&mut self, record: &GoalRecord) -> Result<String> {
        let entry = SessionEntry::Goal(GoalEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            record: record.clone(),
        });
        self.push(entry)
    }

    /// Appends one ask's state as a child of the leaf, as an `asks` entry. Returns the entry id.
    /// Each change appends only the ask it changed: the newest `asks` entry for an ask id is that
    /// ask's state, and a closed ask's record drops it from the live list.
    pub fn append_ask(&mut self, ask: &AskRecord) -> Result<String> {
        let entry = SessionEntry::Asks(AskEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            ask: ask.clone(),
        });
        self.push(entry)
    }

    /// Appends the system prompt a session was built with, as a child of the leaf, and advances the
    /// leaf to it. The store assigns the id, parent and timestamp. Returns the entry id.
    pub fn append_system_prompt(&mut self, entry: SystemPromptEntry) -> Result<String> {
        let entry = SessionEntry::SystemPrompt(SystemPromptEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            ..entry
        });
        self.push(entry)
    }

    /// The system prompt the leaf's branch was built with: the nearest `system_prompt` entry on the
    /// path from the leaf to the root. `None` when the branch holds none, so a caller builds fresh.
    /// A body that cannot be read is a warning, and the same `None`.
    pub fn frozen_prompt(&self) -> Option<SystemPromptEntry> {
        let index = self
            .branch_back(None)
            .find(|&index| self.slots[index].head.kind == Kind::SystemPrompt)?;
        match self.body(index) {
            Ok(body) => match &*body {
                SessionEntry::SystemPrompt(entry) => Some(entry.clone()),
                _ => None,
            },
            Err(error) => {
                eprintln!("frank: warning: could not read the stored system prompt: {error:#}");
                None
            }
        }
    }

    /// Appends a brief amendment as a child of the leaf. The journal of a `brief_amend` the run's
    /// sink saw applied to the user message with `message_timestamp`. Returns the entry id.
    pub fn append_brief_amend(
        &mut self,
        edit: &BriefEdit,
        message_timestamp: u64,
    ) -> Result<String> {
        let entry = SessionEntry::BriefAmend(BriefAmendEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            section: edit.section.clone(),
            old: edit.old.clone(),
            new: edit.new.clone(),
            before: edit.before.clone(),
            after: edit.after.clone(),
            message_timestamp: Some(message_timestamp),
        });
        self.push(entry)
    }

    /// Records the fixed-context note the chat is about to say, unless the branch holds one in force.
    /// `Ok(false)` when it wrote nothing.
    pub fn record_fixed_note(&mut self, note: &str) -> Result<bool> {
        if self.fixed_note_in_force() {
            return Ok(false);
        }
        let entry = SessionEntry::FixedContextNote(FixedContextNoteEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            note: note.to_owned(),
            fallback: false,
        });
        self.push(entry)?;
        Ok(true)
    }

    /// Records the extractive-fallback notice. It is written whatever note is in force, and does not
    /// count as one.
    pub fn append_fallback_note(&mut self, note: &str) -> Result<()> {
        let entry = SessionEntry::FixedContextNote(FixedContextNoteEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            note: note.to_owned(),
            fallback: true,
        });
        self.push(entry)?;
        Ok(())
    }

    /// Whether a fixed-context note is in force on the current branch: the newest note, unless a
    /// compaction, a model change or a system prompt after it resets it. Reads no body.
    pub fn fixed_note_in_force(&self) -> bool {
        self.branch_back(None)
            .find_map(|index| self.slots[index].head.kind.fixed_note_step())
            == Some(FixedNoteStep::Note)
    }

    /// The newest model change on the current branch. Its body is resident, so the file is never read.
    pub fn last_model_change(&self) -> Option<ModelChangeEntry> {
        let index = self
            .branch_back(None)
            .find(|&index| self.slots[index].head.kind == Kind::ModelChange)?;
        match self.slots[index].body.as_deref()? {
            SessionEntry::ModelChange(change) => Some(change.clone()),
            _ => None,
        }
    }

    /// The time of the newest compaction on the current branch, in milliseconds. Only compaction
    /// spans are read; a branch with none reads no entry body.
    pub fn latest_compaction_millis(&self) -> Result<Option<u64>> {
        let mut file = None;
        for index in self.branch_back(None) {
            if self.slots[index].head.kind != Kind::Compaction {
                continue;
            }
            if let SessionEntry::Compaction(entry) = &*self.body_with(index, &mut file)? {
                return Ok(Some(millis_from_iso8601(&entry.timestamp)));
            }
        }
        Ok(None)
    }

    /// `tokens_after` of the newest compaction on the current branch. `None` when the branch has
    /// no compaction, or the entry was written before the field existed. The automatic check reads
    /// it so a row threshold below that size does not compact again until the context has grown.
    pub fn latest_compaction_tokens_after(&self) -> Result<Option<u64>> {
        let mut file = None;
        for index in self.branch_back(None) {
            if self.slots[index].head.kind != Kind::Compaction {
                continue;
            }
            if let SessionEntry::Compaction(entry) = &*self.body_with(index, &mut file)? {
                return Ok(entry.tokens_after);
            }
        }
        Ok(None)
    }

    /// The newest goal record on the session's branch. `None` when the branch recorded none.
    pub fn goal(&self) -> Option<GoalRecord> {
        self.resident().rev().find_map(|entry| match entry {
            SessionEntry::Goal(goal) => Some(goal.record.clone()),
            _ => None,
        })
    }

    /// The chat's live asks on the session's branch, oldest first: each `asks` entry holds one ask's
    /// state and the newest entry for an ask id wins; closed asks are left out.
    pub fn asks(&self) -> AskList {
        let mut seen = std::collections::HashSet::new();
        let mut live: Vec<AskRecord> = Vec::new();
        for entry in self.resident().rev() {
            let SessionEntry::Asks(asks) = entry else {
                continue;
            };
            if !seen.insert(asks.ask.id.as_str()) {
                continue;
            }
            if asks.ask.phase.is_live() {
                live.push(asks.ask.clone());
            }
        }
        // Newest first while folding backwards, so the asks run in front order: oldest first here.
        live.sort_by_key(|ask| ask.created_ms);
        AskList { asks: live }
    }

    /// Whether some ask state the session recorded satisfies `test`: every `asks` entry counts, of a
    /// closed ask too, newest first.
    pub fn any_ask(&self, test: impl Fn(&AskRecord) -> bool) -> bool {
        self.resident()
            .rev()
            .any(|entry| matches!(entry, SessionEntry::Asks(asks) if test(&asks.ask)))
    }

    /// The newest session name on the file, trimmed. `None` when no `session_info` entry exists or
    /// the newest one is blank: an older name is not a fallback. pi `getSessionName`
    /// (session-manager.ts:1317-1331).
    pub fn session_name(&self) -> Option<String> {
        self.resident().rev().find_map(|entry| match entry {
            SessionEntry::SessionInfo(info) => Some(
                info.name
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned),
            ),
            _ => None,
        })?
    }

    /// Appends a label for `target_id` as a child of the leaf. A non-empty `label` sets it; an
    /// empty one, or `None`, clears it. Line breaks flatten to spaces and the text is trimmed. An
    /// id the session does not hold is an error, and nothing is written. pi `appendLabelChange`
    /// (session-manager.ts:1441-1461@746d995).
    pub fn append_label_change(&mut self, target_id: &str, label: Option<&str>) -> Result<String> {
        if !self.by_id.contains_key(target_id) {
            bail!("Entry {target_id} not found");
        }
        let label = label.map(flatten_breaks).filter(|text| !text.is_empty());
        let entry = SessionEntry::Label(LabelEntry {
            id: self.new_entry_id(),
            parent_id: self.leaf_id.clone(),
            timestamp: now_iso8601(),
            target_id: target_id.to_owned(),
            label,
        });
        self.push(entry)
    }

    /// Every label the session holds now, by the entry it marks.
    pub fn labels(&self) -> HashMap<String, String> {
        let labels: Vec<SessionEntry> = self
            .resident()
            .filter(|entry| matches!(entry, SessionEntry::Label(_)))
            .cloned()
            .collect();
        super::entries::labels(&labels)
    }

    /// What the model sees: the messages on the active branch, compaction-aware, plus the latest
    /// model and thinking level on that branch. No copy of the messages is cached in memory: each
    /// call rebuilds them from the branch, and `build_session_context_handoff` returns the same
    /// context.
    /// `bash_run_cap` caps each `!` run's text in the messages; `None` keeps every run whole.
    pub fn build_session_context(&self, bash_run_cap: Option<usize>) -> Result<SessionContext> {
        let branch = self.branch_slots(None);
        let (model, thinking_level) = self.model_and_thinking(&branch)?;
        let messages = self.branch_context(&branch, bash_run_cap)?;
        let thinking_floor = self.context_thinking_floor(&branch, bash_run_cap)?;
        Ok(SessionContext {
            messages,
            thinking_floor,
            thinking_level,
            model,
        })
    }

    /// `build_session_context` for a caller that takes the messages for good, such as a resume that
    /// hands them to the agent's transcript. No context copy is cached in memory, so the messages are
    /// not held twice; it returns the same context as `build_session_context`.
    pub fn build_session_context_handoff(
        &self,
        bash_run_cap: Option<usize>,
    ) -> Result<SessionContext> {
        let branch = self.branch_slots(None);
        let (model, thinking_level) = self.model_and_thinking(&branch)?;
        let messages = self.branch_context(&branch, bash_run_cap)?;
        let thinking_floor = self.context_thinking_floor(&branch, bash_run_cap)?;
        Ok(SessionContext {
            messages,
            thinking_floor,
            thinking_level,
            model,
        })
    }

    /// The number of messages `build_session_context` returns, read from the entry heads without
    /// building any message. Only a compaction that carries a system message reads its body, to
    /// count that message.
    pub fn context_message_count(&self) -> Result<usize> {
        let branch = self.branch_slots(None);
        let heads: Vec<&EntryHead> = branch.iter().map(|&index| &self.slots[index].head).collect();
        let window = context_window(&heads);
        // The calls the window's assistant replies make: a tool result whose call none of them
        // answers is dropped from the context (`without_orphaned_tool_results`).
        let mut called: HashSet<&str> = HashSet::new();
        for &index in &window {
            if matches!(heads[index].kind, Kind::Message(Role::Assistant))
                && let Some(assistant) = &heads[index].assistant
            {
                for id in assistant.tool_call_ids.iter() {
                    called.insert(id.as_str());
                }
            }
        }
        let mut count = 0;
        let mut file = None;
        for (position, &index) in window.iter().enumerate() {
            let kind = heads[index].kind;
            if !gives_context(kind) {
                continue;
            }
            match kind {
                Kind::Message(Role::ToolResult) => {
                    if heads[index].tool_call_id().is_some_and(|id| called.contains(id)) {
                        count += 1;
                    }
                }
                Kind::Message(_) => count += 1,
                Kind::Compaction if position == 0 => {
                    // The summary, and the checkpoint system message when the compaction has one.
                    count += 1;
                    if let SessionEntry::Compaction(compaction) = &*self.body_with(branch[index], &mut file)?
                        && compaction.system_message.is_some()
                    {
                        count += 1;
                    }
                }
                Kind::BranchSummary => count += 1,
                Kind::BashExecution { exclude_from_context } if !exclude_from_context => {
                    count += 1;
                }
                _ => {}
            }
        }
        Ok(count)
    }

    /// The messages of `build_session_context` that a panel's roster seed reads: every tool
    /// result whose tool name `accept` takes that the context keeps (its call is made by a reply
    /// in the window), the newest assistant reply, and where the newest message that ends a reply
    /// is not that reply a bare user message at its place, so a walk newest first reads the same
    /// end. Only those entries' bodies are read; the tool names and call ids come from the heads.
    /// A prune record's reduced total for the newest reply is applied as `apply_prunes` applies
    /// it.
    pub fn panel_seed_messages(&self, accept: &dyn Fn(&str) -> bool) -> Result<Vec<Message>> {
        let branch = self.branch_slots(None);
        let heads: Vec<&EntryHead> = branch.iter().map(|&index| &self.slots[index].head).collect();
        let window = context_window(&heads);
        // The calls the window's assistant replies make, read from the heads without a body.
        let mut called: HashSet<&str> = HashSet::new();
        for &index in &window {
            if matches!(heads[index].kind, Kind::Message(Role::Assistant))
                && let Some(assistant) = &heads[index].assistant
            {
                for id in assistant.tool_call_ids.iter() {
                    called.insert(id.as_str());
                }
            }
        }
        // The newest assistant reply, and the newest message that ends a reply (`end_of`): a
        // reply ends at an assistant message, a user or custom message, a compaction's summary,
        // a branch summary, or a `!` run's text. Newest first, so only the newest is read.
        let mut newest_reply: Option<usize> = None;
        let mut newest_end: Option<(usize, bool)> = None;
        for (position, &index) in window.iter().enumerate().rev() {
            let kind = heads[index].kind;
            if !gives_context(kind) {
                continue;
            }
            if matches!(kind, Kind::Message(Role::Assistant)) && newest_reply.is_none() {
                newest_reply = Some(position);
            }
            if newest_end.is_none() {
                match kind {
                    Kind::Message(Role::Assistant) => newest_end = Some((position, true)),
                    Kind::Message(Role::User) => newest_end = Some((position, false)),
                    Kind::Message(_) => {}
                    Kind::Compaction if position == 0 => newest_end = Some((position, false)),
                    Kind::BranchSummary => newest_end = Some((position, false)),
                    Kind::BashExecution { exclude_from_context } if !exclude_from_context => {
                        newest_end = Some((position, false));
                    }
                    _ => {}
                }
            }
            if newest_end.is_some() && newest_reply.is_some() {
                break;
            }
        }
        let mut picked: Vec<(usize, Message)> = Vec::new();
        let mut file = None;
        for (position, &index) in window.iter().enumerate() {
            match heads[index].kind {
                Kind::Message(Role::ToolResult) => {
                    let wanted = heads[index].tool_name().is_some_and(accept);
                    if !wanted {
                        continue;
                    }
                    if let SessionEntry::Message(entry) = &*self.body_with(branch[index], &mut file)?
                        && let Message::ToolResult(result) = &entry.message
                        && called.contains(result.tool_call_id.as_str())
                    {
                        picked.push((position, entry.message.clone()));
                    }
                }
                Kind::Message(Role::Assistant) if Some(position) == newest_reply => {
                    if let SessionEntry::Message(entry) = &*self.body_with(branch[index], &mut file)? {
                        picked.push((position, entry.message.clone()));
                    }
                }
                _ => {}
            }
        }
        if let Some((_, Message::Assistant(reply))) =
            picked.iter_mut().find(|(_, message)| matches!(message, Message::Assistant(_)))
        {
            for (_, record) in self.prune_records(&branch)? {
                for reduced in &record.replies {
                    if reduced.message_timestamp == reply.timestamp {
                        reply.usage.total_tokens = Some(reduced.total_tokens);
                    }
                }
            }
        }
        if let Some((position, false)) = newest_end {
            picked.push((
                position,
                Message::User(frank_types::UserMessage {
                    content: frank_types::UserMessageContent::Text(String::new()),
                    timestamp: 0,
                }),
            ));
        }
        picked.sort_by_key(|(position, _)| *position);
        Ok(picked.into_iter().map(|(_, message)| message).collect())
    }

    /// The `thinking_floor` a request over this session's leaf carries: the leading context messages
    /// a rewrite of the request prefix makes unreplayable. A provider binds a thinking signature to
    /// the whole prefix it was minted under, the system prompt and every message before the block,
    /// and refuses a block from another prefix with HTTP 400; so every block from before a rewrite
    /// is stale. Two entries rewrite it: a `Compaction`, which replaces the history behind the kept
    /// tail with a summary, and a `SystemPrompt`, which changes the prompt for every message before
    /// it. The floor is the message count through the newest of either on the branch, and stays
    /// there while the stale blocks stay in the context, because a block minted under the old prefix
    /// never becomes valid again. No rewrite, or one before the branch's first message, gives 0.
    ///
    /// `bash_run_cap` cannot change the count: it only shortens text, and the one count read from a
    /// body is a leading compaction's summary length, which the cap does not touch.
    pub fn thinking_floor(&self) -> Result<usize> {
        let branch = self.branch_slots(None);
        self.context_thinking_floor(&branch, None)
    }

    /// `thinking_floor` over `branch` (slot indices, root to leaf); see the public method.
    fn context_thinking_floor(
        &self,
        branch: &[usize],
        bash_run_cap: Option<usize>,
    ) -> Result<usize> {
        let Some(boundary) = branch.iter().rposition(|&index| {
            matches!(self.slots[index].head.kind, Kind::Compaction | Kind::SystemPrompt)
        }) else {
            return Ok(0);
        };
        let heads: Vec<&EntryHead> = branch.iter().map(|&index| &self.slots[index].head).collect();
        let window = context_window(&heads);
        // Every window entry at or before the rewrite in branch order sits behind it: the kept tail
        // of a compaction (which the window puts first) and the summary itself, or the messages a
        // prompt entry was appended after.
        let included = window
            .iter()
            .position(|&ctx| ctx > boundary)
            .unwrap_or(window.len());
        self.prefix_message_count(branch, &window, included, bash_run_cap, None)
    }

    /// The newest messages of `build_session_context` that fit `max_bytes`, without reading the
    /// bodies the window leaves out. `first` is the index of the first returned message in that full
    /// list, `total` is the length of the full list, and `older_bytes` is the on-disk weight of the
    /// entries left out. The newest message is kept even when it alone is over budget.
    pub fn context_page(
        &self,
        bash_run_cap: Option<usize>,
        max_bytes: usize,
    ) -> Result<(Vec<Message>, usize, usize, u64)> {
        let branch = self.branch_slots(None);
        let heads: Vec<&EntryHead> = branch.iter().map(|&index| &self.slots[index].head).collect();
        let window = context_window(&heads);
        let compaction = compaction_in(&window, &heads);
        let mut file = None;
        let mut chunks: Vec<Vec<Message>> = Vec::new();
        let mut used = 0usize;
        let mut included_from = window.len();
        for pos in (0..window.len()).rev() {
            let ctx = window[pos];
            if !gives_context(heads[ctx].kind) {
                continue;
            }
            let entry = self.body_with(branch[ctx], &mut file)?;
            let mut msgs = context_messages(&entry, pos, bash_run_cap);
            if msgs.is_empty() {
                continue;
            }
            if compaction.is_some_and(|at| ctx < at) {
                msgs.iter_mut().for_each(reword_withheld_result);
            }
            let size = msgs.iter().map(message_json_len).sum::<usize>();
            if !chunks.is_empty() && used.saturating_add(size) > max_bytes {
                break;
            }
            used = used.saturating_add(size);
            chunks.push(msgs);
            included_from = pos;
        }
        chunks.reverse();
        let mut messages: Vec<Message> = chunks.into_iter().flatten().collect();
        for amend in self.brief_amends(&branch)? {
            apply_brief_amend(&mut messages, &amend);
        }
        self.apply_prunes(&branch, &mut messages)?;
        // history() drops a tool result whose call is not on the branch. The page has to drop the
        // same ones, or first_index disagrees with get_messages and a page-back duplicates a row.
        // Assistant bodies are read only when the window holds a tool result.
        let calls = self.context_tool_calls(&branch, &window)?;
        if let Some(calls) = &calls {
            messages.retain(|message| match message {
                Message::ToolResult(result) => calls.contains(&result.tool_call_id),
                _ => true,
            });
        }
        let prefix = self.prefix_message_count(
            &branch,
            &window,
            included_from,
            bash_run_cap,
            calls.as_ref(),
        )?;
        let older = older_span_bytes(self, &branch, &window, included_from);
        let total = prefix + messages.len();
        Ok((messages, prefix, total, older))
    }

    /// Tool call ids on the context window, or `None` when the window holds no tool result, so a
    /// session of user messages reads no assistant body to prove it has no orphan.
    fn context_tool_calls(
        &self,
        branch: &[usize],
        window: &[usize],
    ) -> Result<Option<HashSet<String>>> {
        let any_result = window.iter().any(|&ctx| {
            matches!(self.slots[branch[ctx]].head.kind, Kind::Message(Role::ToolResult))
        });
        if !any_result {
            return Ok(None);
        }
        let mut calls = HashSet::new();
        let mut file = None;
        for &ctx in window {
            if self.slots[branch[ctx]].head.kind != Kind::Message(Role::Assistant) {
                continue;
            }
            let entry = self.body_with(branch[ctx], &mut file)?;
            let SessionEntry::Message(message) = &*entry else {
                continue;
            };
            let Message::Assistant(assistant) = &message.message else {
                continue;
            };
            for block in &assistant.content {
                if let AssistantContent::ToolCall(call) = block {
                    calls.insert(call.id.clone());
                }
            }
        }
        Ok(Some(calls))
    }

    /// How many model messages the context entries before `included_from` produce. Message kinds
    /// are one each, so a prefix is counted from heads. A leading compaction is the exception: its
    /// summary may carry a system message, and that body is the one prefix entry read.
    fn prefix_message_count(
        &self,
        branch: &[usize],
        window: &[usize],
        included_from: usize,
        bash_run_cap: Option<usize>,
        calls: Option<&HashSet<String>>,
    ) -> Result<usize> {
        let mut count = 0usize;
        let mut file = None;
        for (pos, ctx) in window.iter().copied().enumerate().take(included_from) {
            let kind = self.slots[branch[ctx]].head.kind;
            count += match kind {
                Kind::Message(Role::ToolResult) => match calls {
                    None => 1,
                    Some(calls) => {
                        let entry = self.body_with(branch[ctx], &mut file)?;
                        match &*entry {
                            SessionEntry::Message(message) => match &message.message {
                                Message::ToolResult(result) => {
                                    usize::from(calls.contains(&result.tool_call_id))
                                }
                                _ => 0,
                            },
                            _ => 0,
                        }
                    }
                },
                Kind::Message(_) => 1,
                Kind::BranchSummary => 1,
                Kind::BashExecution { exclude_from_context } => usize::from(!exclude_from_context),
                Kind::Compaction if pos == 0 => {
                    let entry = self.body_with(branch[ctx], &mut file)?;
                    context_messages(&entry, pos, bash_run_cap).len()
                }
                _ => 0,
            };
        }
        Ok(count)
    }

    /// The messages `build_session_context` returns for the branch `branch` (slot indices, root to
    /// leaf): the window rebuilt from the branch, with its brief amends applied. Nothing is cached.
    fn branch_context(&self, branch: &[usize], bash_run_cap: Option<usize>) -> Result<Vec<Message>> {
        let mut messages = self.window_messages(branch, None, bash_run_cap)?;
        for amend in self.brief_amends(branch)? {
            apply_brief_amend(&mut messages, &amend);
        }
        Ok(messages)
    }

    /// The model, thinking level and message presence `build_session_context` would give, without
    /// cloning any message. `has_messages` is exact: a compaction always yields its summary, a
    /// tool result survives only beside the assistant message that carries its call (which is itself
    /// a message entry), and an excluded bash run yields nothing.
    pub fn context_head(&self) -> Result<ContextHead> {
        let branch = self.branch_slots(None);
        let (model, thinking_level) = self.model_and_thinking(&branch)?;
        let has_messages = branch.iter().any(|&index| match self.slots[index].head.kind {
            Kind::Compaction | Kind::BranchSummary => true,
            Kind::Message(role) => role != Role::ToolResult,
            Kind::BashExecution { exclude_from_context } => !exclude_from_context,
            _ => false,
        });
        Ok(ContextHead {
            model,
            thinking_level,
            has_messages,
        })
    }

    /// The first user message the model sees, built with `bash_run_cap` as `build_session_context`
    /// builds it, so its text matches the first user message of that context. The orphan-tool-result
    /// filter removes only tool results, so it cannot change which user message comes first.
    pub fn first_user_message(&self, bash_run_cap: Option<usize>) -> Result<Option<Message>> {
        let branch = self.branch_slots(None);
        let heads: Vec<&EntryHead> = branch.iter().map(|&index| &self.slots[index].head).collect();
        for (position, index) in context_window(&heads).into_iter().enumerate() {
            let entry = self.body(branch[index])?;
            let first = context_messages(&entry, position, bash_run_cap)
                .into_iter()
                .find(|m| matches!(m, Message::User(_)));
            if let Some(mut first) = first {
                // The first user message is the first one the context holds, so an amendment can
                // only replace it, never a later one, when it is the one `before` names.
                for amend in self.brief_amends(&branch)? {
                    apply_brief_amend(std::slice::from_mut(&mut first), &amend);
                }
                return Ok(Some(first));
            }
        }
        Ok(None)
    }

    /// The brief amendments on the branch `branch` (slot indices), in order. Only the entries of
    /// kind `BriefAmend` have their bodies read.
    fn brief_amends(&self, branch: &[usize]) -> Result<Vec<BriefAmendEntry>> {
        let mut file = None;
        let mut amends = Vec::new();
        for &index in branch {
            if self.slots[index].head.kind != Kind::BriefAmend {
                continue;
            }
            if let SessionEntry::BriefAmend(entry) = &*self.body_with(index, &mut file)? {
                amends.push(entry.clone());
            }
        }
        Ok(amends)
    }

    /// The entry at slot `index`: borrowed when its body is resident, else read back from its span
    /// in the file.
    fn body(&self, index: usize) -> Result<Cow<'_, SessionEntry>> {
        self.body_with(index, &mut None)
    }

    /// `body`, reading from `file` (opened on first use and kept for the caller's loop), so a scan
    /// over a long transcript opens the session file once instead of once per entry.
    fn body_with(&self, index: usize, file: &mut Option<File>) -> Result<Cow<'_, SessionEntry>> {
        let slot = &self.slots[index];
        if let Some(body) = slot.body.as_deref() {
            return Ok(Cow::Borrowed(body));
        }
        let (Some(path), Some(span)) = (self.file.as_deref(), slot.span) else {
            bail!(
                "session entry {} has neither a body nor a span in a file",
                slot.head.id
            );
        };
        if let (None, Access::Reader(Some(pinned))) = (&file, &self.access) {
            *file = Some(pinned.try_clone()?);
        }
        window::read_span_lazy(file, path, slot, span)
    }

    /// The slot indices from `from`, or from the leaf when `from` is `None`, toward the root,
    /// walked as the caller takes them. A missing parent ends the walk, unless a corrupt line sits
    /// between this entry and the previous one in the file: that line was the missing parent, and
    /// stopping would cut the branch. A corrupt parent cycle repeats slots, so the walk is bounded
    /// by the slot count: a first-match reader sees every slot of the branch and still terminates.
    fn branch_back(&self, from: Option<&str>) -> impl Iterator<Item = usize> + '_ {
        let start = from
            .or(self.leaf_id.as_deref())
            .and_then(|id| self.by_id.get(id).copied());
        std::iter::successors(start, |&index| {
            let id = self.slots[index].head.parent_id.as_deref()?;
            self.by_id
                .get(id)
                .copied()
                .or_else(|| self.parent_across_corrupt(index))
        })
        .take(self.slots.len())
    }

    /// `branch_back` from the root to `from`, each slot once: a repeated slot is a corrupt parent
    /// cycle and ends the walk.
    fn branch_slots(&self, from: Option<&str>) -> Vec<usize> {
        let mut seen = vec![false; self.slots.len()];
        let mut branch: Vec<usize> = self
            .branch_back(from)
            .take_while(|&index| !std::mem::replace(&mut seen[index], true))
            .collect();
        branch.reverse();
        branch
    }

    /// The previous file-order slot when a complete undecodable line lies between it and `index`.
    /// That line never became a slot, so a child that named it as `parentId` would otherwise end
    /// the walk and drop every entry before the hole.
    fn parent_across_corrupt(&self, index: usize) -> Option<usize> {
        let prev = index.checked_sub(1)?;
        let prev_end = self.slots[prev].span.map(|span| span.offset + span.len)?;
        let this_start = self.slots[index].span.map(|span| span.offset)?;
        let between = self.tombstones.iter().any(|tombstone| {
            tombstone.raw.is_some() && tombstone.start >= prev_end && tombstone.start < this_start
        });
        between.then_some(prev)
    }

    /// The entries whose body is resident, in file order. Every entry of a kind that keeps its body
    /// (`Kind::keeps_body`) is among them, so a walker of those kinds sees all of them.
    fn resident(&self) -> impl DoubleEndedIterator<Item = &SessionEntry> {
        self.slots.iter().filter_map(|slot| slot.body.as_deref())
    }

    /// The model the branch `branch` (slot indices) last used and the thinking level it last saved.
    /// The last one wins. An assistant reply names its model in its head; a model or thinking change
    /// is read from its body, which is resident.
    fn model_and_thinking(
        &self,
        branch: &[usize],
    ) -> Result<(Option<SessionModel>, Option<String>)> {
        let mut thinking_level = None;
        let mut model = None;
        for &index in branch {
            let head = &self.slots[index].head;
            match head.kind {
                Kind::Message(Role::Assistant) => {
                    model = head.assistant.as_deref().map(|assistant| (*assistant.model).clone());
                }
                Kind::ModelChange | Kind::ThinkingLevelChange => match &*self.body(index)? {
                    SessionEntry::ThinkingLevelChange(change) => {
                        thinking_level = Some(change.thinking_level.clone());
                    }
                    SessionEntry::ModelChange(change) => {
                        model = Some(SessionModel {
                            provider: change.provider.clone(),
                            model_id: change.model_id.clone(),
                        });
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        Ok((model, thinking_level))
    }

    /// The messages the model sees over the branch `branch` (slot indices, root to leaf), with
    /// the branch's tool result prunes applied and
    /// `extra` appended as one entry that is not in the tree yet. A body is read only when the
    /// window keeps its entry. A result the newest compaction kept that was withheld for a full
    /// context is reworded, since the compaction made room again.
    fn window_messages(
        &self,
        branch: &[usize],
        extra: Option<&SessionEntry>,
        bash_run_cap: Option<usize>,
    ) -> Result<Vec<Message>> {
        let extra_head = extra.map(|entry| EntryHead::of(entry, &mut ModelPool::new()));
        let mut heads: Vec<&EntryHead> = branch
            .iter()
            .map(|&index| &self.slots[index].head)
            .collect();
        heads.extend(extra_head.as_ref());
        let mut messages = Vec::new();
        let mut file = None;
        let window = context_window(&heads);
        let compaction = compaction_in(&window, &heads);
        for (position, index) in window.into_iter().enumerate() {
            if !gives_context(heads[index].kind) {
                continue;
            }
            let entry = match (branch.get(index), extra) {
                (Some(&slot), _) => self.body_with(slot, &mut file)?,
                (None, Some(extra)) => Cow::Borrowed(extra),
                (None, None) => bail!("context window index {index} is past the branch"),
            };
            let from = messages.len();
            messages.extend(context_messages(&entry, position, bash_run_cap));
            if compaction.is_some_and(|at| index < at) {
                messages[from..].iter_mut().for_each(reword_withheld_result);
            }
        }
        self.apply_prunes(branch, &mut messages)?;
        Ok(without_orphaned_tool_results(messages))
    }

    /// The entry with this id, as pi's `getEntry` (session-manager.ts:1412).
    pub fn entry(&self, id: &str) -> Result<Option<Cow<'_, SessionEntry>>> {
        match self.by_id.get(id) {
            Some(&index) => self.body(index).map(Some),
            None => Ok(None),
        }
    }

    /// The entries from the root to `from`, or to the leaf when `from` is `None`. A missing parent
    /// ends the walk. A repeated id is a corrupt parent cycle and ends it too, so a reopen cannot
    /// spin. pi `getBranch` (session-manager.ts:1469), with the visited-set stop from the reference implementation
    /// `SessionIndex.#walk`.
    pub fn get_branch(&self, from: Option<&str>) -> Result<Vec<Cow<'_, SessionEntry>>> {
        let indices = self.branch_slots(from);
        let mut file = None;
        indices
            .into_iter()
            .map(|index| self.body_with(index, &mut file))
            .collect()
    }

    /// Every conversation message on the branch, newest first, cloned. The walk follows parent links
    /// from the leaf as the iterator advances and reads only the entries the caller takes, so a
    /// caller that stops early (the memory pass takes a bounded tail) never walks or reads the rest
    /// of the branch. One file handle serves the whole iteration.
    pub fn branch_messages_newest_first(&self) -> impl Iterator<Item = Result<Message>> + '_ {
        let mut file = None;
        let mut seen = HashSet::new();
        let mut current = self.leaf_id.as_deref().and_then(|id| self.by_id.get(id).copied());
        std::iter::from_fn(move || {
            while let Some(index) = current {
                let head = &self.slots[index].head;
                if !seen.insert(&*head.id) {
                    current = None;
                    break;
                }
                current = head
                    .parent_id
                    .as_deref()
                    .and_then(|id| self.by_id.get(id).copied());
                if !matches!(head.kind, Kind::Message(_)) {
                    continue;
                }
                match self.body_with(index, &mut file) {
                    Err(error) => return Some(Err(error)),
                    Ok(entry) => {
                        if let SessionEntry::Message(entry) = &*entry {
                            return Some(Ok(entry.message.clone()));
                        }
                    }
                }
            }
            None
        })
    }

    /// The conversation messages on the active branch whose kind `wanted` accepts, root to leaf. Each
    /// wanted body is read through one file handle for the whole walk, and its message is moved out
    /// of the body when the body was read from disk (cloned when it is resident). No list of whole
    /// entries is built first, so only the messages themselves are held.
    fn branch_message_bodies(&self, wanted: impl Fn(Kind) -> bool) -> Result<Vec<Message>> {
        let mut file = None;
        let mut messages = Vec::new();
        for index in self.branch_slots(None) {
            if !wanted(self.slots[index].head.kind) {
                continue;
            }
            match self.body_with(index, &mut file)? {
                Cow::Borrowed(SessionEntry::Message(entry)) => messages.push(entry.message.clone()),
                Cow::Owned(SessionEntry::Message(entry)) => messages.push(entry.message),
                _ => {}
            }
        }
        Ok(messages)
    }

    /// Every conversation message on the branch, root to leaf. Compaction is ignored, so this is the
    /// full history, not what the model sees.
    pub fn branch_messages(&self) -> Result<Vec<Message>> {
        self.branch_message_bodies(|kind| matches!(kind, Kind::Message(_)))
    }

    /// The conversation messages on the branch whose role is one of `roles`, root to leaf.
    /// Messages of other roles are never read from disk.
    pub fn branch_messages_roles(&self, roles: &[Role]) -> Result<Vec<Message>> {
        self.branch_message_bodies(
            |kind| matches!(kind, Kind::Message(role) if roles.contains(&role)),
        )
    }

    /// Whether the active branch holds a conversation message of `role`, read from the heads: no body
    /// is loaded.
    pub fn branch_has_message_role(&self, role: Role) -> bool {
        self.branch_slots(None)
            .into_iter()
            .any(|index| self.slots[index].head.kind == Kind::Message(role))
    }

    /// The session's header line, as read from or written to the file.
    pub fn header(&self) -> &SessionHeader {
        &self.header
    }
    /// Records the initial child build before its first conversation entry is persisted.
    pub fn set_child_composition(&mut self, composition: super::entries::ChildComposition) {
        if !self.flushed || self.file.is_none() {
            self.header.child_composition = Some(composition);
        }
    }

    /// The session file this manager reads and writes, or `None` for a session held in memory.
    pub fn path(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    /// How many entries the file holds, read from the heads: no body is loaded.
    pub fn entry_count(&self) -> usize {
        self.slots.len()
    }

    /// Every entry id in file order, read from the heads: no body is loaded.
    pub fn entry_ids(&self) -> impl Iterator<Item = &str> {
        self.slots.iter().map(|slot| &*slot.head.id)
    }

    /// Every entry in file order, state and unknown kinds included.
    pub fn entries(&self) -> Result<Vec<Cow<'_, SessionEntry>>> {
        self.entries_of_kinds(false, |_| true)
    }

    /// The entries whose kind `wanted` accepts: the active branch from root to leaf when `branch_only`,
    /// else the whole file in file order. A body that is not resident is read back through one file
    /// handle opened for this call, and an entry of any other kind is never read from disk.
    pub fn entries_of_kinds(
        &self,
        branch_only: bool,
        wanted: impl Fn(Kind) -> bool,
    ) -> Result<Vec<Cow<'_, SessionEntry>>> {
        let indices: Vec<usize> = if branch_only {
            self.branch_slots(None)
        } else {
            (0..self.slots.len()).collect()
        };
        let mut file = None;
        indices
            .into_iter()
            .filter(|&index| wanted(self.slots[index].head.kind))
            .map(|index| self.body_with(index, &mut file))
            .collect()
    }

    /// The active branch's tool result messages, leaf to root. A body is read only when the caller
    /// takes it, through one file handle for the whole iteration.
    pub fn branch_tool_results_newest_first(&self) -> impl Iterator<Item = Result<Cow<'_, Message>>> {
        let mut file = None;
        self.branch_slots(None)
            .into_iter()
            .rev()
            .filter(|&index| self.slots[index].head.kind == Kind::Message(Role::ToolResult))
            .filter_map(move |index| match self.body_with(index, &mut file) {
                Ok(Cow::Borrowed(SessionEntry::Message(entry))) => Some(Ok(Cow::Borrowed(&entry.message))),
                Ok(Cow::Owned(SessionEntry::Message(entry))) => Some(Ok(Cow::Owned(entry.message))),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
    }

    /// When the branch's newest assistant reply was appended, in Unix milliseconds: the time its
    /// tool calls could first start. `None` when the branch holds no reply.
    pub fn last_reply_written_ms(&self) -> Result<Option<u64>> {
        let Some(&index) = self
            .branch_slots(None)
            .iter()
            .rev()
            .find(|&&index| self.slots[index].head.kind == Kind::Message(Role::Assistant))
        else {
            return Ok(None);
        };
        let entry = self.body_with(index, &mut None)?;
        Ok(DateTime::parse_from_rfc3339(entry.timestamp())
            .ok()
            .and_then(|at| u64::try_from(at.timestamp_millis()).ok()))
    }

    /// Bytes the entry tree holds in RAM: every head, and every body that is resident.
    pub fn entries_bytes(&self) -> u64 {
        let mut counted = HashSet::new();
        self.slots
            .iter()
            .map(|slot| head_bytes(&slot.head, &mut counted) + slot.body.as_deref().map_or(0, entry_bytes))
            .sum()
    }

    /// The id of the leaf: the entry the next entry becomes a child of.
    pub fn leaf_id(&self) -> Option<&str> {
        self.leaf_id.as_deref()
    }

    /// The token and cost totals over the current branch's assistant replies, compaction or not.
    pub fn usage_totals(&self) -> SessionTotals {
        self.totals
    }

    /// Sums the totals over the branch from the leaf to the root. Every leaf move calls it; `push`
    /// adds its one entry instead, because that entry's parent is the leaf it replaces.
    fn recount(&mut self) {
        let mut totals = SessionTotals::ZERO;
        for index in self.branch_slots(None) {
            if let Some(reply) = self.slots[index].head.assistant.as_deref() {
                totals.add(reply);
            }
        }
        self.totals = totals;
    }

    /// Moves the leaf to `id`, so the next append becomes its child and starts a sibling branch.
    /// pi `branch` (session-manager.ts:1579). An id the session does not hold is an error. The move
    /// writes nothing: pi keeps the leaf in memory, and the entry the next turn appends carries the
    /// branch into the file.
    pub fn branch(&mut self, id: &str) -> Result<()> {
        if !self.by_id.contains_key(id) {
            bail!("Entry {id} not found");
        }
        self.leaf_id = Some(id.to_owned());
        self.recount();
        Ok(())
    }

    /// Moves the leaf before the first entry, so the next append is a new root. pi `resetLeaf`
    /// (session-manager.ts:1591).
    pub fn reset_leaf(&mut self) {
        self.leaf_id = None;
        self.recount();
    }

    /// Moves the leaf to `to` and appends the `custom` entry that records the move there. A refused
    /// append leaves the leaf where it was.
    pub fn move_and_mark(&mut self, to: Option<&str>, custom_type: &str, content: &str) -> Result<()> {
        let left = self.leaf_id().map(str::to_owned);
        self.set_leaf(to)?;
        if let Err(error) = self.append_custom(custom_type, content) {
            self.set_leaf(left.as_deref())?;
            return Err(error);
        }
        Ok(())
    }

    fn set_leaf(&mut self, to: Option<&str>) -> Result<()> {
        match to {
            Some(id) => self.branch(id),
            None => {
                self.reset_leaf();
                Ok(())
            }
        }
    }

    /// Whether the active branch holds a user or assistant message, or a `bash_execution` run.
    /// It decides when a session file is first written.
    pub fn has_conversation(&self) -> Result<bool> {
        Ok(self
            .branch_back(None)
            .any(|index| self.slots[index].head.kind.is_conversation()))
    }

    /// The id of the entry at 1-based position `seq` in file order, or `None` past the end.
    pub fn seq_id(&self, seq: usize) -> Option<&str> {
        self.slots
            .get(seq.checked_sub(1)?)
            .map(|slot| &*slot.head.id)
    }

    /// The 1-based file-order position of the entry with this id, or `None` when absent.
    pub fn seq_of(&self, id: &str) -> Option<usize> {
        self.by_id.get(id).map(|index| index + 1)
    }

    /// The lines skipped when the file was read: non-blank lines that did not parse, and a torn
    /// last line. Empty for a session that was not read from disk.
    pub fn tombstones(&self) -> &[Tombstone] {
        &self.tombstones
    }

    /// Builds a branch manager, carrying this session's lane name onto the branch only when `keep_lane`.
    /// A root chat branching a lane-headed session passes `false`; the branch persists inside
    /// this call, so the lane name must be settled here, before the write.
    fn branch_manager_keep_lane(&self, leaf: &str, keep_lane: bool) -> Result<SessionManager> {
        if !self.by_id.contains_key(leaf) {
            bail!("Entry {leaf} not found");
        }
        let branch: Vec<SessionEntry> = self
            .get_branch(Some(leaf))?
            .into_iter()
            .map(Cow::into_owned)
            .collect();
        let mut header = new_header();
        header.parent_session = Some(self.header.id.clone());
        header.inherited_event_count = Some(branch.len());
        header.rewind_doubt_line = self.rewind_doubt_line()?;
        // The sink and the lane name belong to the running chat, not to the file.
        // A new file identity must keep both, or the next call is journaled and never indexed.
        if keep_lane {
            header.lane.clone_from(&self.header.lane);
            header.trigger = self.header.trigger;
        }
        let file = self
            .file
            .as_deref()
            .and_then(Path::parent)
            .map(|dir| session_file_path(dir, &header));
        let mut models = ModelPool::new();
        let slots = branch
            .into_iter()
            .map(|entry| Slot::new(entry, None, &mut models))
            .collect();
        let mut manager = SessionManager::new(file, false, header, slots);
        manager.carry_write_limit(self.write_limit_record()?)?;
        manager.persist()?;
        Ok(manager)
    }

    /// Copies the root-to-`leaf` path into a new session whose `parentSession` is this session's id,
    /// then makes that session current. The file is written only when the path holds a
    /// conversation; the returned path is the file written, if any. pi `createBranchedSession`
    /// (session-manager.ts:1632). The lane name is carried onto the new file only when
    /// `keep_lane`: a root chat branching a lane-headed session passes `false`.
    pub fn create_branched_session_keep_lane(
        &mut self,
        leaf: &str,
        keep_lane: bool,
    ) -> Result<Option<PathBuf>> {
        let mut manager = self.branch_manager_keep_lane(leaf, keep_lane)?;
        manager.call_sink = self.call_sink.take();
        manager.entry_sink = self.entry_sink.take();
        let written = manager.file.clone().filter(|_| manager.flushed);
        // The reply names this file, and dropping the old manager waits only for the old one.
        manager.flush_transcript();
        *self = manager;
        Ok(written)
    }

    /// Copies the branch to a new session file without replacing this session: the copy holds the entries saved so far and the session keeps its file. The lane name is carried onto the copy only when `keep_lane`.
    pub fn copy_branch_keep_lane(&self, leaf: &str, keep_lane: bool) -> Result<Option<PathBuf>> {
        let manager = self.branch_manager_keep_lane(leaf, keep_lane)?;
        Ok(manager.file.clone().filter(|_| manager.flushed))
    }

    /// Replaces this session with an empty one in the same directory, whose `parentSession` is this
    /// session's id when it has a file. Nothing is written until a message is appended. pi's root
    /// fork case (agent-session-runtime.ts:262-350). The lane name is carried onto the child only
    /// when `keep_lane`.
    pub fn new_child_session_keep_lane(&mut self, keep_lane: bool) -> Result<Option<PathBuf>> {
        let write_limit = self.write_limit_record()?;
        let mut header = new_header();
        header.parent_session = self.file.as_ref().map(|_| self.header.id.clone());
        if keep_lane {
            header.lane.clone_from(&self.header.lane);
            header.trigger = self.header.trigger;
        }
        let file = self
            .file
            .as_deref()
            .and_then(Path::parent)
            .map(|dir| session_file_path(dir, &header));
        let mut manager = SessionManager::new(file, false, header, Vec::new());
        manager.call_sink = self.call_sink.take();
        manager.entry_sink = self.entry_sink.take();
        *self = manager;
        self.carry_write_limit(write_limit)?;
        Ok(None)
    }

    /// Names `parent` as this session's parent, as given: nothing checks that the session exists. Only a
    /// session nothing has written can change: a file-backed one until its header is written with its
    /// first conversation message, and an in-memory one always, since it is never written. The entries the chat recorded at build, such as the model, stay in place.
    pub fn set_parent_session(&mut self, parent: &str) -> Result<()> {
        if self.flushed && self.file.is_some() {
            bail!(
                "session {} is already written, so its parent cannot change",
                self.header.id
            );
        }
        self.header.parent_session = Some(parent.to_owned());
        Ok(())
    }

    /// The header line, then one line per entry on the active branch from root to leaf, each ending
    /// in a newline. pi `session-export.ts:9-44` writes this JSONL shape.
    pub fn branch_jsonl(&self) -> Result<String> {
        let branch = self.get_branch(None)?;
        let mut header = self.header.clone();
        if let Some(count) = header.inherited_event_count.as_mut() {
            *count = branch
                .iter()
                .take_while(|entry| self.by_id.get(entry.id()).is_some_and(|index| *index < *count))
                .count();
        }
        let mut text = json_line(&header)?;
        for entry in &branch {
            text.push_str(&json_line(&**entry)?);
        }
        Ok(text)
    }

    /// Every user message with non-blank text, in file order, as `(entry id, text)`. The fork
    /// picker lists these. pi `getUserMessagesForForking` (agent-session.ts:4186).
    pub fn user_messages(&self) -> Result<Vec<(String, String)>> {
        let mut messages = Vec::new();
        let mut file = None;
        for index in 0..self.slots.len() {
            if self.slots[index].head.kind != Kind::Message(Role::User) {
                continue;
            }
            let entry = self.body_with(index, &mut file)?;
            if let Some((id, text)) = views::user_row(&entry) {
                messages.push((id.to_owned(), text));
            }
        }
        Ok(messages)
    }

    /// Eight hex characters, unique among this session's entries.
    fn new_entry_id(&self) -> String {
        loop {
            let id = Uuid::new_v4().simple().to_string()[..8].to_owned();
            if !self.by_id.contains_key(id.as_str()) {
                return id;
            }
        }
    }

    fn push(&mut self, entry: SessionEntry) -> Result<String> {
        let id = self.push_slot(entry)?;
        if let Some(reply) = self.slots.last().and_then(|slot| slot.head.assistant.as_deref()) {
            self.totals.add(reply);
        }
        Ok(id)
    }

    /// `push` without the usage total, for a joined run whose pending entries are counted by the
    /// tree they join.
    ///
    /// A queued write that failed is only seen here, one push late. The unwritten entries and
    /// this one are then queued again and waited for, so an error is returned only if the file
    /// still cannot be written. Even then they stay in the tree, with the writer's error
    /// standing, so the next push queues them again, in order. The one exception is this entry
    /// when `Kind::is_taken_back`: it leaves the tree and is never written.
    fn push_slot(&mut self, entry: SessionEntry) -> Result<String> {
        let Some(path) = self.file.as_deref().map(plain_path) else {
            return self.append_slot(entry);
        };
        let Some((landed, _)) = TranscriptWriter::global().peek_error(&path) else {
            return self.append_slot(entry);
        };
        // `None` when the file could not be cut back: every slot stays where it is, and the writer
        // skips the new line while the error stands.
        for earlier in self.roll_back_unwritten(&path, landed).into_iter().flatten() {
            self.append_slot(earlier)?;
        }
        // The rollback took the re-queued entries' usage out of the totals.
        self.recount();
        let id = self.append_slot(entry)?;
        self.flush_transcript();
        if let Some((_, msg)) = TranscriptWriter::global().peek_error(&path) {
            if self.slots.last().is_some_and(|slot| slot.head.kind.is_taken_back()) {
                self.take_back_last();
            }
            // `push` adds no usage for an `Err`, and an entry that stays is counted here.
            self.recount();
            return Err(anyhow!("{msg}"));
        }
        Ok(id)
    }

    /// Cuts the file back to `landed`, where it stands after a failed write, and drops every slot
    /// that is not on disk. Returns their entries, oldest first, or `None` when they cannot be
    /// queued again: the cut failed, which drops no slot, or an entry's body is no longer in memory.
    fn roll_back_unwritten(&mut self, path: &Path, landed: u64) -> Option<Vec<SessionEntry>> {
        // The writer skips writes queued behind the failed line while the error stays in the map.
        // Reset cuts the file back only to the landed end (never behind lines that already landed)
        // and clears the error in one command, so no queued write runs after the error is cleared.
        self.reset_writer(path, landed);
        // The writer has printed a failed cut and put its error back.
        if TranscriptWriter::global().peek_error(path).is_some() {
            return None;
        }
        self.file_end = landed;
        // A failed first write leaves no file; the next push must write the whole file again.
        if landed == 0 { self.flushed = false; }
        // Each popped slot names the slot it was pushed onto; the last assignment in pop
        // order is the earliest popped slot's parent, the leaf before the failed pushes.
        // `None` after the loop means nothing was popped; `Some(None)` a root was popped.
        let mut popped_parent: Option<Option<Arc<str>>> = None;
        let mut popped = Vec::new();
        while self.slots.last().is_some_and(|slot| {
            slot.span.is_some_and(|span| {
                span.offset >= landed || span.offset + span.len + 1 > landed
            })
        }) {
            if let Some(slot) = self.slots.pop() {
                popped_parent = Some(slot.head.parent_id.clone());
                self.by_id.remove(&slot.head.id);
                popped.push(slot.body.map(|body| *body));
            }
        }
        if let Some(parent) = popped_parent {
            self.leaf_id = parent.as_deref().map(str::to_owned);
        }
        self.after_pop();
        popped.into_iter().rev().collect()
    }

    /// Removes the newest entry, whose line the writer did not write, and puts the leaf back on
    /// its parent. The writer's error still stands at or before that line.
    fn take_back_last(&mut self) {
        let Some(slot) = self.slots.pop() else {
            return;
        };
        self.by_id.remove(&slot.head.id);
        self.leaf_id = slot.head.parent_id.as_deref().map(str::to_owned);
        if let Some(span) = slot.span {
            self.file_end = span.offset;
        }
        self.after_pop();
    }

    /// Brings what is derived from the slots back in line after some were popped.
    fn after_pop(&mut self) {
        self.unlanded.retain(|(id, _)| self.by_id.contains_key(id.as_str()));
        self.next_seq = self.slots.len() as u64;
        self.epoch = next_epoch();
        self.recount();
        self.reanchor_after_rewrite();
    }

    /// `push_slot` past the check for an earlier failed write.
    fn append_slot(&mut self, entry: SessionEntry) -> Result<String> {
        let id = entry.id().to_owned();
        let leaf = self.leaf_id.clone(); let file_end = self.file_end;
        let seq = self.next_seq;
        // `persist` may adopt a grown file tail before writing, so snapshot the leaf and totals: a
        // refused write rolls the imports and the pending slot back together. The spans of slots already
        // present change only in a first write, so they are copied only while the file is not flushed;
        // after that `persist` adopts entries past them and only the new slot is settled.
        let settled_spans: Option<Vec<Option<Span>>> = (!self.flushed).then(|| self.slots.iter().map(|slot| slot.span).collect());
        let usage = self.totals.clone(); let settled = self.slots.len();
        let slot = Slot::new(entry, None, &mut ModelPool::new());
        self.by_id.insert(Arc::clone(&slot.head.id), self.slots.len());
        self.slots.push(slot);
        self.leaf_id = Some(id.clone());
        self.next_seq = self.next_seq.saturating_add(1);
        let mut result = self.persist();
        if result.is_ok() && self.flushed && self.slots.last().is_some_and(|slot| slot.span.is_none()) {
            result = self.append_last_entry();
        }
        if result.is_ok() {
            // Always queue the sink behind the write just queued on the transcript writer: a
            // whole-file first write has not created the file yet when this returns.
            self.queue_entry_sink();
            // The queued sink command now holds every settled entry.
            self.drop_landed_bodies();
        }
        if let Err(error) = result {
            // A refused write (another process holds the lease) put nothing in the file, so the tree
            // goes back to what it was before. An entry left in memory would become the parent of
            // the next append, and the branch from that append would stop at an entry no file holds.
            for slot in self.slots.iter().skip(settled) { self.by_id.remove(&slot.head.id); }
            self.slots.truncate(settled);
            if let Some(spans) = settled_spans { for (slot, span) in self.slots.iter_mut().zip(spans) { slot.span = span; } }
            self.leaf_id = leaf; self.file_end = file_end; self.totals = usage; self.next_seq = seq;
            return Err(error);
        }
        Ok(id)
    }

    /// Records the spans a queued whole-file write gives every slot, keeping their bodies until
    /// `landed` is set.
    fn settle_queued(&mut self, spans: Vec<Span>, landed: &Arc<AtomicBool>) {
        for (slot, span) in self.slots.iter_mut().zip(spans) {
            slot.settle_span(span);
            self.unlanded.push((slot.head.id.to_string(), Arc::clone(landed)));
        }
    }

    /// Drops the bodies of the entries whose line the writer has written, and forgets the entries
    /// a rollback or rewrite removed.
    fn drop_landed_bodies(&mut self) {
        self.unlanded.retain(|(id, landed)| {
            let Some(&index) = self.by_id.get(id.as_str()) else {
                return false;
            };
            let written = landed.load(Ordering::Acquire);
            if written {
                self.slots[index].drop_body();
            }
            !written
        });
    }

    /// Drops the writer's cached handle for this session's file, so a later manager that replaces
    /// the file at the same path is not bypassed by an fd to the old inode. With nothing queued for
    /// the file it does not wait: the queue is FIFO, so the close runs before any later command.
    fn close_writer(&self) {
        let Some(path) = self.file.as_deref().map(plain_path) else {
            return;
        };
        // Read before the `Close` below is counted.
        let queued = TranscriptWriter::global().has_queued(&path);
        if let Err(error) = TranscriptWriter::global().enqueue(WriterCmd::Close(path.clone())) {
            eprintln!("frank: transcript writer: {error:#}");
        } else if queued {
            TranscriptWriter::global().sync();
        }
        // The session's unwritten marks end with it.
        TranscriptWriter::global()
            .unwritten
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&path);
        // A deferred write error from the last append is reported here so it is cleared from the
        // process-global map and the next manager for this path does not inherit it.
        if let Some((_start, msg)) = TranscriptWriter::global().take_error(&path) {
            eprintln!("frank: transcript writer: {msg}");
        }
    }

    /// Waits until every command queued before this call for this session's file has been
    /// processed; returns at once when none is, whatever is queued for other files.
    fn flush_transcript(&self) {
        // A reader's lines were flushed when it was taken.
        if matches!(self.access, Access::Reader(_)) {
            return;
        }
        let Some(path) = self.file.as_deref().map(plain_path) else {
            return;
        };
        flush_path(&path);
    }

    /// Tells the writer thread the file now ends at `start`, dropping any handle it cached for it,
    /// and waits so its end and error state match the rewritten file before any caller reads them.
    fn reset_writer(&self, path: &Path, start: u64) {
        if let Err(error) = TranscriptWriter::global().enqueue(WriterCmd::Reset {
            path: plain_path(path),
            start,
        }) {
            eprintln!("frank: transcript writer: {error:#}");
            return;
        }
        TranscriptWriter::global().sync();
    }

    /// Whether the session's file has been written. A fresh session keeps its entries in memory
    /// until its first conversation message, or until `persist_now` writes them.
    pub fn is_flushed(&self) -> bool {
        self.flushed
    }

    /// Writes a fresh session's file now, header and every buffered entry, even when no
    /// conversation entry is among them yet, so a record that must outlive the process (a queued
    /// steer) is on disk before its caller is told it was accepted. Later appends queue as usual.
    /// Does nothing when the file is already written.
    pub fn persist_now(&mut self) -> Result<()> {
        if self.flushed {
            return Ok(());
        }
        self.persist_with(true)
    }

    /// Prepares the entry just pushed for writing: takes the lease and adopts a grown tail, or on
    /// the first write writes the header and all buffered entries. Later appends are queued by
    /// `append_last_entry` so the transcript write happens on the background writer thread. Until
    /// the session holds a user or assistant message or a `bash_execution` run, entries stay in
    /// memory and no file is created.
    fn persist(&mut self) -> Result<()> {
        self.persist_with(false)
    }

    /// [`Self::persist`]; `force` writes the buffered entries even when none is a conversation entry.
    fn persist_with(&mut self, force: bool) -> Result<()> {
        self.check_lease_owner()?;
        let Some(path) = self.file.as_deref().map(plain_path) else {
            return Ok(());
        };
        if !force && !self.flushed && !self.slots.iter().any(|slot| slot.head.kind.is_conversation()) { return Ok(()); }
        if let Some(parent) = path.parent() {
            create_dir_all_private(parent)
                .with_context(|| format!("creating session directory {}", parent.display()))?;
        }
        if !self.flushed && self.id_claim {
            return self.persist_claimed();
        }
        // A manager that took its lease on load already holds it; flock refuses a second open here.
        let lease = match self.write.lease() {
            Some(_) => None,
            None => Some(Self::acquire_write_lease(&path)?),
        };
        // The first write leaves the lease with the session, as a loaded session holds it for its life.
        // It is stored before the write, so a failed write keeps the lease and later appends use its handle.
        if let Some(leased) = &lease { self.write.keep_if_free(leased); }
        if self.flushed {
            // Queued lines are already counted in `file_end` and land on the writer thread later,
            // so the file on disk lags it. Only a file grown past `file_end` (another writer) is
            // adopted; a lagging length never rewinds the next line's offset behind landed lines.
            // While a write is queued for this file, that lag could only hide a foreign growth
            // smaller than the queued bytes. A queued `Close` or sink carries no bytes, so it does
            // not hold the check back: a side writer's grown file is adopted at a current offset.
            if TranscriptWriter::global().has_queued_writes(&path) {
                return Ok(());
            }
            if std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0) > self.file_end {
                self.adopt_file_tail(&path)?;
            }
            return Ok(());
        }
        let (spans, landed) = self.write_whole_file(&path)?;
        self.flushed = true;
        self.file_end = spans.last().map(|s| s.offset + s.len + 1).unwrap_or(0);
        self.settle_queued(spans, &landed);
        Ok(())
    }

    /// Serializes the pending entry and queues its line for the background writer, settling its
    /// span at the end offset the writer will reach once every earlier line has landed. The body
    /// stays resident until the writer reports the line written (`drop_landed_bodies`).
    fn append_last_entry(&mut self) -> Result<()> {
        let Some(path) = self.file.as_deref().map(plain_path) else {
            return Ok(());
        };
        let Some(slot) = self.slots.last_mut() else {
            return Ok(());
        };
        let Some(entry) = slot.body.as_deref() else {
            bail!("session entry {} has no body to write", slot.head.id);
        };
        let line = json_entry_line(entry, self.next_seq)?;
        let key = entry_key(entry);
        let start = self.file_end;
        let span = span_of(start, &line);
        let end = start + line.len() as u64;
        let landed = Arc::new(AtomicBool::new(false));
        TranscriptWriter::global().enqueue(WriterCmd::Write { path, start, line: line.into_bytes(), key, landed: Arc::clone(&landed) })?;
        self.file_end = end; slot.settle_span(span);
        self.unlanded.push((slot.head.id.to_string(), landed));
        Ok(())
    }

    /// Adopts entries a temp writer appended past this manager's settled slots, in file order, without moving the leaf: a pending slot keeps its selected parent (re-parenting onto the disk tip would switch branches), and with no pending slot the leaf stays the selected entry, never the last file row.
    pub(super) fn adopt_file_tail(&mut self, path: &Path) -> Result<()> { self.flush_transcript(); let tail = self.slots.iter().rev().find_map(|slot| Some((slot.span?, &*slot.head.id))).map(|(span, id)| load_tail(path, span, id)).transpose()?.flatten(); let loaded = match tail { Some(tail) => tail, None => load_file(path, true)?.1 }; let pending = self.slots.last().is_some_and(|slot| slot.span.is_none()).then(|| self.slots.pop()).flatten(); let selected = pending.as_ref().map(|slot| slot.head.parent_id.as_deref().map(str::to_owned)).unwrap_or_else(|| self.leaf_id.clone()); let settled = self.slots.len(); let mut leaf = if pending.is_some() { selected.clone() } else { self.leaf_id.clone() }; let fresh: Vec<_> = loaded.into_iter().filter(|slot| !self.by_id.contains_key(&*slot.head.id)).collect(); let tail_end = fresh.last().and_then(|slot| slot.span.as_ref().map(|s| s.offset + s.len + 1)); self.next_seq = (settled + fresh.len() + usize::from(pending.is_some())) as u64; for slot in fresh { self.by_id.insert(Arc::clone(&slot.head.id), self.slots.len()); self.slots.push(slot); } let end = tail_end.unwrap_or(self.file_end).max(std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)); if tail_end.is_some() || end > self.file_end { self.file_end = end; self.reset_writer(path, end); } if let Some(mut pending_slot) = pending { pending_slot.head.parent_id = selected.as_deref().map(Arc::from); let pid = pending_slot.head.id.to_string(); self.by_id.insert(Arc::clone(&pending_slot.head.id), self.slots.len()); self.slots.push(pending_slot); leaf = Some(pid); } self.leaf_id = leaf; *self.views.borrow_mut() = Default::default(); Ok(()) }
    /// Adopts the file tail past this manager's settled end, when grown; a no-op otherwise. The leaf never moves.
    pub(super) fn adopt_file_tail_if_grown(&mut self) -> Result<()> { let Some(path) = self.file.clone() else { return Ok(()); }; self.flush_transcript(); if std::fs::metadata(&plain_path(&path)).map(|m| m.len()).unwrap_or(0) <= self.file_end { return Ok(()); } self.adopt_file_tail(&plain_path(&path)) }

    /// Writes the whole session file at `path`: the header and every entry in order. Returns the
    /// span each entry's line takes in it, and the flag set once the file is written. The write itself is queued on the transcript writer
    /// thread so per-file order is the FIFO queue's; a failure is reported through the writer's
    /// error map, taken by `push_slot` / `persist_claimed`.
    fn write_whole_file(&self, path: &Path) -> Result<(Vec<Span>, Arc<AtomicBool>)> {
        // Belt for `load`: an unleased manager minted while no transcript existed and dropped its
        // transient lease, so the sweep may have renamed a plain transcript to .zst since; writing
        // beside it would leave two descriptor ids — refuse, and the caller reopens under the
        // on-disk id. Both persist paths hold lease/id lock here, so a .zst seen here is stable.
        if path.exists() || resolve_transcript(path).is_some() {
            bail!("refusing to replace session file {}", path.display());
        }
        let bodies = self.entries()?;
        let (content, spans) = render_file(&self.header, bodies.iter().map(|body| &**body))?;
        let keys = bodies.iter().filter_map(|body| entry_key(body)).collect();
        // Rename a synced temp over the path: `create_new` would leave a partial file on failure,
        // and the next append would fail with AlreadyExists while flushed is false.
        let landed = Arc::new(AtomicBool::new(false));
        TranscriptWriter::global().enqueue(WriterCmd::WriteWhole {
            path: path.to_path_buf(),
            content: content.into_bytes(),
            keys,
            landed: Arc::clone(&landed),
        })?;
        Ok((spans, landed))
    }

    /// The first write of a session that claims its id. Under the id lock, which holds for this
    /// whole call, it appends its entries to the file another run of the same id already wrote, or
    /// else writes its own file. Entries are settled as in `persist`. The wait for that file's write
    /// lease is bounded by `session.claimLeaseWaitSecs`, past which the call fails: the caller
    /// thread is the daemon loop, and the holder keeps its lease for life.
    fn persist_claimed(&mut self) -> Result<()> {
        let Some(own) = self.file.clone() else { return Ok(()); };
        let dir = own.parent().context("session file has no directory")?;
        let mut delay = 25_u64;
        let started = Instant::now();
        let wait = Duration::from_secs(frank_settings::session::claim_lease_wait_secs());
        // Poll under the id lock: a live write lease on the existing file must not gate the id lock, or two first writes of one id deadlock. Drop the lock while waiting, then re-scan.
        let (existing, lease, _id_lock) = loop {
            let id_lock = acquire_id_lock(dir, &self.header.id)?;
            let existing = session_files_for(dir, &self.header.id).find(|(_, header)| header.id == self.header.id).map(|(path, _)| path);
            let Some(existing) = existing else {
                let lease = match self.write.lease() { Some(_) => None, None => Some(Self::acquire_write_lease(&own)?) };
                // The first write leaves the lease with the session, as a loaded session holds it for its life.
                // It is stored before the write, so a failed write keeps the lease and later appends use its handle.
                if let Some(leased) = &lease { self.write.keep_if_free(leased); }
                let (spans, landed) = self.write_whole_file(&own)?;
                // The id lock's guarantee is that the file exists on disk when the lock drops, so
                // wait for the queued whole write and surface a failure to the caller for rollback.
                self.flush_transcript();
                if let Some((_start, msg)) = TranscriptWriter::global().take_error(&plain_path(&own)) { return Err(anyhow!("{msg}")); }
                self.flushed = true; self.file_end = spans.last().map(|s| s.offset + s.len + 1).unwrap_or(0); self.settle_queued(spans, &landed);
                return Ok(());
            };
            let existing = plain_path(&existing);
            match Self::acquire_write_lease_try(&existing)? {
                Some(lease) => break (existing, lease, id_lock),
                None => {
                    drop(id_lock);
                    if started.elapsed() >= wait { bail!("session is already being written: {}", existing.display()); }
                    std::thread::sleep(Duration::from_millis(delay));
                    delay = (delay * 2).min(250);
                }
            }
        };
        // Adopt the file's tree under the lease, then push this run's pending entries onto it. The joined tree is selected as this manager's owner here, so it is installed.
        // joined tree then holds every entry the file holds, so a rewind or a fork sees the whole chain. A compressed transcript is rehydrated under the lease before the load appends to it.
        let mut joined = Self::load_inner(&existing, Some(lease), WriteAccess::if_free)?;
        joined.install();
        let start = fs::metadata(&existing).with_context(|| format!("reading session file {}", existing.display()))?.len();
        let pending: Vec<&Slot> = self.slots.iter().filter(|slot| slot.span.is_none()).collect();
        let bodies = pending.iter().map(|slot| slot.body.as_deref().cloned().with_context(|| format!("session entry {} has no body to write", slot.head.id))).collect::<Result<Vec<SessionEntry>>>()?;
        // The outer `push` adds the last entry's usage once `persist` returns, so the pending usage before it is added here and the last one is left to that push.
        let before_last = pending.len().saturating_sub(1);
        for slot in &pending[..before_last] { if let Some(reply) = slot.head.assistant.as_deref() { joined.totals.add(reply); } }
        let written = bodies.into_iter().enumerate().try_for_each(|(index, mut entry)| { if index == 0 { entry.set_parent_id(joined.leaf_id().map(str::to_owned)); } joined.push_slot(entry).map(|_| ()) });
        // A failed append reports only through the writer's error map, not the queue: take it
        // after the flush so it becomes a batch failure instead of staying for the next manager.
        let written = written.and_then(|()| {
            joined.flush_transcript();
            match TranscriptWriter::global().take_error(&existing) {
                Some((_start, msg)) => Err(anyhow!("{msg}")),
                None => Ok(()),
            }
        });
        if let Err(error) = written {
            // Best effort: a failed batch leaves the file as it was, so a retry writes each entry once.
            joined.flush_transcript();
            if let Ok(file) = OpenOptions::new().write(true).open(&existing) { let _ = file.set_len(start); }
            return Err(error);
        }
        // The joined session holds the destination's lease; this session's lease on its own file goes.
        self.release_lease();
        joined.call_sink = self.call_sink.take();
        joined.entry_sink = self.entry_sink.take();
        joined.last_hooked_end = self.last_hooked_end;
        *self = joined;
        self.fire_entry_sink();
        Ok(())
    }
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        // Closing the writer would take the owner's deferred write error.
        if matches!(self.access, Access::Reader(_)) {
            return;
        }
        self.flush_transcript();
        self.close_writer();
    }
}

/// How a session file's `asks` lines open: `json_entry_line` writes an entry's `type` first.
const ASKS_LINE: &[u8] = b"{\"type\":\"asks\"";

/// The newest state of every ask the session file at `file` records, closed ones and the plan ask
/// included, oldest first. Unlike [`SessionManager::asks`] it opens no session: it reads the lines of the
/// file, those of a branch the chat left too, and parses only the `asks` ones, so a chat of any size is
/// read without building its tree. A line that does not parse, such as the last one while the chat
/// writes it, is skipped, as an open skips it.
pub fn recorded_asks(file: &Path) -> Result<Vec<AskRecord>> {
    use std::io::BufRead;

    let mut reader = transcript_lines(file)?;
    let mut newest = std::collections::BTreeMap::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .with_context(|| format!("read {}", file.display()))?;
        if read == 0 {
            break;
        }
        if line.starts_with(ASKS_LINE)
            && let Ok(entry) = serde_json::from_slice::<AskEntry>(&line)
        {
            newest.insert(entry.ask.id.clone(), entry.ask);
        }
    }
    let mut asks: Vec<AskRecord> = newest.into_values().collect();
    asks.sort_by_key(|ask| ask.created_ms);
    Ok(asks)
}

/// The transcript at `file` as a stream of its lines, so no transcript is held whole: the plain file when it
/// opens, else its `.jsonl.zst` form, which the sweep writes in its place, decoded by the zstd decoder
/// `read_transcript` uses. When neither form is on disk the error is the moved session's, else the missing file's.
fn transcript_lines(file: &Path) -> Result<Box<dyn std::io::BufRead>> {
    use std::io::BufReader;

    let Some(path) = resolve_transcript(file) else {
        refuse_moved(file)?;
        File::open(file).with_context(|| format!("read {}", file.display()))?;
        bail!("no transcript at {}", file.display());
    };
    let plain = File::open(&path).with_context(|| format!("read {}", path.display()))?;
    if path.extension().is_some_and(|ext| ext == "zst") {
        let decoder = zstd::stream::read::Decoder::new(plain)
            .with_context(|| format!("decompress {}", path.display()))?;
        Ok(Box::new(BufReader::new(decoder)))
    } else {
        Ok(Box::new(BufReader::new(plain)))
    }
}

/// Renames the session file at `path` to `name`: appends the name as a session-info entry at the
/// tip, under the write lease, and returns the name recorded. The file must exist, so the load
/// cannot create a session from a bare name.
pub fn rename_session_file(path: &Path, name: &str) -> Result<String> {
    if !path
        .file_name()
        .and_then(|file| file.to_str())
        .is_some_and(is_session_file_name)
    {
        bail!("not a session file name: {}", path.display());
    }
    if resolve_transcript(path).is_none() {
        bail!("session file is gone: {}", path.display());
    }
    let lease = SessionManager::acquire_write_lease(&plain_path(path))?;
    let mut manager = SessionManager::load_inner(&plain_path(path), Some(lease), WriteAccess::Side)?;
    manager.append_session_info(name)
}

/// Deletes the session file at `path` with its sidecars, under the write lease, and returns the
/// removed paths. A file another writer holds is refused, not waited on.
pub fn delete_session_file(path: &Path) -> Result<Vec<PathBuf>> { if lease_is_live(path) { bail!("session is being written: {}", path.display()); }
    if !path
        .file_name()
        .and_then(|file| file.to_str())
        .is_some_and(is_session_file_name)
    {
        bail!("not a session file name: {}", path.display());
    }
    if resolve_transcript(path).is_none() {
        bail!("session file is gone: {}", path.display());
    }
    let _lease = SessionManager::acquire_write_lease(path)?;
    delete_session_files(&plain_path(path))
}

/// Hands one journaled call to the sink. A failed index is a warning: the call is already on disk.
fn index_call(sink: &CallSink, header: &SessionHeader, entry: &CallEntry) {
    if let Err(error) = sink(&header.id, header.lane.as_deref(), header.role(), entry) {
        eprintln!("frank: warning: could not index call: {error:#}");
    }
}

fn json_entry_line(entry: &SessionEntry, seq: u64) -> Result<String> {
    let mut value = serde_json::to_value(entry)?;
    let object = value
        .as_object_mut()
        .context("session entry serialized as a non-object")?;
    object.insert("seq".to_owned(), Value::from(seq));
    json_line(&value)
}

fn json_line(value: &impl Serialize) -> Result<String> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    Ok(line)
}

/// What [`migrate_legacy_sessions`] did: the journals it renamed, and the groups it left in place
/// because their target name already existed or their header did not read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MigrationReport {
    pub migrated: Vec<PathBuf>,
    pub skipped: usize,
}

/// Names a session from its header and whether its branch holds a conversation: `Empty` when it
/// does not, `Fork` when the header names a parent session, else `Root`.
pub fn classify(header: &SessionHeader, has_conversation: bool) -> SessionKind {
    if !has_conversation {
        SessionKind::Empty
    } else if header.parent_session.is_some() {
        SessionKind::Fork
    } else {
        SessionKind::Root
    }
}

/// Renames each legacy journal in `sessions_root` to the canonical `<timestamp>_<id>.jsonl` name
/// [`session_file_path`] writes, in the same directory, keeping the header's timestamp and id. A
/// journal whose first line is not a version-3 session header, or whose canonical name is taken,
/// counts in `skipped` and is left alone, as is a journal already at its canonical name. Every
/// `<old stem>.*` sidecar moves with it, so the session keeps its title and todo list.
pub fn migrate_legacy_sessions(sessions_root: &Path) -> Result<MigrationReport> {
    let mut report = MigrationReport::default();
    let mut siblings = dir_files(sessions_root)?;
    siblings.sort();
    let mut renamed = false;
    for journal in siblings
        .iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
    {
        let Some(header) =
            read_header(journal).filter(|header| header.version == Some(CURRENT_SESSION_VERSION))
        else {
            report.skipped += 1;
            continue;
        };
        let canonical = session_file_path(sessions_root, &header);
        if canonical.file_name() == journal.file_name() {
            continue;
        }
        let (Some(from_stem), Some(to_stem)) = (
            journal.file_stem().and_then(|stem| stem.to_str()),
            canonical.file_stem().and_then(|stem| stem.to_str()),
        ) else {
            report.skipped += 1;
            continue;
        };
        let group: Vec<(PathBuf, PathBuf)> = session_group(&siblings, from_stem)
            .into_iter()
            .map(|(path, suffix)| {
                let target = canonical.with_file_name(format!("{to_stem}{suffix}"));
                (path, target)
            })
            .collect();
        if group.iter().any(|(_, target)| target.exists()) {
            report.skipped += 1;
            continue;
        }
        // The journal's lease covers its renames, so no manager holding the session (a lane's session
        // holds its lease for life) has the file moved under it. A journal another holder has is skipped
        // and counted, not waited on: the migration runs on the first open of its directory.
        let Ok(_lease) = SessionManager::acquire_write_lease(journal) else {
            report.skipped += 1;
            continue;
        };
        for (from, to) in &group {
            fs::rename(from, to)
                .with_context(|| format!("renaming {} to {}", from.display(), to.display()))?;
        }
        renamed = true;
        report.migrated.push(canonical);
    }
    if renamed {
        File::open(sessions_root)
            .and_then(|dir| dir.sync_all())
            .with_context(|| format!("syncing {}", sessions_root.display()))?;
    }
    Ok(report)
}

/// The files directly in `dir`, unsorted. A missing directory holds none.
fn dir_files(dir: &Path) -> Result<Vec<PathBuf>> {
    match fs::read_dir(dir) {
        Ok(entries) => Ok(entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", dir.display())),
    }
}

/// The files in `files` that belong to the session whose file stem is `stem`: the journal itself
/// and every sidecar named `<stem>.<ext>`, such as the `<stem>.todo.json` todo list. Each comes
/// back with the text after the stem, so a rename keeps the sidecar's own extension.
fn session_group(files: &[PathBuf], stem: &str) -> Vec<(PathBuf, String)> {
    files
        .iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?;
            let suffix = name.strip_prefix(stem)?;
            let belongs = suffix.is_empty() || suffix.starts_with('.');
            belongs.then(|| (path.clone(), suffix.to_owned()))
        })
        .collect()
}

/// Deletes the session file at `path`, every sidecar beside it, such as its title and todo list,
/// and the directory of child transcripts named like the file without its `.jsonl`. Returns the
/// removed paths in name order, the directory last. A missing path removes nothing.
pub fn delete_session_files(path: &Path) -> Result<Vec<PathBuf>> {
    let (Some(dir), Some(stem)) = (
        path.parent(),
        path.file_stem().and_then(|stem| stem.to_str()),
    ) else {
        return Ok(Vec::new());
    };
    let mut doomed: Vec<PathBuf> = session_group(&dir_files(dir)?, stem)
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    doomed.sort();
    for file in &doomed {
        fs::remove_file(file).with_context(|| format!("deleting {}", file.display()))?;
    }
    let children = dir.join(stem);
    if children.is_dir() {
        fs::remove_dir_all(&children).with_context(|| format!("deleting {}", children.display()))?;
        doomed.push(children);
    }
    Ok(doomed)
}

/// The text of a user message: its text blocks joined with nothing between them, as pi's
/// `contentText(content, "")` does in `navigateTree` (agent-session.ts:4120) and
/// `getUserMessagesForForking` (:4194). The `/fork` picker, the `/resume` row and the `/tree`
/// editor all read it, so one message cannot show two texts.
pub fn user_message_text(content: &UserMessageContent) -> String {
    match content {
        UserMessageContent::Text(text) => text.clone(),
        UserMessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                UserContent::Text(text) => Some(text.text.as_str()),
                UserContent::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join(""),
    }
}

fn new_header() -> SessionHeader {
    new_header_with_id(Uuid::now_v7().to_string())
}

fn new_header_with_id(id: String) -> SessionHeader {
    SessionHeader {
        kind: "session".to_owned(),
        version: Some(CURRENT_SESSION_VERSION),
        id,
        timestamp: now_iso8601(),
        parent_session: None,
        inherited_event_count: None,
        rewind_doubt_line: None,
        child_composition: None,
        lane: None,
        queued_at_ms: None,
        origin: None,
        trigger: None,
    }
}

/// Collapses every run of `\r` or `\n` into one space and trims the ends. pi `appendSessionInfo`
/// replaces `/[\r\n]+/g` with a space.
fn flatten_breaks(text: &str) -> String {
    text.split(['\r', '\n'])
        .filter(|piece| !piece.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
}


mod parse; mod sink; mod paths; mod legacy_migrate; mod replies;
mod prewalk;
mod profile;
mod write_limit; pub use write_limit::WRITE_LIMIT;
mod window;
mod lease;
use lease::{WriteAccess, acquire_id_lock};
pub(super) use lease::{WriteLease, WriteLeaseInner};
mod prunes;
pub use prunes::{PrunedResult, ReducedReply, apply_tool_result_prunes};
mod reader;
use reader::{Access, next_epoch};
pub use reader::{Revision, SessionReader};
mod branch_tail;
mod append;
mod redact;
mod render;
mod tombstone;
mod views;
pub use views::TranscriptView;

use append::{AppendHandle, open_append};
use render::render_file;
pub use redact::{Redacted, redact_message_text};
pub use tombstone::Tombstone;
use parse::{load_file, load_tail, parse_file};
pub use paths::{millis_from_iso8601,
    default_session_dir, is_session_file_name, linked_session_dirs, project_session_dirs,
    read_landed_base,
    sanitize_session_name, sanitize_session_title, session_dirs, write_landed_base,
};
pub use paths::jsonl_files;
pub use paths::transcript_paths;
pub(crate) use parse::{read_appended, read_listed};
pub(crate) use paths::{NO_MESSAGES, info_from_entries, session_timestamp_name};
pub use paths::read_header;
use paths::{session_file_path, session_files, session_files_for, session_info};
pub use legacy_migrate::is_foreign_preamble;
pub use legacy_migrate::parse_entry_line;
use legacy_migrate::{ParsedFile, migrate_pi_session_lines};
pub use window::session_body_bytes_read;
use window::{
    apply_brief_amend, context_window, json_len, message_json_len, older_span_bytes,
    reword_withheld_result, without_orphaned_tool_results,
};
pub(super) use window::{bash_context_message, context_entries, context_messages};
