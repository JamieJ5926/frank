//! The hook seams: the points around a tool call (`CallHooks`), around the turn (`StopHooks`)
//! and around the session (`SessionHooks`).
//!
//! Compiled hooks are the default. An extension's `RemoteHooks` implements the same traits
//! over the wire. The loop calls `CallHooks`, `StopHooks::turn_stopping` and `SessionHooks`.

pub mod command;
pub mod discovery;
pub mod matcher;

use std::sync::Arc;

use frank_types::hook::{
    HookEvent, HookInput, HookOutput, HookRequest, PostToolUseInput, PreToolUseInput,
    SessionBeforeTreeInput, SessionEndInput, StopInput, TreeAnswer, UserBashInput, UserBashResult,
};
use frank_types::{
    Context, CustomMessage, JsonObject, Message, ResultEdit, SessionStartInput, StopReason,
    ToolCall, UserMessage, UserMessageContent, UserPromptSubmitInput, now_ms,
};

use tokio_util::sync::CancellationToken;

use crate::hooks::command::{Handler, HandlerOutcome};
use crate::hooks::discovery::DisabledHooks;
use crate::hooks::matcher::MatcherGroup;
use frank_tool_trait::types::{AgentToolResult, BoxFuture};

/// What a `CallHooks::before` returns for one tool call.
#[derive(Debug, Clone, PartialEq)]
pub enum HookVerdict {
    /// The call runs as the model asked.
    Pass,
    /// The call runs with these arguments instead of the model's.
    Rewrite(JsonObject),
    /// The call runs as the model asked, and this text is put first in its result.
    Context(Arc<str>),
    /// The call is skipped and the model receives this result.
    Answer(AgentToolResult),
    /// The call is skipped and fails with this reason (Q6 allows it).
    Block(Arc<str>),
}

/// What a `CallHooks::after` returns for one tool call.
#[derive(Debug, Clone, PartialEq)]
pub enum AfterVerdict {
    /// The result stands as it is.
    Pass,
    /// The result is edited before the next `after` runs.
    Edit(ResultEdit),
    /// This result stands in place of the call's, before the next `after` runs. Unlike an edit it also
    /// decides whether the run ends (`terminate`).
    Replace(AgentToolResult),
}

/// A hook around one tool call. Both methods observe the call the model asked for; `before`
/// decides what runs, `after` sees what ran. The `ToolCall` carries the current arguments in
/// `before` and the arguments that ran in `after`.
pub trait CallHooks: Send + Sync {
    /// Runs before the call. The returned `HookVerdict` decides whether and how the call runs.
    /// `parent` is the `parentToolCallId` of a nested call, and `None` for a model call. `cancel`
    /// is the run's token, so a hook that waits for an answer ends its wait when the run ends.
    fn before<'a>(
        &'a self,
        call: &'a ToolCall,
        parent: Option<&'a str>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, HookVerdict>;
    /// Runs after the call has produced `result`, whether the result came from the tool, a
    /// rewrite, or an answer or block verdict. The returned `AfterVerdict` may edit or replace the result.
    /// `cancel` is the run's token, as in `before`: a cancel ends the wait.
    fn after<'a>(
        &'a self,
        call: &'a ToolCall,
        parent: Option<&'a str>,
        result: &'a AgentToolResult,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, AfterVerdict>;
}

/// What a `StopHooks::turn_stopping` returns at a stop point.
#[derive(Debug, Clone, PartialEq)]
pub enum StopVerdict {
    /// The loop injects these messages and runs another step instead of stopping.
    Continue(Vec<Message>),
    /// The turn ends.
    Stop,
}

/// The view a `StopHooks::turn_stopping` reads at a stop point.
#[derive(Debug, Clone, Copy)]
pub struct StopView<'a> {
    /// The transcript at the stop point.
    pub messages: &'a [Message],
    /// Why the loop is about to stop.
    pub reason: StopReason,
    /// True when a stop hook already kept this run going once.
    pub stop_hook_active: bool,
    /// Where this run's prompt begins in `messages`: the length of the transcript before the prompt
    /// is added. A run that continues after a rebuild of the transcript (a compaction, a rewind) has
    /// no such point, and its value is 0: the whole transcript counts.
    pub prompt_start: usize,
}

