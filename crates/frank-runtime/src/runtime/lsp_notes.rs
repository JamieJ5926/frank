//! The turn-end language-server check: the errors a language server reports in the files an
//! interactive chat turn changed. A server whose row sets `startOnEdit` is started in the background
//! by the first edit of one of its files; what it has not answered by the end of a turn comes at the
//! end of the next one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use frank_agent::hooks::{
    AfterVerdict, CallHooks, HookVerdict, Hooks, StopHooks, StopVerdict, StopView,
};
use frank_lsp::lsp::{FileErrors, LspService, Problem};
use frank_lsp::tool::StopOnDrop;
use frank_settings::lsp::LspSettings;
use frank_tool_trait::types::{AgentToolResult, BoxFuture};
use frank_tools::snapshot::SnapshotStore;
use frank_types::{
    AssistantContent, CustomMessage, JsonObject, Message, StopReason, ToolCall, UserMessageContent,
    now_ms,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::setup::Setup;

/// The `custom_type` of the message; one in the prompt's cycle means it was already sent.
const LSP_ERRORS_TYPE: &str = "lsp-errors";

/// Empty for a lane or print run, when `lsp.turnEndNotes` or `lsp.turnEndWaitMs` is 0, and with no
/// language server configured.
pub(super) fn hooks(setup: &Setup, interactive: bool) -> Hooks {
    let lsp = setup.loaded.settings.get::<LspSettings>();
    if !interactive
        || lsp.turn_end_notes == 0
        || lsp.turn_end_wait_ms == 0
        || lsp.servers.is_empty()
    {
        return Hooks::default();
    }
    let loaded = frank_loader::brief::shipped_text(&setup.agent_dir, setup.seed(), "lsp_notes.md")
        .map_err(anyhow::Error::from)
        .and_then(|text| Ok((text, LspService::new(&setup.cwd, lsp)?)));
    let (text, service) = match loaded {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!(
                "frank: warning: the language-server errors could not be set up, so the turn-end language-server check is off: {error}"
            );
            return Hooks::default();
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let notes = Arc::new(LspNotes {
        text,
        background: Arc::new(Background {
            service,
            ready_wait: Duration::from_millis(lsp.ready_wait_ms),
            stop: Arc::clone(&stop),
            asks: AtomicU64::new(0),
            owed: Mutex::default(),
            answered: Condvar::new(),
        }),
        cwd: setup.cwd.clone(),
        max: lsp.turn_end_notes,
        wait: Duration::from_millis(lsp.turn_end_wait_ms),
        _stop_on_drop: StopOnDrop(stop),
    });
    let call: Arc<[Arc<dyn CallHooks>]> = if lsp.servers.values().any(|row| row.start_on_edit) {
        Arc::from([Arc::clone(&notes) as Arc<dyn CallHooks>])
    } else {
        Arc::default()
    };
    Hooks {
        call,
        stop: Arc::from([notes as Arc<dyn StopHooks>]),
        ..Hooks::default()
    }
}

/// Whether the running turn answers a print client's prompt: such a client can prompt a chat whose
/// hooks were built for an interactive run.
fn print_prompt() -> bool {
    super::PRINT_PROMPT
        .try_with(|print| *print)
        .unwrap_or(false)
}

/// Sends the new errors in the files the prompt's cycle changed, at most once per prompt.
struct LspNotes {
    text: String,
    background: Arc<Background>,
    cwd: PathBuf,
    max: usize,
    wait: Duration,
    /// Ends the background work when the chat drops these hooks.
    _stop_on_drop: StopOnDrop,
}

/// A changed file, with the tag of its text before the change when that is known.
type Changed = (PathBuf, Option<String>);

/// A changed file whose errors the model has not been told, until a turn end tells them.
struct Owed {
    file: Changed,
    /// The ask that answers it; an earlier one answered for an earlier text.
    ask: u64,
    /// None while the server works on it.
    answer: Option<FileErrors>,
}

/// The work on `startOnEdit` servers that no tool result and no turn end waits out. Each piece runs on
/// a thread of its own, so a slow server cannot hold up the runtime's shutdown.
struct Background {
    service: LspService,
    ready_wait: Duration,
    stop: Arc<AtomicBool>,
    asks: AtomicU64,
    owed: Mutex<Vec<Owed>>,
    /// Signalled when an ask for one file ends.
    answered: Condvar,
}

impl Background {
    fn owed(&self) -> MutexGuard<'_, Vec<Owed>> {
        self.owed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts the servers of `files` that an edit starts, and sends them the edited text.
    fn start(self: &Arc<Self>, files: Vec<PathBuf>) {
        let this = Arc::clone(self);
        thread::spawn(move || {
            for path in files {
                this.service
                    .start_for_edit(&path.to_string_lossy(), &this.stop);
            }
        });
    }

    /// Asks for the errors of `files`, starting a server that is not running, for `collect` to take.
    fn ask(self: &Arc<Self>, files: Vec<Changed>) {
        if files.is_empty() {
            return;
        }
        let ask = self.asks.fetch_add(1, Ordering::Relaxed);
        {
            let mut owed = self.owed();
            for file in &files {
                // An owed file keeps its first tag: what came after that text was never told.
                match owed.iter_mut().find(|owed| owed.file.0 == file.0) {
                    Some(owed) => {
                        owed.ask = ask;
                        owed.answer = None;
                    }
                    None => owed.push(Owed {
                        file: file.clone(),
                        ask,
                        answer: None,
                    }),
                }
            }
        }
        let this = Arc::clone(self);
        thread::spawn(move || {
            let open = |file: &str| {
                this.service.start_for_edit(file, &this.stop);
                Instant::now() + this.ready_wait
            };
            let tell = |path: &Path, answer: Option<FileErrors>| {
                let answer = answer.filter(|answer| !answer.errors.is_empty());
                let mut owed = this.owed();
                if let Some(at) = owed
                    .iter()
                    .position(|owed| owed.file.0 == path && owed.ask == ask)
                {
                    if answer.is_some() {
                        owed[at].answer = answer;
                    } else {
                        owed.remove(at);
                    }
                }
                drop(owed);
                this.answered.notify_all();
                true
            };
            let paths = files.iter().map(|(path, _)| path.as_path());
            this.service.running_errors(paths, &this.stop, open, tell);
        });
    }

    /// Takes the answers that are in by `until`. A file without one stays owed, and one whose text
    /// has changed since is asked about again, both for the end of a later turn.
    fn collect(self: &Arc<Self>, until: Instant, stop: &AtomicBool) -> Vec<Owed> {
        let mut owed = self.owed();
        while owed.iter().any(|owed| owed.answer.is_none()) && !stop.load(Ordering::Relaxed) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            owed = self
                .answered
                .wait_timeout(owed, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        // A cancelled turn end tells the model nothing, so everything stays owed.
        if stop.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let (ready, waiting): (Vec<Owed>, Vec<Owed>) = std::mem::take(&mut *owed)
            .into_iter()
            .partition(|owed| owed.answer.is_some());
        *owed = waiting;
        drop(owed);
        let (current, stale): (Vec<Owed>, Vec<Owed>) = ready.into_iter().partition(|owed| {
            let text = std::fs::read_to_string(&owed.file.0).ok();
            owed.answer.as_ref().map(|answer| &answer.text) == text.as_ref()
        });
        self.ask(stale.into_iter().map(|owed| owed.file).collect());
        current
    }
}

/// The files an `edit` or `write` call names.
fn edited_paths(name: &str, arguments: &JsonObject, cwd: &Path) -> Vec<PathBuf> {
    if name != "edit" && name != "write" {
        return Vec::new();
    }
    frank_archive::claim_check::written_paths(name, arguments)
        .iter()
        .filter_map(|path| frank_fs::path_utils::resolve_to_cwd(path, cwd).ok())
        .collect()
}

/// The files the successful `edit` and `write` calls in `messages` changed, in first-change order,
/// each with the tag of its text before that first change when an `edit` result carries it.
fn changed_files(messages: &[Message], cwd: &Path) -> Vec<Changed> {
    let mut calls = HashMap::new();
    let mut files: Vec<Changed> = Vec::new();
    for message in messages {
        match message {
            Message::Assistant(reply) => {
                for content in &reply.content {
                    if let AssistantContent::ToolCall(call) = content {
                        calls.insert(call.id.as_str(), call);
                    }
                }
            }
            Message::ToolResult(result) if !result.is_error => {
                let Some(call) = calls.get(result.tool_call_id.as_str()) else {
                    continue;
                };
                for path in edited_paths(&call.name, &call.arguments, cwd) {
                    if files.iter().any(|(seen, _)| *seen == path) {
                        continue;
                    }
                    let tag = result
                        .details
                        .as_ref()
                        .filter(|_| call.name == "edit")
                        .and_then(|details| details.get("snapshot"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    files.push((path, tag));
                }
            }
            _ => {}
        }
    }
    files
}

/// `errors` less the `old` ones, each old error cancelling one: first by line and message, then by
/// message alone, because an edit shifts lines.
fn subtract(mut errors: Vec<Problem>, old: &[Problem]) -> Vec<Problem> {
    let mut old: Vec<&Problem> = old.iter().collect();
    errors.retain(|error| {
        !take(&mut old, |old| {
            old.line == error.line && old.message == error.message
        })
    });
    errors.retain(|error| !take(&mut old, |old| old.message == error.message));
    errors
}

fn take(old: &mut Vec<&Problem>, same: impl Fn(&Problem) -> bool) -> bool {
    old.iter()
        .position(|problem| same(problem))
        .map(|at| old.swap_remove(at))
        .is_some()
}

/// Adds one line per new error in `file`, until `lines` holds `max`.
fn push_lines(lines: &mut Vec<String>, file: FileErrors, tag: Option<&str>, max: usize) {
    // Without the server's answer for the pre-edit text, what was there before is not known.
    let errors = match (&file.before, tag) {
        (Some((text, old)), Some(tag)) if tag == SnapshotStore::tag_of(text) => {
            subtract(file.errors, old)
        }
        _ => file.errors,
    };
    lines.extend(errors.iter().take(max - lines.len()).map(|error| {
        let message = error
            .message
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        format!("- {}:{}:{}: {message}", file.path, error.line, error.column)
    }));
}

/// The lines for the errors in `files` and in the files still owed from earlier turns, at most `max`,
/// waiting no later than `until` for them all.
fn error_lines(
    background: &Arc<Background>,
    files: Vec<Changed>,
    max: usize,
    until: Instant,
    stop: &AtomicBool,
) -> Vec<String> {
    let (started, others): (Vec<Changed>, Vec<Changed>) = files
        .into_iter()
        .partition(|(path, _)| background.service.starts_on_edit(&path.to_string_lossy()));
    background.ask(started);
    let mut lines = Vec::new();
    let tell = |path: &Path, answer: Option<FileErrors>| {
        if let Some(file) = answer {
            let changed = others.iter().find(|(other, _)| other == path);
            let tag = changed.and_then(|(_, tag)| tag.as_deref());
            push_lines(&mut lines, file, tag, max);
        }
        lines.len() < max
    };
    let paths = others.iter().map(|(path, _)| path.as_path());
    background
        .service
        .running_errors(paths, stop, |_| until, tell);
    for owed in background.collect(until, stop) {
        if let Some(file) = owed.answer {
            push_lines(&mut lines, file, owed.file.1.as_deref(), max);
        }
    }
    lines
}

impl CallHooks for LspNotes {
    fn before<'a>(
        &'a self,
        _call: &'a ToolCall,
        _parent: Option<&'a str>,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, HookVerdict> {
        Box::pin(async { HookVerdict::Pass })
    }

    /// Starts the server of an edited file, so it is ready sooner; the result does not wait for it.
    fn after<'a>(
        &'a self,
        call: &'a ToolCall,
        parent: Option<&'a str>,
        result: &'a AgentToolResult,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, AfterVerdict> {
        Box::pin(async move {
            // The turn end checks the model's own calls, so a nested one starts nothing.
            if parent.is_none() && !result.is_error && !print_prompt() {
                let files = edited_paths(&call.name, &call.arguments, &self.cwd);
                if !files.is_empty() {
                    self.background.start(files);
                }
            }
            AfterVerdict::Pass
        })
    }
}

impl StopHooks for LspNotes {
    fn turn_stopping<'a>(
        &'a self,
        end: &'a StopView<'a>,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, StopVerdict> {
        Box::pin(async move {
            if end.reason != StopReason::Stop || print_prompt() {
                return StopVerdict::Stop;
            }
            let messages = &end.messages[end.prompt_start..];
            if messages.iter().any(|message| {
                matches!(message, Message::Custom(custom) if custom.custom_type == LSP_ERRORS_TYPE)
            }) {
                return StopVerdict::Stop;
            }
            let files = changed_files(messages, &self.cwd);
            if files.is_empty() && self.background.owed().is_empty() {
                return StopVerdict::Stop;
            }
            let until = Instant::now() + self.wait;
            let stop = Arc::new(AtomicBool::new(false));
            // Esc drops this future, which stops the worker.
            let _stop_on_drop = StopOnDrop(Arc::clone(&stop));
            let background = Arc::clone(&self.background);
            let max = self.max;
            let worker = tokio::task::spawn_blocking(move || {
                error_lines(&background, files, max, until, &stop)
            });
            let lines = match worker.await {
                Ok(lines) if !lines.is_empty() => lines,
                _ => return StopVerdict::Stop,
            };
            let text = self.text.trim().replace("{errors}", &lines.join("\n"));
            StopVerdict::Continue(vec![Message::Custom(CustomMessage {
                custom_type: LSP_ERRORS_TYPE.to_owned(),
                content: UserMessageContent::Text(text),
                display: true,
                details: Some(serde_json::json!({"origin": "frank-harness", "customType": LSP_ERRORS_TYPE})),
                timestamp: now_ms(),
            })])
        })
    }
}
