//! The second look at a finished job. When a root chat's run ends and changed something, a second
//! agent tries the result before the person hears "done". The check runs in `Chat::run_messages`
//! after the advisor, and the chat's own turns send the failed work back.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use frank_settings::hooks::HooksSettings;
use frank_tools_lanes::tools::task::{
    RESULT_CHECK_TYPE, RESULT_CHECK_VERDICT_TYPE, ResultCheck, Subagents,
};
use frank_types::{
    AgentEvent, AssistantContent, CustomMessage, Message, StopReason, ToolCall, UserMessageContent,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::prompt::{PromptTexts, Text};

/// What the chat has changed since the job last started, and how many times failed work went back.
/// Reset when the job ends, or when a run ends in a way that is not a finished job.
#[derive(Default)]
pub(crate) struct ResultJob {
    /// The job wrote something: a `write`, `edit` or `ast_rewrite` call, a shell or eval command that
    /// touched a file, or a `task` child whose seat may write.
    pub(super) changed: bool,
    /// A call that may write has started in this job, so the reply from here on is held until the check settles
    /// (`forward_reply`). A plain question whose turn starts no such call never sets it.
    pub(super) writing: bool,
    /// A `task` child whose seat may write started, so a helper may have changed files.
    pub(super) helped: bool,
    /// The files the job changed, absolute, in first-change order.
    pub(super) files: Vec<PathBuf>,
    /// How many times failed work has gone back to the model.
    pub(super) sent: usize,
}

impl Chat {
    /// Whether the check is on for this chat: a root chat with `hooks.resultCheck` set. Read at
    /// each run, so a settings change applies to the next run.
    pub(super) fn result_check_on(&self) -> bool {
        self.lane.is_none()
            && self
                .shared
                .generation()
                .settings()
                .get::<HooksSettings>()
                .result_check
    }

    /// Runs the check on a finished run, then answers the messages queued while the run or the check
    /// was in flight, as a normal turn does after its run: each queued batch is one turn, and the work
    /// it changes is checked the same way. The queue is taken only when the last run ended without an
    /// error and was not cancelled, so a cancel leaves queued messages where they are. `reviewed` holds
    /// the messages of `run`, and `started` is when it began.
    pub(super) async fn finish_with_result_check(
        &self,
        mut run: Result<Option<CompactionFailed>>,
        mut reviewed: Vec<Message>,
        mut started: SystemTime,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        loop {
            run = self
                .check_finished_run(run, reviewed, started, cancel, on_event)
                .await;
            if run.is_err() || cancel.is_cancelled() {
                return run;
            }
            let queued = self.agent.take_queued();
            if queued.is_empty() {
                return run;
            }
            reviewed = Vec::new();
            started = SystemTime::now();
            // The answer before the queued one is not checked, so it is shown now and only the queued answer is held.
            self.release_held_reply(on_event);
            run = self
                .run_collected(queued, cancel, on_event, &mut reviewed)
                .await;
        }
    }

    /// Runs the check on a finished run, then the turns that send failed work back, and returns the
    /// result of the last run. `reviewed` holds the messages of `run`, and `started` is when it began.
    /// A run that failed, was cancelled or was cut resets the job. A job that waits on helpers, queued
    /// answers or an unfinished goal round keeps its state, and so does one with queued messages: the
    /// caller answers those. A job that changed nothing is reset. None of them starts a check.
    async fn check_finished_run(
        &self,
        mut run: Result<Option<CompactionFailed>>,
        mut reviewed: Vec<Message>,
        mut started: SystemTime,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        loop {
            let finished = run.is_ok()
                && !cancel.is_cancelled()
                && matches!(
                    last_assistant(&reviewed),
                    Some(reply) if matches!(reply.stop_reason, StopReason::Stop)
                );
            if !finished {
                self.reset_result_job();
                return run;
            }
            if let Err(error) = self.fold_run(&reviewed, started).await {
                return self.say_not_checked(&format!("{error:#}"), run, on_event);
            }
            let (steering, follow_up) = self.agent.queued();
            if self.children_owed()
                || self.answers.has_queued()
                || !steering.is_empty()
                || !follow_up.is_empty()
            {
                return run;
            }
            if let Some(text) = crate::goal::round_reply_text(&reviewed)
                && let Ok(handoff) = crate::goal::parse_handoff(text)
                && !handoff.done
            {
                return run;
            }
            if !self.result_job.borrow().changed {
                self.reset_result_job();
                return run;
            }
            on_event(AgentEvent::FixedContextNote {
                note: "checking the result: another agent is trying what was made".to_owned(),
            });
            let browser = self.check_has_browser();
            // A failed check sends its work back and checks again: the note says so once, on the job's first check.
            if !browser && self.result_job.borrow().sent == 0 {
                on_event(AgentEvent::FixedContextNote {
                    note: "no browser on this computer: the second agent will read the files and run what it can"
                        .to_owned(),
                });
            }
            let verdict = match self.check_once(&reviewed, cancel, browser).await {
                Ok(verdict) => verdict,
                Err(error) => ResultCheck::NotChecked(format!("{error:#}")),
            };
            match verdict {
                ResultCheck::Passed(report) => {
                    self.say_verdict(format!("Checked: {report}"), on_event)?;
                    self.reset_result_job();
                    return run;
                }
                ResultCheck::Failed(report) => {
                    let (sent, max) = {
                        let job = self.result_job.borrow();
                        let generation = self.shared.generation();
                        let max = generation.settings().get::<HooksSettings>().result_check_max;
                        (job.sent, max)
                    };
                    if sent < max {
                        self.result_job.borrow_mut().sent += 1;
                        let texts = match self.prompt_texts() {
                            Ok(texts) => texts,
                            Err(error) => {
                                return self.say_not_checked(&format!("{error:#}"), run, on_event);
                            }
                        };
                        let text = fill(
                            texts.get(Text::ResultCheckFix),
                            &[("report", report.as_str())],
                        );
                        let message = Message::Custom(CustomMessage {
                            custom_type: RESULT_CHECK_TYPE.to_owned(),
                            content: UserMessageContent::Text(text),
                            display: true,
                            details: Some(serde_json::json!({"origin": "frank-harness", "customType": RESULT_CHECK_TYPE})),
                            timestamp: now_ms(),
                        });
                        started = SystemTime::now();
                        reviewed = Vec::new();
                        // The failed reply stays held while the round runs: the round's reply supersedes it. A round that
                        // errors or is cancelled shows the failed reply, then what the round streamed.
                        let failed = std::mem::take(&mut *self.held_reply.borrow_mut());
                        run = self
                            .run_collected(vec![message], cancel, on_event, &mut reviewed)
                            .await;
                        if !(run.is_ok() && !cancel.is_cancelled()) {
                            let mut shown = failed;
                            shown.extend(std::mem::take(&mut *self.held_reply.borrow_mut()));
                            for event in shown {
                                on_event(event);
                            }
                        }
                        continue;
                    }
                    self.say_verdict(
                        format!(
                            "Not done. A second agent tried the result and this is still wrong:\n{report}"
                        ),
                        on_event,
                    )?;
                    self.reset_result_job();
                    return run;
                }
                ResultCheck::NotChecked(reason) => {
                    return self.say_not_checked(&reason, run, on_event);
                }
                ResultCheck::Cancelled => {
                    self.reset_result_job();
                    return run;
                }
            }
        }
    }

    fn reset_result_job(&self) {
        *self.result_job.borrow_mut() = ResultJob::default();
    }

    /// Whether this computer has a browser the check's `browser_session` can use: `browser.sessionEnabled` is on
    /// and a Chrome or Chromium binary is found, at `browser.chromePath` when that is set.
    fn check_has_browser(&self) -> bool {
        let generation = self.shared.generation();
        if !generation
            .settings()
            .get::<frank_settings::browser::BrowserSettings>()
            .session_enabled
        {
            return false;
        }
        let configured = generation
            .setup
            .global_only
            .settings
            .get::<frank_settings::browser::BrowserSettings>()
            .chrome_path
            .as_ref()
            .map(PathBuf::from);
        frank_browser::browser_binary(configured.as_deref()).is_ok()
    }

    /// Forwards one event of a checked run to `on_event`. From the first call that may write (see the match
    /// below), the reply's messages and the run's end are held until the check settles (`release_held_reply`),
    /// so the answer and `Done` come with the verdict. Before that a plain question's reply streams live. Any tool
    /// starting releases what is held first, so the person reads the text that asked for a call before any
    /// approval the call needs.
    pub(super) fn forward_reply<F: FnMut(AgentEvent) + ?Sized>(&self, event: AgentEvent, on_event: &mut F) {
        if let AgentEvent::ToolExecutionStart { tool_name, .. } = &event
            && (matches!(tool_name.as_str(), "write" | "edit" | "ast_rewrite" | "bash" | "eval")
                || tool_name == frank_tools_lanes::tools::task::NAME.as_str())
        {
            self.result_job.borrow_mut().writing = true;
        }
        if self.result_job.borrow().writing && is_reply_event(&event) {
            self.held_reply.borrow_mut().push(event);
            return;
        }
        if matches!(event, AgentEvent::ToolExecutionStart { .. }) {
            self.release_held_reply(&mut *on_event);
        }
        on_event(event);
    }

    /// Passes on the held reply events, in the order they came.
    pub(super) fn release_held_reply<F: FnMut(AgentEvent) + ?Sized>(&self, on_event: &mut F) {
        let held = std::mem::take(&mut *self.held_reply.borrow_mut());
        for event in held {
            on_event(event);
        }
    }

    /// Shows the `Not checked` line for `reason`, resets the job, and returns the run's own result.
    /// The reason's trailing full stops and white space are cut, so the line ends in one full stop.
    fn say_not_checked(
        &self,
        reason: &str,
        run: Result<Option<CompactionFailed>>,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<CompactionFailed>> {
        let reason = reason.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
        self.say_verdict(
            format!("Not checked: {reason}. Look at the result yourself before you rely on it."),
            on_event,
        )?;
        self.reset_result_job();
        run
    }

    /// Runs one turn on `messages`, collecting each message it ends into `reviewed` and passing every
    /// event on to `on_event`.
    async fn run_collected(
        &self,
        messages: Vec<Message>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
        reviewed: &mut Vec<Message>,
    ) -> Result<Option<CompactionFailed>> {
        self.run_turn(messages, cancel, &mut |event| {
            if let AgentEvent::MessageEnd { message } = &event {
                reviewed.push(message.clone());
            }
            self.forward_reply(event, &mut *on_event);
        })
        .await
    }

    /// Asks the second agent once: copies the project for it, builds its brief from the job and runs the check
    /// lane in that copy. The copy is removed when this returns.
    async fn check_once(&self, reviewed: &[Message], cancel: &CancellationToken, browser: bool) -> Result<ResultCheck> {
        let max_mb = self.shared.generation().settings().get::<HooksSettings>().result_check_copy_max_mb;
        let source = self.cwd.to_path_buf();
        let agent_dir = self.agent_dir.to_path_buf();
        // The copy walks the project, so it runs off the chat's executor.
        let made = frank_proc::process_groups::spawn_blocking_owned(move || CheckCopy::make(&source, &agent_dir, max_mb))
            .await
            .map_err(|error| anyhow!("the project copy did not finish: {error}"))
            .and_then(|made| made);
        let copy = match made {
            Ok(copy) => copy,
            Err(error) => {
                return Ok(ResultCheck::NotChecked(format!("could not make a copy of the project: {error:#}")));
            }
        };
        // Without a box the check asks the person about each approval, as any run does.
        let boxed = crate::write_scope::box_available();
        let brief = self.result_check_brief(reviewed, &copy, browser)?;
        let subagents = self.new_subagents()?;
        Ok(subagents.check_result(&brief, copy.path(), boxed, cancel).await)
    }

    /// The prompt texts of the generation the chat runs under.
    fn prompt_texts(&self) -> Result<PromptTexts> {
        let generation = self.shared.generation();
        PromptTexts::load(&self.agent_dir, generation.setup.seed())
    }

    /// The brief of the second agent: the person's own words, what the chat told them at the end, and
    /// the files the job changed. The person's words are the saved session's when there is one, and
    /// the run's user messages when there is none.
    fn result_check_brief(&self, reviewed: &[Message], copy: &CheckCopy, browser: bool) -> Result<String> {
        let generation = self.shared.generation();
        let hooks = generation.settings().get::<HooksSettings>();
        let ask_chars = hooks.result_check_ask_chars;
        let saved: Vec<String> = self
            .session
            .borrow()
            .user_messages()?
            .into_iter()
            .map(|(_, text)| text)
            .collect();
        let raw: Vec<String> = if saved.is_empty() {
            reviewed
                .iter()
                .filter_map(|message| match message {
                    Message::User(user) => Some(frank_session::session::store::user_message_text(&user.content)),
                    _ => None,
                })
                .collect()
        } else {
            saved
        };
        let typed: Vec<String> = raw
            .into_iter()
            .filter(|text| !frank_decision::tasks::is_harness_line(text))
            .map(|text| frank_decision::tasks::typed_text(&text).to_owned())
            .filter(|text| !text.is_empty())
            .collect();
        // The newest ask is always whole; older ones join, newest first, while the total fits.
        let mut picked: Vec<&str> = Vec::new();
        let mut total = 0usize;
        for text in typed.iter().rev() {
            let len = text.chars().count();
            if !picked.is_empty() && total + len > ask_chars {
                break;
            }
            total += len;
            picked.push(text.as_str());
        }
        picked.reverse();
        let asks = picked
            .iter()
            .enumerate()
            .map(|(index, text)| format!("{}. {text}", index + 1))
            .collect::<Vec<_>>()
            .join("\n");
        let reply = crate::goal::last_reply_text(reviewed).unwrap_or_default();
        let path = copy.path();
        let folder = path.display().to_string();
        let job = self.result_job.borrow();
        // A project file the job changed is named inside the copy; a file outside the project keeps its path.
        let mut files: Vec<String> = job
            .files
            .iter()
            .map(|changed| match changed.strip_prefix(&*self.cwd) {
                Ok(relative) => path.join(relative).display().to_string(),
                Err(_) => changed.display().to_string(),
            })
            .collect();
        if files.is_empty() {
            files.push(format!("Look in {folder}."));
        }
        if copy.skipped > 0 {
            files.push(format!("{} entries of the project could not be read, so they are missing from {folder}.", copy.skipped));
        }
        if copy.left_out > 0 {
            files.push(format!(
                "{} entries of the project's dependency folders were left out of {folder}, because the copy reached hooks.resultCheckCopyMaxMb ({} MB); the project's own files are all there.",
                copy.left_out, copy.max_mb
            ));
        }
        if job.helped {
            files.push(format!("Helpers also changed files; look in {folder}."));
        }
        // The Landlock box denies every local address, so a page the check serves on localhost cannot be opened there.
        let landlock = crate::write_scope::box_is_landlock();
        let browser_text: &str = match (browser, landlock) {
            (true, false) => "A browser is on this computer: `browser_session` can open a page you serve yourself or a page the job made. Use it to open and try pages.",
            (true, true) => "A browser is on this computer, but this check's box cannot open a local address, so `browser_session` cannot reach a page you serve on localhost. Open the pages the job made, and check the rest by reading and running them.",
            (false, false) => "There is no browser on this computer. Do not call `browser_session`. Check a page another way: read its HTML, CSS and JavaScript, run its scripts and tests with bash, and serve it and fetch it with curl when that helps. Do not answer BLOCKED only because there is no browser. Without a browser, PASS only what you read or ran, and say that you did not open the page in a browser. In your report, say plainly what you could not try, such as a script that needs python3 or node when that is not on this computer. Whatever your answer, end your report with one plain sentence telling the person what to look at in a browser themselves.",
            (false, true) => "There is no browser on this computer. Do not call `browser_session`. Check a page another way: read its HTML, CSS and JavaScript, and run its scripts and tests with bash. This check's box cannot open a local address, so do not serve a page and fetch it with curl: read the files instead. Do not answer BLOCKED only because there is no browser. Without a browser, PASS only what you read or ran, and say that you did not open the page in a browser. In your report, say plainly what you could not try, such as a script that needs python3 or node when that is not on this computer. Whatever your answer, end your report with one plain sentence telling the person what to look at in a browser themselves.",
        };
        let texts = self.prompt_texts()?;
        Ok(fill(
            texts.get(Text::ResultCheck),
            &[
                ("asks", asks.as_str()),
                ("reply", reply),
                ("files", files.join("\n").as_str()),
                ("copy", folder.as_str()),
                ("browser", browser_text),
            ],
        ))
    }

    /// Shows one line the person reads last: saved and drawn as the compaction line is.
    fn say_verdict(&self, text: String, on_event: &mut dyn FnMut(AgentEvent)) -> Result<()> {
        self.release_held_reply(&mut *on_event);
        let message = Message::Custom(CustomMessage {
            custom_type: RESULT_CHECK_VERDICT_TYPE.to_owned(),
            content: UserMessageContent::Text(text),
            display: true,
            details: Some(serde_json::json!({"origin": "frank-harness", "customType": RESULT_CHECK_VERDICT_TYPE})),
            timestamp: now_ms(),
        });
        self.session.borrow_mut().append_message(message.clone())?;
        let mut messages = self.agent.state().messages;
        messages.push(message.clone());
        self.agent.replace_messages(messages)?;
        on_event(AgentEvent::MessageStart { message: message.clone() });
        on_event(AgentEvent::MessageEnd { message });
        Ok(())
    }

    /// Folds what the run changed into the job: the files its writing calls named, the files its
    /// shell and eval commands touched, and whether a `task` child may write.
    async fn fold_run(&self, messages: &[Message], started: SystemTime) -> Result<()> {
        let folder = self.cwd.to_path_buf();
        let mut calls: HashMap<&str, &ToolCall> = HashMap::new();
        for message in messages {
            if let Message::Assistant(reply) = message {
                for content in &reply.content {
                    if let AssistantContent::ToolCall(call) = content {
                        calls.insert(call.id.as_str(), call);
                    }
                }
            }
        }
        let mut changed = false;
        let mut helped = false;
        let mut files: Vec<PathBuf> = Vec::new();
        let mut candidates: Vec<PathBuf> = Vec::new();
        let mut task_subagents: Option<Rc<Subagents>> = None;
        for message in messages {
            let Message::ToolResult(result) = message else {
                continue;
            };
            let Some(call) = calls.get(result.tool_call_id.as_str()) else {
                continue;
            };
            let name = call.name.as_str();
            match name {
                "write" | "edit" | "ast_rewrite" if !result.is_error => {
                    changed = true;
                    for path in frank_archive::claim_check::written_paths(name, &call.arguments) {
                        // A scheme address names no file, except a merge-conflict block.
                        if path.contains("://") && !path.starts_with("conflict://") {
                            continue;
                        }
                        if let Ok(path) = frank_fs::path_utils::resolve_to_cwd(&path, &folder)
                            && !files.contains(&path)
                        {
                            files.push(path);
                        }
                    }
                }
                // A failed command can still have written, so every command that ran is read.
                "bash" | "eval" => {
                    let argument = if name == "bash" { "command" } else { "code" };
                    let text = call.arguments.get(argument).and_then(Value::as_str).unwrap_or_default();
                    let base = call
                        .arguments
                        .get("cwd")
                        .and_then(Value::as_str)
                        .and_then(|cwd| frank_fs::path_utils::resolve_to_cwd(cwd, &folder).ok())
                        .unwrap_or_else(|| folder.clone());
                    for word in command_words(text) {
                        if let Ok(path) = frank_fs::path_utils::resolve_to_cwd(word, &base) {
                            candidates.push(path);
                        }
                    }
                }
                _ if name == frank_tools_lanes::tools::task::NAME.as_str() && !result.is_error => {
                    if task_subagents.is_none() {
                        task_subagents = Some(self.new_subagents()?);
                    }
                    if let Some(subagents) = &task_subagents
                        && subagents.task_writes(&call.arguments)
                    {
                        changed = true;
                        helped = true;
                    }
                }
                _ => {}
            }
        }
        // The stat calls run on a blocking thread, one call for all the candidates.
        let counted = if candidates.is_empty() {
            Vec::new()
        } else {
            let folder = folder.clone();
            frank_proc::process_groups::spawn_blocking_owned(move || {
                modified_since(&candidates, &folder, started)
            })
            .await
            .map_err(|error| anyhow!("the files a command touched could not be read: {error}"))?
        };
        for (path, is_dir) in counted {
            changed = true;
            if !is_dir && !files.contains(&path) {
                files.push(path);
            }
        }
        let mut job = self.result_job.borrow_mut();
        job.changed |= changed;
        job.helped |= helped;
        for path in files {
            if !job.files.contains(&path) {
                job.files.push(path);
            }
        }
        Ok(())
    }
}

/// The last assistant message of `messages`.
pub(super) fn last_assistant(messages: &[Message]) -> Option<&frank_types::AssistantMessage> {
    messages.iter().rev().find_map(|message| match message {
        Message::Assistant(reply) => Some(reply),
        _ => None,
    })
}

/// The words a command or cell names: its text split at whitespace, quotes, `=`, redirections and the
/// shell separators.
fn command_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| {
        c.is_whitespace() || matches!(c, '"' | '\'' | '=' | '>' | '<' | ';' | '(' | ')' | ',' | '|' | '&')
    })
    .filter(|word| !word.is_empty())
}