/// A hook at the turn's stop points.
pub trait StopHooks: Send + Sync {
    /// Runs at each stop point. The returned `StopVerdict` decides whether the turn ends.
    /// `cancel` is the run's token: a cancel ends the wait and the turn stops.
    fn turn_stopping<'a>(
        &'a self,
        end: &'a StopView<'a>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, StopVerdict>;
}

/// What a `SessionHooks::prompt_submit` returns for one user prompt.
#[derive(Debug, Clone, PartialEq)]
pub enum PromptVerdict {
    /// The prompt is sent as typed.
    Pass,
    /// The prompt is sent with trusted hook-authored context prepended.
    Context(Arc<str>),
    /// The prompt is sent with its text replaced by this.
    Transform(String),
    /// The prompt is not sent and fails with this reason.
    Block(Arc<str>),
}

/// A hook around the session: when it starts, when the user submits a prompt, and when it ends.
pub trait SessionHooks: Send + Sync {
    /// Runs when the session starts, with the reason it started.
    fn session_start<'a>(&'a self, input: &'a SessionStartInput) -> BoxFuture<'a, ()>;
    /// The session is shutting down. Awaited, so a flush finishes before the child stops.
    fn session_end<'a>(&'a self, input: &'a SessionEndInput) -> BoxFuture<'a, ()>;
    /// Runs when the user submits a prompt. The returned `PromptVerdict` decides whether it is sent.
    fn prompt_submit<'a>(
        &'a self,
        input: &'a UserPromptSubmitInput,
    ) -> BoxFuture<'a, PromptVerdict>;
    /// Runs before the session moves in its tree. `None` leaves the move as it is.
    fn before_tree<'a>(
        &'a self,
        _input: &'a SessionBeforeTreeInput,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Option<TreeAnswer>> {
        Box::pin(async { None })
    }
    /// Runs before the user's shell command. `Some` stands in for the command's result; on `Err`
    /// the command is not run and the text is shown.
    fn user_bash<'a>(
        &'a self,
        _input: &'a UserBashInput,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Option<UserBashResult>, String>> {
        Box::pin(async { Ok(None) })
    }
}

/// What a `RequestHooks` returns for one model request.
#[derive(Debug, Clone, PartialEq)]
pub enum RequestVerdict {
    /// The request is sent as built.
    Pass,
    /// The request's messages are replaced by these. The system prompt stands.
    Messages(Vec<Message>),
    /// The system prompt is replaced, and the messages too when `messages` is Some.
    System {
        system_prompt: String,
        messages: Option<Vec<Message>>,
    },
}

/// A hook that shapes ONE model request. The result is sent to the model and never written to
/// the session or to compaction.
pub trait RequestHooks: Send + Sync {
    /// Runs with the request's messages. The returned `RequestVerdict` replaces them or passes.
    /// `cancel` is the run's token: the hook returns when it is cancelled, and the caller stops
    /// waiting on it at the same moment.
    fn context<'a>(
        &'a self,
        messages: &'a [Message],
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, RequestVerdict>;
    /// Runs with the request's messages and system prompt after `context`. The returned
    /// `RequestVerdict` replaces the system prompt, the messages, or both, or passes. `cancel` is
    /// the run's token, as in `context`.
    fn context_with_system<'a>(
        &'a self,
        messages: &'a [Message],
        system_prompt: &'a str,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, RequestVerdict>;
}

