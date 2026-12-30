//! A role's own hook commands: the `hooks` rows in `role.toml`, run through `sh -c`, speaking the
//! `frank_types::hook` request and answer shapes the extension hooks already speak. The process
//! group is the same one `frank_agent::hooks::command::CommandHandler` uses, via
//! `frank_proc::process_groups`.
//!
//! A failure while a hook runs is one warning on the list `for_role` fills, which the caller drains
//! into the chat's notices.

use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use frank_agent::hooks::command::{Drained, PIPE_JOIN_LIMIT, drain, over_cap_report};
use frank_proc::process_groups::{GroupGuard, Pgid, kill_group, spawn_blocking_owned};

use frank_agent::hooks::{
    AfterVerdict, CallHooks, HookVerdict, Hooks, PromptVerdict, SessionHooks, StopHooks,
    StopVerdict, StopView,
};
use frank_loader::{HookBind, Seat};
use frank_tool_trait::types::{AgentToolResult, BoxFuture};
use frank_types::hook::{
    HookEvent, HookInput, HookOutput, HookRequest, PostToolUseInput, PreToolUseInput,
    SessionEndInput, SessionStartInput, StopInput, UserPromptSubmitInput,
};
use frank_types::{Message, ToolCall, UserMessage, UserMessageContent};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// The warnings the rows raise while `for_role` reads them: an event name that is not one of the six,
/// or one this bus does not wire. Shared because the caller drains the same list afterwards.
pub type Warnings = Arc<Mutex<Vec<String>>>;

/// One row's command, and the event it runs on.
struct CommandHook {
    command: String,
    event: HookEvent,
    timeout: Duration,
    max_output_bytes: usize,
    poll: Duration,
    session_id: String,
    warnings: Warnings,
}

/// The hooks a seat's `hooks` rows add to a lane launched from it. `build_agent` builds the role's
/// hooks here, so a test over a real `Seat` exercises the same construction.
pub fn for_seat(
    seat: &Seat,
    timeout: Duration,
    max_output_bytes: usize,
    poll: Duration,
    session_id: &str,
    warnings: &Warnings,
) -> Hooks {
    for_role(
        seat.spec.hooks.as_deref().unwrap_or(&[]),
        timeout,
        max_output_bytes,
        poll,
        session_id,
        warnings,
    )
}

/// The hooks a role's `hooks` rows add to its children. `PreToolUse`, `PostToolUse`, `Stop`,
/// `SessionStart`, `UserPromptSubmit` and `SessionEnd` are wired; any other event name is one warning and is
/// dropped. A command is killed after `timeout`, and a failed run is a warning: the call passes, as
/// an extension hook's default failure does. Its stdout is held to `max_output_bytes`.
fn for_role(
    rows: &[HookBind],
    timeout: Duration,
    max_output_bytes: usize,
    poll: Duration,
    session_id: &str,
    warnings: &Warnings,
) -> Hooks {
    let mut call: Vec<Arc<dyn CallHooks>> = Vec::new();
    let mut stop: Vec<Arc<dyn StopHooks>> = Vec::new();
    let mut session: Vec<Arc<dyn SessionHooks>> = Vec::new();
    for row in rows {
        let name = row.event.clone();
        let Ok(event) = serde_json::from_value::<HookEvent>(Value::String(name.clone())) else {
            lock(warnings).push(format!(
                "role hook event \"{name}\" is not one of the six hook events"
            ));
            continue;
        };
        let hook = Arc::new(CommandHook {
            command: row.command.clone(),
            event,
            timeout,
            max_output_bytes,
            poll,
            session_id: session_id.to_owned(),
            warnings: Arc::clone(warnings),
        });
        match event {
            HookEvent::PreToolUse | HookEvent::PostToolUse => {
                call.push(hook as Arc<dyn CallHooks>);
            }
            HookEvent::Stop => stop.push(hook as Arc<dyn StopHooks>),
            HookEvent::SessionStart | HookEvent::UserPromptSubmit | HookEvent::SessionEnd => {
                session.push(hook as Arc<dyn SessionHooks>);
            }
            HookEvent::PermissionRequest
            | HookEvent::ModelSelect
            | HookEvent::ThinkingLevelSelect
            | HookEvent::SessionInfoChanged
            | HookEvent::McpServersChange
            | HookEvent::AgentSettled
            | HookEvent::Context
            | HookEvent::ContextWithSystem
            | HookEvent::SessionBeforeTree
            | HookEvent::UserBash => {
                lock(warnings).push(format!(
                    "role hook event \"{name}\" is not wired: only PreToolUse, PostToolUse, Stop, SessionStart, UserPromptSubmit and SessionEnd run"
                ));
            }
        }
    }
    Hooks {
        call: call.into(),
        stop: stop.into(),
        session: session.into(),
        request: Default::default(),
    }
}