/// The candidates that count as changed, each with whether it is a directory. A regular file counts
/// when it was modified at or after `started`. A directory counts when it is `folder` or inside it and
/// was modified at or after `started`. Anything else (a device, a missing path) counts nothing.
fn modified_since(candidates: &[PathBuf], folder: &Path, started: SystemTime) -> Vec<(PathBuf, bool)> {
    candidates
        .iter()
        .filter_map(|path| {
            let meta = std::fs::metadata(path).ok()?;
            if meta.modified().ok()? < started {
                return None;
            }
            if meta.is_file() {
                return Some((path.clone(), false));
            }
            (meta.is_dir() && path.starts_with(folder)).then(|| (path.clone(), true))
        })
        .collect()
}

/// Whether `event` belongs to a run's reply: the assistant's messages as they stream and end, the turn's end and the
/// run's end. Tool activity, notes and the verdict are not held.
fn is_reply_event(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::MessageStart { message } | AgentEvent::MessageEnd { message } => {
            matches!(message, Message::Assistant(_))
        }
        AgentEvent::MessageUpdate { .. } | AgentEvent::TurnEnd { .. } | AgentEvent::AgentEnd { .. } => true,
        _ => false,
    }
}

/// Counts the copies this process makes, so two checks never share a folder.
static COPIES: AtomicU64 = AtomicU64::new(0);