/// One turn's compiled hook list. `call` runs in order around every tool call, `stop` in
/// order at each stop point, and `session` in order at each session point.
#[derive(Default)]
pub struct Hooks {
    /// The call hooks for this turn, run in order.
    pub call: Arc<[Arc<dyn CallHooks>]>,
    /// The stop hooks for this turn, run in order.
    pub stop: Arc<[Arc<dyn StopHooks>]>,
    /// The session hooks, run in order.
    pub session: Arc<[Arc<dyn SessionHooks>]>,
    /// The request hooks, run in order on each model request. They shape a copy of the request,
    /// never the transcript.
    pub request: Arc<[Arc<dyn RequestHooks>]>,
}

/// The tool name a hook sees. `None` keeps the call's own name.
pub type ToolAlias = fn(&str) -> Option<&'static str>;

/// One dispatched input's merged result.
#[derive(Debug, Default)]
pub struct BusOutcome {
    /// The merged answer, or `None` when no hook answered.
    pub output: Option<HookOutput>,
    /// One line per hook that failed or answered something its event does not allow.
    pub failures: Vec<String>,
    /// How many hooks ran for this input.
    pub fired: usize,
}

/// One hook on the bus: the inputs it watches and the handler that runs for them.
pub struct BusEntry {
    pub group: MatcherGroup,
    pub handler: Arc<dyn Handler>,
}

/// The hooks compiled for one session. Entries run in the order they were added.
pub struct HookBus {
    session_id: Arc<str>,
    entries: Vec<BusEntry>,
    disabled: Arc<DisabledHooks>,
    alias: Option<ToolAlias>,
}

impl HookBus {
    pub fn new(session_id: impl Into<Arc<str>>) -> Self {
        Self {
            session_id: session_id.into(),
            entries: Vec::new(),
            disabled: Arc::default(),
            alias: None,
        }
    }

    /// Skips every entry whose handler name is disabled.
    pub fn with_disabled(mut self, disabled: Arc<DisabledHooks>) -> Self {
        self.disabled = disabled;
        self
    }

    /// Hooks see the tool name `alias` gives, where it gives one.
    pub fn with_alias(mut self, alias: ToolAlias) -> Self {
        self.alias = Some(alias);
        self
    }