impl CommandHook {
    /// Runs the row's command for `input` and answers what it said, or the failure to warn with.
    async fn ask(
        &self,
        input: HookInput,
        cancel: &CancellationToken,
    ) -> Result<HookOutput, String> {
        let request = HookRequest {
            session_id: self.session_id.clone(),
            input,
        };
        let body = serde_json::to_vec(&request)
            .map_err(|error| format!("cannot encode the request: {error}"))?;
        let command = self.command.clone();
        let timeout = self.timeout;
        let max_output_bytes = self.max_output_bytes;
        let poll = self.poll;
        let cancel_thread = cancel.clone();
        let run = spawn_blocking_owned(move || {
            run(
                &command,
                &body,
                timeout,
                max_output_bytes,
                poll,
                &cancel_thread,
            )
        });
        let answered = tokio::select! {
            joined = run => joined.map_err(|error| format!("the runner stopped: {error}"))??,
            () = cancel.cancelled() => return Err("cancelled".to_owned()),
        };
        if answered.iter().all(u8::is_ascii_whitespace) {
            return Ok(HookOutput::Pass {});
        }
        serde_json::from_slice(&answered)
            .map_err(|error| format!("answered an invalid hook output: {error}"))
    }

    fn warn(&self, why: &str) {
        if why == "cancelled" {
            return;
        }
        lock(&self.warnings).push(format!("role hook {}: {why}", name_of(self.event)));
    }
}

impl CallHooks for CommandHook {
    fn before<'a>(
        &'a self,
        call: &'a ToolCall,
        parent: Option<&'a str>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, HookVerdict> {
        Box::pin(async move {
            if self.event != HookEvent::PreToolUse {
                return HookVerdict::Pass;
            }
            let input = HookInput::PreToolUse(PreToolUseInput {
                tool_call: call.clone(),
                parent_tool_call_id: parent.map(str::to_owned),
            });
            match self.ask(input, cancel).await {
                Ok(HookOutput::Pass {}) => HookVerdict::Pass,
                Ok(HookOutput::Rewrite { arguments }) => HookVerdict::Rewrite(arguments),
                Ok(HookOutput::Block { reason }) => {
                    let reason = if reason.is_empty() {
                        "Tool execution was blocked".to_owned()
                    } else {
                        reason
                    };
                    HookVerdict::Block(reason.into())
                }
                Ok(HookOutput::Context { additional_context })
                    if additional_context.trim().is_empty() =>
                {
                    HookVerdict::Pass
                }
                Ok(HookOutput::Context { additional_context }) => {
                    HookVerdict::Context(additional_context.into())
                }
                Ok(other) => {
                    self.warn(&format!(
                        "answered {}, which PreToolUse does not allow",
                        other.kind().name()
                    ));
                    HookVerdict::Pass
                }
                Err(why) => {
                    self.warn(&why);
                    HookVerdict::Pass
                }
            }
        })
    }

    fn after<'a>(
        &'a self,
        call: &'a ToolCall,
        parent: Option<&'a str>,
        result: &'a AgentToolResult,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, AfterVerdict> {
        Box::pin(async move {
            if self.event != HookEvent::PostToolUse {
                return AfterVerdict::Pass;
            }
            let input = HookInput::PostToolUse(PostToolUseInput {
                tool_call: call.clone(),
                content: result.content.clone(),
                details: result.details.clone(),
                is_error: result.is_error,
                parent_tool_call_id: parent.map(str::to_owned),
            });
            match self.ask(input, cancel).await {
                Ok(HookOutput::Pass {}) => AfterVerdict::Pass,
                Ok(HookOutput::Edit(edit)) => AfterVerdict::Edit(edit),
                Ok(other) => {
                    self.warn(&format!(
                        "answered {}, which PostToolUse does not allow",
                        other.kind().name()
                    ));
                    AfterVerdict::Pass
                }
                Err(why) => {
                    self.warn(&why);
                    AfterVerdict::Pass
                }
            }
        })
    }
}