/// The folders a check's copy of the project leaves out, when they are folders: version control, build output and tool
/// caches. The agent's own folder is left out by path (`copy_tree`), not by name, so the project's `.frank` settings and
/// rules come along.
const SKIPPED_FOLDERS: [&str; 5] = [".git", "target", ".local", ".cache", ".rustup"];

/// The dependency folders a check's copy takes last, each whole and only while the copy's budget lasts. The project's own
/// files are copied first, so a large dependency folder never costs the sources their copy.
const DEPENDENCY_FOLDERS: [&str; 5] = ["node_modules", ".venv", ".cargo", "vendor", "site-packages"];

/// What one copy may still take, what it has left out (unreadable entries) and what the budget left out.
struct CopyBudget {
    remaining: u64,
    max_mb: u64,
    skipped: usize,
    left_out: usize,
}

/// The folder one check works in: its copy of the project (`path`) beside its temp folder. It is made fresh for each
/// check and removed when it drops, so a finished, failed or cancelled check removes both.
struct CheckCopy {
    root: PathBuf,
    path: PathBuf,
    /// The entries that could not be read or copied, which the copy lacks.
    skipped: usize,
    /// The dependency entries the copy's budget left out.
    left_out: usize,
    max_mb: u64,
}

impl CheckCopy {
    /// Copies `source` into a new folder under the temp dir, leaving out `agent_dir` and the folders `copy_tree`
    /// skips. The project's own files come first and fail the copy when they total more than `max_mb` megabytes, or
    /// when the project's root cannot be read; the dependency folders are copied after them while the budget lasts.
    fn make(source: &Path, agent_dir: &Path, max_mb: u64) -> anyhow::Result<Self> {
        let root = std::env::temp_dir().join(format!(
            "frank-result-check-{}-{}-{}",
            std::process::id(),
            now_ms(),
            COPIES.fetch_add(1, Ordering::Relaxed)
        ));
        let mut copy = Self {
            path: root.join("project"),
            root,
            skipped: 0,
            left_out: 0,
            max_mb,
        };
        std::fs::create_dir_all(&copy.path)?;
        let temp = crate::write_scope::check_temp_dir(&copy.path)
            .ok_or_else(|| anyhow::anyhow!("the check folder has no temp folder beside its copy"))?;
        std::fs::create_dir_all(&temp)?;
        let destination = std::fs::canonicalize(&copy.path)?;
        let source = std::fs::canonicalize(source)?;
        std::fs::read_dir(&source).map_err(|error| anyhow::anyhow!("the project folder cannot be read: {error}"))?;
        let skip: Vec<PathBuf> = [std::fs::canonicalize(agent_dir).ok(), Some(destination.clone())]
            .into_iter()
            .flatten()
            .collect();
        let mut budget = CopyBudget {
            remaining: max_mb.saturating_mul(1024 * 1024),
            max_mb,
            skipped: 0,
            left_out: 0,
        };
        copy_tree(&source, &destination, &skip, &mut budget, Part::Sources)?;
        copy_dependencies(&source, &destination, &skip, &mut budget)?;
        copy.skipped = budget.skipped;
        copy.left_out = budget.left_out;
        Ok(copy)
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CheckCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Which entries a `copy_tree` walk copies.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    /// The project's own entries: a dependency folder is left for `copy_dependencies`, and a file past the byte bound
    /// fails the copy.
    Sources,
    /// Inside a dependency folder: every entry is copied, and one past the byte bound is counted in `left_out`.
    Dependency,
}

/// Copies the folders and files under `from` into `to`, which exists. A path under one of `skip` is left out, and so is a
/// folder named in [`SKIPPED_FOLDERS`]. A symbolic link is copied as a link, not followed. An entry that cannot be read or
/// copied is counted in `budget.skipped` and the copy goes on.
fn copy_tree(
    from: &Path,
    to: &Path,
    skip: &[PathBuf],
    budget: &mut CopyBudget,
    part: Part,
) -> anyhow::Result<()> {
    let Ok(entries) = std::fs::read_dir(from) else {
        budget.skipped += 1;
        return Ok(());
    };
    for entry in entries {
        let Ok(entry) = entry else {
            budget.skipped += 1;
            continue;
        };
        let path = entry.path();
        if skip.iter().any(|skipped| path.starts_with(skipped)) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            budget.skipped += 1;
            continue;
        };
        let name = entry.file_name();
        let name = name.to_str();
        if file_type.is_dir() {
            if name.is_some_and(|name| SKIPPED_FOLDERS.contains(&name)) {
                continue;
            }
            if part == Part::Sources && name.is_some_and(|name| DEPENDENCY_FOLDERS.contains(&name)) {
                continue;
            }
        }
        let target = to.join(entry.file_name());
        if file_type.is_dir() {
            if std::fs::create_dir(&target).is_err() {
                budget.skipped += 1;
                continue;
            }
            copy_tree(&path, &target, skip, budget, part)?;
        } else if file_type.is_symlink() {
            let linked = std::fs::read_link(&path)
                .and_then(|link| std::os::unix::fs::symlink(link, &target));
            if linked.is_err() {
                budget.skipped += 1;
            }
        } else if file_type.is_file() {
            let Ok(len) = entry.metadata().map(|metadata| metadata.len()) else {
                budget.skipped += 1;
                continue;
            };
            if len > budget.remaining {
                if part == Part::Sources {
                    anyhow::bail!("the project is larger than hooks.resultCheckCopyMaxMb ({} MB)", budget.max_mb);
                }
                budget.left_out += 1;
                continue;
            }
            budget.remaining -= len;
            if std::fs::copy(&path, &target).is_err() {
                budget.skipped += 1;
            }
        }
    }
    Ok(())
}