    pub fn add(&mut self, group: MatcherGroup, handler: Arc<dyn Handler>) {
        self.entries.push(BusEntry { group, handler });
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn listens(&self, event: HookEvent) -> bool {
        self.entries.iter().any(|entry| entry.group.event == event)
    }

    /// Runs every matching hook for `input` in order and merges their answers. A hook that
    /// fails, or answers with a variant its event does not allow, adds one failure line.
    pub fn dispatch(&self, mut input: HookInput, cancel: &CancellationToken) -> BusOutcome {
        let event = input.event();
        self.present(&mut input);
        let matched: Vec<&BusEntry> = self
            .entries
            .iter()
            .filter(|entry| {
                entry.group.matches(&input) && !self.disabled.is_disabled(entry.handler.name())
            })
            .collect();
        let mut outcome = BusOutcome::default();
        if matched.is_empty() {
            return outcome;
        }
        let request = HookRequest {
            session_id: self.session_id.to_string(),
            input,
        };
        let mut answers = Vec::new();
        for entry in matched {
            outcome.fired += 1;
            let name = entry.handler.name();
            match entry.handler.handle_with(&request, cancel) {
                HandlerOutcome::NoOutput => {}
                HandlerOutcome::Failed { report } | HandlerOutcome::TimedOut { report } => {
                    outcome.failures.push(format!("{name}: {report}"));
                }
                HandlerOutcome::Output(output) if event.accepts(&output) => answers.push(*output),
                HandlerOutcome::Output(output) => outcome.failures.push(format!(
                    "{name}: answered {}, which {event:?} does not allow",
                    output.kind().name()
                )),
            }
        }
        outcome.output = merge(answers);
        outcome
    }

    /// Renames the call in place to the name the alias gives, where it gives one.
    fn present(&self, input: &mut HookInput) {
        if let Some(alias) = self.alias {
            match input {
                HookInput::PreToolUse(pre) => rename(&mut pre.tool_call, alias),
                HookInput::PostToolUse(post) => rename(&mut post.tool_call, alias),
                _ => {}
            }
        }
    }
}

fn rename(call: &mut ToolCall, alias: ToolAlias) {
    if let Some(name) = alias(&call.name) {
        call.name = name.to_owned();
    }
}

/// The first block wins. Otherwise the first rewrite wins. Otherwise the first transform wins.
/// Otherwise contexts join in hook order, then edits merge field by field, first value wins.
/// Otherwise the answer is a pass.
fn merge(answers: Vec<HookOutput>) -> Option<HookOutput> {
    let mut rewrite = None;
    let mut transform: Option<String> = None;
    let mut context = Vec::new();
    let mut edit: Option<ResultEdit> = None;
    let answered = !answers.is_empty();
    for answer in answers {
        match answer {
            HookOutput::Block { reason } => return Some(HookOutput::Block { reason }),
            HookOutput::Rewrite { arguments } => {
                rewrite.get_or_insert(arguments);
            }
            HookOutput::Transform { text } => {
                transform.get_or_insert(text);
            }
            HookOutput::Context { additional_context } if !additional_context.trim().is_empty() => {
                if !context
                    .iter()
                    .any(|value: &String| value == &additional_context)
                {
                    context.push(additional_context);
                }
            }
            HookOutput::Context { .. } => {}
            HookOutput::Edit(next) => {
                merge_edit(edit.get_or_insert_with(ResultEdit::default), next)
            }
            HookOutput::Pass {}
            | HookOutput::Messages { .. }
            | HookOutput::System { .. }
            | HookOutput::Tree(_)
            | HookOutput::BashResult(_) => {}
        }
    }
    if let Some(arguments) = rewrite {
        return Some(HookOutput::Rewrite { arguments });
    }
    if let Some(text) = transform {
        return Some(HookOutput::Transform { text });
    }
    if !context.is_empty() {
        return Some(HookOutput::Context {
            additional_context: context.join("\n"),
        });
    }
    if let Some(edit) = edit {
        return Some(HookOutput::Edit(edit));
    }
    answered.then(HookOutput::pass)
}

fn merge_edit(into: &mut ResultEdit, next: ResultEdit) {
    into.content = into.content.take().or(next.content);
    into.details = into.details.take().or(next.details);
    into.is_error = into.is_error.or(next.is_error);
}

/// Runs the bus on a blocking thread, so the runtime thread is not parked on a subprocess, and
/// reports each failure line to stderr.
async fn dispatch_blocking(
    bus: Arc<HookBus>,
    input: HookInput,
    cancel: &CancellationToken,
) -> BusOutcome {
    if cancel.is_cancelled() {
        return BusOutcome::default();
    }
    let cancel_thread = cancel.clone();
    // Owned, so a command handler's group carries the lane that ran the hook.
    let task = frank_proc::process_groups::spawn_blocking_owned(move || {
        bus.dispatch(input, &cancel_thread)
    });
    let outcome = tokio::select! {
        joined = task => match joined {
            Ok(outcome) => outcome,
            Err(error) => BusOutcome {
                failures: vec![format!("hook dispatch failed: {error}")],
                ..BusOutcome::default()
            },
        },
        () = cancel.cancelled() => return BusOutcome::default(),
    };
    for failure in &outcome.failures {
        eprintln!("{failure}");
    }
    outcome
}

/// The bus as the three seam traits.
struct FileHooks {
    bus: Arc<HookBus>,
}

impl CallHooks for FileHooks {
    fn before<'a>(
        &'a self,
        call: &'a ToolCall,
        parent: Option<&'a str>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, HookVerdict> {
        Box::pin(async move {
            if !self.bus.listens(HookEvent::PreToolUse) {
                return HookVerdict::Pass;
            }
            let input = HookInput::PreToolUse(PreToolUseInput {
                tool_call: call.clone(),
                parent_tool_call_id: parent.map(str::to_owned),
            });
            match dispatch_blocking(Arc::clone(&self.bus), input, cancel)
                .await
                .output
            {
                Some(HookOutput::Rewrite { arguments }) => HookVerdict::Rewrite(arguments),
                Some(HookOutput::Block { reason }) if reason.is_empty() => {
                    HookVerdict::Block("Tool execution was blocked".into())
                }
                Some(HookOutput::Block { reason }) => HookVerdict::Block(reason.into()),
                Some(HookOutput::Context { additional_context })
                    if !additional_context.trim().is_empty() =>
                {
                    HookVerdict::Context(additional_context.into())
                }
                _ => HookVerdict::Pass,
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
            if !self.bus.listens(HookEvent::PostToolUse) {
                return AfterVerdict::Pass;
            }
            let input = HookInput::PostToolUse(PostToolUseInput {
                tool_call: call.clone(),
                content: result.content.clone(),
                details: result.details.clone(),
                is_error: result.is_error,
                parent_tool_call_id: parent.map(str::to_owned),
            });
            match dispatch_blocking(Arc::clone(&self.bus), input, cancel)
                .await
                .output
            {
                Some(HookOutput::Edit(edit)) => AfterVerdict::Edit(edit),
                _ => AfterVerdict::Pass,
            }
        })
    }
}

impl StopHooks for FileHooks {
    fn turn_stopping<'a>(
        &'a self,
        end: &'a StopView<'a>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, StopVerdict> {
        Box::pin(async move {
            if !self.bus.listens(HookEvent::Stop) {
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
            match dispatch_blocking(Arc::clone(&self.bus), input, cancel)
                .await
                .output
            {
                Some(HookOutput::Block { reason }) => {
                    StopVerdict::Continue(vec![Message::User(UserMessage {
                        content: UserMessageContent::Text(reason),
                        timestamp: frank_types::now_ms(),
                    })])
                }
                _ => StopVerdict::Stop,
            }
        })
    }
}

impl SessionHooks for FileHooks {
    fn session_start<'a>(&'a self, input: &'a SessionStartInput) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.bus.listens(HookEvent::SessionStart) {
                dispatch_blocking(
                    Arc::clone(&self.bus),
                    HookInput::SessionStart(input.clone()),
                    &CancellationToken::new(),
                )
                .await;
            }
        })
    }

    fn session_end<'a>(&'a self, input: &'a SessionEndInput) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.bus.listens(HookEvent::SessionEnd) {
                dispatch_blocking(
                    Arc::clone(&self.bus),
                    HookInput::SessionEnd(input.clone()),
                    &CancellationToken::new(),
                )
                .await;
            }
        })
    }

    fn prompt_submit<'a>(
        &'a self,
        input: &'a UserPromptSubmitInput,
    ) -> BoxFuture<'a, PromptVerdict> {
        Box::pin(async move {
            if !self.bus.listens(HookEvent::UserPromptSubmit) {
                return PromptVerdict::Pass;
            }
            let input = HookInput::UserPromptSubmit(input.clone());
            match dispatch_blocking(Arc::clone(&self.bus), input, &CancellationToken::new())
                .await
                .output
            {
                Some(HookOutput::Block { reason }) => PromptVerdict::Block(reason.into()),
                Some(HookOutput::Context { additional_context }) => {
                    PromptVerdict::Context(additional_context.into())
                }
                Some(HookOutput::Transform { text }) => PromptVerdict::Transform(text),
                _ => PromptVerdict::Pass,
            }
        })
    }
}