impl SessionHooks for CommandHook {
    fn session_start<'a>(&'a self, input: &'a SessionStartInput) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.event != HookEvent::SessionStart {
                return;
            }
            match self
                .ask(
                    HookInput::SessionStart(input.clone()),
                    &CancellationToken::new(),
                )
                .await
            {
                Ok(HookOutput::Pass {}) => {}
                Err(why) => self.warn(&why),
                Ok(other) => self.warn(&format!(
                    "answered {}, which SessionStart does not allow",
                    other.kind().name()
                )),
            }
        })
    }

    fn session_end<'a>(&'a self, input: &'a SessionEndInput) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.event != HookEvent::SessionEnd {
                return;
            }
            match self
                .ask(
                    HookInput::SessionEnd(input.clone()),
                    &CancellationToken::new(),
                )
                .await
            {
                Ok(HookOutput::Pass {}) => {}
                Err(why) => self.warn(&why),
                Ok(other) => self.warn(&format!(
                    "answered {}, which SessionEnd does not allow",
                    other.kind().name()
                )),
            }
        })
    }

    fn prompt_submit<'a>(
        &'a self,
        input: &'a UserPromptSubmitInput,
    ) -> BoxFuture<'a, PromptVerdict> {
        Box::pin(async move {
            if self.event != HookEvent::UserPromptSubmit {
                return PromptVerdict::Pass;
            }
            let input = HookInput::UserPromptSubmit(input.clone());
            match self.ask(input, &CancellationToken::new()).await {
                Ok(HookOutput::Pass {}) => PromptVerdict::Pass,
                Ok(HookOutput::Block { reason }) => PromptVerdict::Block(reason.into()),
                Ok(HookOutput::Context { additional_context }) => {
                    PromptVerdict::Context(additional_context.into())
                }
                Ok(HookOutput::Transform { text }) => PromptVerdict::Transform(text),
                Ok(other) => {
                    self.warn(&format!(
                        "answered {}, which UserPromptSubmit does not allow",
                        other.kind().name()
                    ));
                    PromptVerdict::Pass
                }
                Err(why) => {
                    self.warn(&why);
                    PromptVerdict::Pass
                }
            }
        })
    }
}

impl StopHooks for CommandHook {
    fn turn_stopping<'a>(
        &'a self,
        end: &'a StopView<'a>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, StopVerdict> {
        Box::pin(async move {
            if self.event != HookEvent::Stop {
                return StopVerdict::Stop;
            }
            let message = end.messages.iter().rev().find_map(|message| match message {
                Message::Assistant(assistant) => Some(assistant),
                _ => None,
            });
            let Some(message) = message else {
                return StopVerdict::Stop;
            };
            let input = HookInput::Stop(StopInput {
                stop_hook_active: end.stop_hook_active,
                message: message.clone(),
            });
            match self.ask(input, cancel).await {
                Ok(HookOutput::Pass {}) => StopVerdict::Stop,
                Ok(HookOutput::Block { reason }) => {
                    StopVerdict::Continue(vec![Message::User(UserMessage {
                        content: UserMessageContent::Text(reason),
                        timestamp: frank_types::now_ms(),
                    })])
                }
                Ok(other) => {
                    self.warn(&format!(
                        "answered {}, which Stop does not allow",
                        other.kind().name()
                    ));
                    StopVerdict::Stop
                }
                Err(why) => {
                    self.warn(&why);
                    StopVerdict::Stop
                }
            }
        })
    }
}