/// The second pass of a copy: walks the folders `copy_tree` already copied under `from` and copies each dependency folder
/// (`DEPENDENCY_FOLDERS`) whole into `to`, while the budget lasts. Unreadable entries were counted by `copy_tree`, so this
/// pass does not count them again.
fn copy_dependencies(from: &Path, to: &Path, skip: &[PathBuf], budget: &mut CopyBudget) -> anyhow::Result<()> {
    let Ok(entries) = std::fs::read_dir(from) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if skip.iter().any(|skipped| path.starts_with(skipped)) {
            continue;
        }
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let Some(text) = name.to_str() else {
            continue;
        };
        if SKIPPED_FOLDERS.contains(&text) {
            continue;
        }
        let target = to.join(&name);
        if DEPENDENCY_FOLDERS.contains(&text) {
            if std::fs::create_dir(&target).is_err() {
                budget.skipped += 1;
                continue;
            }
            copy_tree(&path, &target, skip, budget, Part::Dependency)?;
        } else {
            copy_dependencies(&path, &target, skip, budget)?;
        }
    }
    Ok(())
}

/// Fills the `{{name}}` slots of `template` in one pass, so a value is never read as a slot.
fn fill(template: &str, slots: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        match slots.iter().find(|(name, _)| *name == &after[..end]) {
            Some((_, value)) => out.push_str(value),
            None => out.push_str(&rest[start..start + 2 + end + 2]),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}