/// The three seam lists over one bus. An empty bus yields `Hooks::default()`.
pub fn file_hooks(bus: Arc<HookBus>) -> Hooks {
    if bus.is_empty() {
        return Hooks::default();
    }
    let hooks = Arc::new(FileHooks { bus });
    Hooks {
        call: Arc::from([Arc::clone(&hooks) as Arc<dyn CallHooks>]),
        stop: Arc::from([Arc::clone(&hooks) as Arc<dyn StopHooks>]),
        session: Arc::from([hooks as Arc<dyn SessionHooks>]),
        ..Default::default()
    }
}

/// The `custom_type` of a finish-check message; the cap counts these in the prompt's cycle.
pub const FINISH_CHECK_TYPE: &str = "finish-check";

/// The stop hook that sends the finish check: one message asking the model to compare its work
/// against the task's literal requirements, capped per prompt by `max`.
struct FinishCheck {
    text: String,
    max: usize,
}

impl StopHooks for FinishCheck {
    fn turn_stopping<'a>(
        &'a self,
        end: &'a StopView<'a>,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, StopVerdict> {
        Box::pin(async move {
            // Only the normal stop. An error, an abort, a refusal or a tool-use stop gets no check.
            if end.reason != StopReason::Stop {
                return StopVerdict::Stop;
            }
            let sent = end.messages[end.prompt_start..]
                .iter()
                .filter(|message| {
                    matches!(message, Message::Custom(custom) if custom.custom_type == FINISH_CHECK_TYPE)
                })
                .count();
            if sent >= self.max {
                return StopVerdict::Stop;
            }
            StopVerdict::Continue(vec![Message::Custom(CustomMessage {
                custom_type: FINISH_CHECK_TYPE.to_owned(),
                content: UserMessageContent::Text(self.text.clone()),
                display: true,
                details: Some(serde_json::json!({"origin": "frank-harness", "customType": FINISH_CHECK_TYPE})),
                timestamp: now_ms(),
            })])
        })
    }
}