/// Runs `command` through `sh -c` with `request` on its stdin and returns its stdout. The child
/// leads its own process group. Once `timeout` passes, that group is killed and this returns,
/// without waiting on a pipe a background child still holds. Stdout past `max_output_bytes` is an
/// error.
fn run(
    command: &str,
    request: &[u8],
    timeout: Duration,
    max_output_bytes: usize,
    poll: Duration,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, String> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|error| format!("cannot start `sh -c {command}`: {error}"))?;
    let pgid =
        Pgid::new(child.id()).ok_or_else(|| "the command has no process group id".to_owned())?;
    // `kill_all` only reaches groups this guard tracks, so a signal to Frank still ends the hook.
    let _group = GroupGuard::track(pgid);
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            kill_group(pgid);
            let _ = child.wait();
            return Err("the command has no stdout".to_owned());
        }
    };
    let reader = drain(stdout, max_output_bytes);
    match child.stdin.take() {
        Some(mut stdin) => {
            if let Err(error) = stdin.write_all(request) {
                end_group(pgid, &mut child);
                let _ = join_reader(reader, Instant::now() + PIPE_JOIN_LIMIT, poll);
                return Err(format!("cannot write the request: {error}"));
            }
        }
        None => {
            end_group(pgid, &mut child);
            let _ = join_reader(reader, Instant::now() + PIPE_JOIN_LIMIT, poll);
            return Err("the command has no stdin".to_owned());
        }
    }
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // A background child that outlived `sh` still holds the pipe until the group dies.
                kill_group(pgid);
                let Some(read) = join_reader(reader, Instant::now() + PIPE_JOIN_LIMIT, poll) else {
                    return Err("left its output pipe open".to_owned());
                };
                let answered =
                    read.map_err(|error| format!("cannot read the hook's output: {error}"))?;
                if !status.success() {
                    return Err(format!("`sh -c {command}` {status}"));
                }
                if answered.exceeded {
                    return Err(over_cap_report(max_output_bytes));
                }
                return Ok(answered.bytes);
            }
            Ok(None) if cancel.is_cancelled() || Instant::now() >= deadline => {
                end_group(pgid, &mut child);
                if cancel.is_cancelled() {
                    return Err("cancelled".to_owned());
                }
                return Err(format!("timed out after {}ms", timeout.as_millis()));
            }
            Ok(None) => std::thread::sleep(poll),
            Err(error) => {
                end_group(pgid, &mut child);
                let _ = join_reader(reader, Instant::now() + PIPE_JOIN_LIMIT, poll);
                return Err(format!("cannot wait for `sh -c {command}`: {error}"));
            }
        }
    }
}

fn end_group(pgid: Pgid, child: &mut std::process::Child) {
    kill_group(pgid);
    let _ = child.wait();
}

/// The drained pipe, or `None` when the pipe is still open at `deadline`.
fn join_reader(
    reader: JoinHandle<std::io::Result<Drained>>,
    deadline: Instant,
    poll: Duration,
) -> Option<std::io::Result<Drained>> {
    while !reader.is_finished() {
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(poll);
    }
    reader.join().ok()
}

fn name_of(event: HookEvent) -> &'static str {
    event.wire()
}

fn lock(warnings: &Warnings) -> std::sync::MutexGuard<'_, Vec<String>> {
    warnings.lock().unwrap_or_else(PoisonError::into_inner)
}