/// The stop hooks that run the finish check with `text`, at most `max` times per prompt.
pub fn finish_check(text: &str, max: usize) -> Hooks {
    Hooks {
        stop: Arc::from([Arc::new(FinishCheck {
            text: text.to_owned(),
            max,
        }) as Arc<dyn StopHooks>]),
        ..Hooks::default()
    }
}

/// The request copy the model sees for `context`, shaped by `hooks.request`. Returns `None` when
/// no request hook is registered, before any clone. Otherwise the context is cloned once and:
/// phase 1 runs each hook's `context` in order, and a `Messages` verdict replaces the messages;
/// phase 2 runs each hook's `context_with_system` in order on the phase-1 messages and the current
/// system prompt (`""` when none), where `System` replaces the system prompt and, when it carries
/// messages, the messages too, and `Messages` replaces the messages; `Pass` changes nothing.
/// The caller streams the copy and never writes it to the session or to compaction. A cancelled
/// `cancel` returns `None` before the next hook runs, and ends a hook still pending: the select
/// stops the wait even when a hook ignores its token.
pub async fn shape_request(
    hooks: &Hooks,
    context: &Context,
    cancel: &CancellationToken,
) -> Option<Context> {
    if hooks.request.is_empty() {
        return None;
    }
    let mut shaped = context.clone();
    for hook in hooks.request.iter() {
        if cancel.is_cancelled() {
            return None;
        }
        let verdict = tokio::select! {
            verdict = hook.context(&shaped.messages, cancel) => verdict,
            () = cancel.cancelled() => return None,
        };
        if let RequestVerdict::Messages(messages) = verdict {
            shaped.messages = messages;
        }
    }
    for hook in hooks.request.iter() {
        if cancel.is_cancelled() {
            return None;
        }
        let verdict = tokio::select! {
            verdict = hook.context_with_system(
                &shaped.messages,
                shaped.system_prompt.as_deref().unwrap_or(""),
                cancel,
            ) => verdict,
            () = cancel.cancelled() => return None,
        };
        match verdict {
            RequestVerdict::Pass => {}
            RequestVerdict::Messages(messages) => shaped.messages = messages,
            RequestVerdict::System {
                system_prompt,
                messages,
            } => {
                shaped.system_prompt = Some(system_prompt);
                if let Some(messages) = messages {
                    shaped.messages = messages;
                }
            }
        }
    }
    Some(shaped)
}

