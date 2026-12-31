//! The agent loop (L2): model turns and tool calls until the model stops asking for tools and
//! no steering or follow-up message is pending.
//!
//! The stream writes into a snapshot of the context rather than the context itself, so the
//! partial reply is not kept in the transcript until it ends; and steering and follow-up are
//! synchronous polls.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::task::Poll;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use frank_ai::cache::CachePrefix;
use frank_ai::loop_guard::{Feed, LoopGuard, LoopGuardConfig, loop_message};
use frank_ai::retry::{ProviderError, RetryPolicy, delay_before};
use frank_ai::transform::replay_key;
use frank_types::FailureCode;
use frank_types::Fnv1a32;
use frank_types::Outcome;
use frank_types::now_ms;
use frank_types::{transient_code, transient_wording};
use frank_types::{
    AgentEvent, AssistantContent, AssistantMessage, AssistantMessageEvent, BriefEdit, Context,
    CustomMessage, JsonObject, Ledger, Message, Purpose, StopReason, TextContent, ThinkingLevel,
    Tool, ToolCall, ToolResultMessage, Usage, UserContent, UserMessage, UserMessageContent,
};
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

use crate::agent::{ModelRef, StreamReach, StreamRule};
use crate::hooks::{AfterVerdict, HookVerdict, Hooks, StopVerdict, StopView, shape_request};
use crate::large_output::{
    OutputBudget, guard,
};
use crate::offered_definitions::{offered_definitions, strip_intent};
use crate::repeat_chain::{RepeatChain, repeat_reminders};
use crate::rule_scan::{Reach, RuleScan};
use crate::secrets::Secrets;
use crate::stream::{OutageWait, StreamFn};
use frank_tool_trait::budget::Budget;
use frank_tool_trait::types::{
    AgentTool, AgentToolResult, BoxFuture, CallSignals, InterruptMode, ToolPolicy, ToolUpdate,
};

/// The model and reasoning level a request takes. A change the owner stages while a run streams
/// (`Agent::set_next_request`) reaches the next request boundary; no request in flight changes.
#[derive(Clone)]
pub struct RequestSettings {
    pub model: ModelRef,
    pub thinking_level: ThinkingLevel,
    /// Runs once these settings take effect, before the request they reach is built, so state that must change with the model (the route a request goes to) changes at the same boundary.
    pub on_apply: Option<Rc<dyn Fn()>>,
}

/// What the loop runs with. Each request rebuilds `context.tools` from `tools` and `offered`.
pub struct AgentLoopConfig<'a> {
    pub provider: &'a dyn StreamFn,
    pub tools: &'a [Box<dyn AgentTool>],
    /// The definitions the request offers, when the caller holds a stored list; `None` offers the
    /// held tools that are offered.
    pub offered: Option<&'a [Tool]>,
    pub tool_policy: &'a ToolPolicy,
    /// Maps the name a model sends to the tool's own name where the name is an alias.
    pub tool_alias: Option<crate::hooks::ToolAlias>,
    /// The reasoning level each model call requests. Read when a call starts, so a change made
    /// while the run is in progress applies from the next call. A call's retries keep the
    /// level it started with, unless a model staged during a wait replaces it; each change records a
    /// new `request_envelope`.
    pub thinking_level: &'a Cell<ThinkingLevel>,
    /// The bounded retry the loop applies to a model call that failed before any content.
    pub retry: RetryPolicy,
    /// How often an account's Retry-After hold is re-announced as a retry; `None` announces it
    /// once.
    pub hold_tick: Option<Duration>,
    /// The guard every attempt's stream runs through, and the attempts a looped turn gets before
    /// it fails closed. The caller resolves the `loop.guard*` settings and the model's level.
    pub loop_guard: LoopGuardConfig,
    /// The turn sent after a reply a dropped stream cut short, asking the model to go on from the
    /// text already shown. The caller supplies it, so this crate carries no prompt text.
    pub continuation_prompt: &'a str,
    /// The result text a call cancelled with its run carries. The caller supplies it, so this
    /// crate carries no user-facing text.
    pub aborted: &'a str,
    /// The events of the nested calls a running tool sent. The loop emits them while that tool runs.
    pub nested: &'a RefCell<UnboundedReceiver<AgentEvent>>,
    /// Polled before each model call. Messages returned are added before that call.
    pub get_steering_messages: &'a mut dyn FnMut() -> Vec<Message>,
    /// Whether a steering message is queued, asked while tool calls run. It never drains, so the
    /// message still reaches the next request.
    pub steering_queued: &'a dyn Fn() -> bool,
    /// Whether the steering message the next drain takes was sent forced (`Agent::steer_now`).
    /// Peeked like `steering_queued`. A forced message also reaches a call with a side effect in
    /// every interrupt mode.
    pub steering_forced: &'a dyn Fn() -> bool,
    /// Drains the brief edits queued by `Agent::amend_brief`. Applied before the next model request,
    /// so a running child sees the corrected brief.
    pub take_brief_edits: &'a mut dyn FnMut() -> Vec<BriefEdit>,
    /// Drains the model and level staged during the run. Taken at each request boundary, after the
    /// cancel check, so the request that is built next uses them, and by a call's wait once `staged`
    /// wakes it. The run's refresh runs first, so a settings change that switches the serving provider
    /// off is staged before the take.
    pub take_request_settings: &'a dyn Fn() -> Option<RequestSettings>,
    /// Woken when a model is staged for the run while a call waits (a retry, a 429 hold, an outage
    /// wait). The wait takes it, so the call's next send goes to that model.
    pub staged: &'a tokio::sync::Notify,
    /// The hooks each tool call and the stop point run through. Empty when the session
    /// registered none.
    pub hooks: &'a Hooks,
    /// The session's last request prefix. The loop compares each request against it, reports the
    /// event, then stores the new prefix. Cleared when the session's context is reset.
    pub cache_prefix: &'a RefCell<Option<CachePrefix>>,
    /// The model the session's requests name. A cache is per model, so the loop keys the prefix on it.
    pub model: &'a RefCell<ModelRef>,
    /// The run's spending limits. The loop takes from it before each model request and each tool
    /// call, so a limit holds inside one batch.
    pub budget: Budget,
    /// Secret obfuscation. Every message the loop puts in the transcript is masked through it, and
    /// a placeholder in a tool call's arguments is restored before the tool runs. `None` masks
    /// nothing.
    pub secrets: Option<&'a Secrets>,
    /// Rules checked against the reply text as it streams, and rules fired by a run of tool calls;
    /// each text rule fires at most once per run.
    pub stream_rules: &'a [StreamRule],
    /// Each stream rule's `Reach`, parallel to `stream_rules`.
    pub(crate) stream_reaches: &'a [std::sync::OnceLock<Reach>],
    /// Set by the session owner when it drops the last assistant reply from the run.
    pub reply_omitted: &'a Cell<bool>,
    /// Asked after each tool batch that the run goes on from, before the steering drain, with the
    /// context as it stands. True ends the run with the next request unsent, so the owner can
    /// compact and run on. The owner supplies it, so this crate carries no compaction policy.
    pub context_due: &'a dyn Fn(&[Message]) -> bool,
    /// Awaited directly before each model request, so the owner can keep the next request from
    /// being sent. It sits after the pending messages, brief edits and reminders are appended:
    /// everything the turn owns is in the transcript at that point, so a turn dropped while parked
    /// here loses no steer or edit. A cancel ends the wait and the run ends aborted, unsent.
    /// `None` holds nothing.
    pub request_hold: Option<&'a dyn Fn() -> BoxFuture<'static, ()>>,
    /// Awaited before each request, before tools run, and after a batch's results are all appended,
    /// so the owner can have the transcript on disk; the loop's thread is free meanwhile. Never
    /// between a batch's results: a forced stop while parked there loses the ones not yet appended.
    /// A cancel does not cut the wait short. `None` waits for nothing.
    pub persisted: Option<&'a dyn Fn() -> BoxFuture<'static, ()>>,
    /// Awaited after a reply and its tool results, before the steering drain that could end the
    /// run, so a background job that has ended is read and drained first. A cancel ends the wait.
    /// `None` waits for nothing.
    pub job_reads: Option<&'a dyn Fn() -> BoxFuture<'static, ()>>,
    /// Asked before a batch of tool calls runs and before each model request, with the context as it
    /// stands. `Some` gives the token budget a tool result is checked against before it is appended,
    /// and the context figure the model is reminded of; `None` withholds nothing and reminds of nothing.
    pub output_budget: &'a dyn Fn(&[Message]) -> Option<OutputBudget>,
    /// Where a call waits for its provider once the retry policy is spent on a dropped network, for at most
    /// `retry.outage_wait_secs`. `None` waits nowhere: the call ends with its error.
    pub outage_wait: Option<&'a dyn OutageWait>,
    /// Whether the request event carries the full message list. Off, it carries the system prompt
    /// and tools with an empty list.
    pub record_request_context: bool,
    /// How replies with no valid tool call are counted and nudged.
    pub bad_reply: BadReplyPolicy,
}

/// How the loop treats replies with no valid tool call. `cap` is the consecutive count that stops the
/// run; 0 turns the cap off. `nudge` sends one reminder for a reply with no call, while the cap allows.
/// `pause_cap` is how many paused replies in a row are sent back to the provider to go on; 0 sends none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BadReplyPolicy {
    pub cap: usize,
    pub nudge: bool,
    pub pause_cap: usize,
}

/// The custom type of the notice a run shows when a reply is still paused at `pause_cap`.
pub const PAUSE_NOTICE_TYPE: &str = "pause-limit";

/// The reason a run's error message names when it stops at the bad-reply cap.
pub const CONSECUTIVE_BAD_REPLIES: &str = "consecutive_bad_replies";

/// The reminder a reply with no tool call gets when the nudge is on.
const NUDGE_REMINDER: &str = "Your last reply made no tool call, so nothing ran. Make the next step a tool call.";

/// The custom type of the context figure reminder, which tells the model how full its context is.
const CONTEXT_FIGURE_TYPE: &str = "context_figure";

/// Whether the request offers the `new_context` tool, which the figure names once the use is high.
fn new_context_offered(config: &AgentLoopConfig<'_>) -> bool {
    offered_definitions(config.tools, config.offered)
        .iter()
        .any(|tool| tool.name == "new_context")
}

/// Adds `prompts` to `context` and runs the loop until it ends. `emit` receives every event in
/// order. Returns `Err` only when a model call cannot start; `AgentEnd` is emitted either way.
/// `open_calls` are calls of the context's last reply that no result answers. They run before the first
/// model request as the calls of a live reply do, so a queued message ends a wait among them and a cancel
/// ends each at once. They take nothing from the budget, since the reply that made them already did.
pub async fn agent_loop(
    open_calls: Vec<ToolCall>,
    mut prompts: Vec<Message>,
    context: &mut Context,
    config: &mut AgentLoopConfig<'_>,
    cancel: &CancellationToken,
    emit: &mut dyn FnMut(AgentEvent),
) -> Result<()> {
    let events = Events {
        sink: RefCell::new(emit),
        secrets: config.secrets,
        nested: Some(config.nested),
    };
    let start = context.messages.len();
    // Without this, the first push reserves four slots (Rust's minimum non-zero capacity).
    context.messages.reserve_exact(prompts.len() + open_calls.len());
    events.emit(AgentEvent::AgentStart);
    events.emit(AgentEvent::TurnStart);
    if !open_calls.is_empty() {
        // The results of the reply's other calls go first and reach the disk before the open calls run:
        // one of those can wait for hours, and a restart meanwhile must find these answered.
        let (results, rest): (Vec<Message>, Vec<Message>) = prompts
            .into_iter()
            .partition(|message| matches!(message, Message::ToolResult(_)));
        prompts = rest;
        for message in results {
            append(message, context, &events);
        }
        if let Some(persisted) = config.persisted {
            persisted().await;
        }
        let calls: Vec<&ToolCall> = open_calls.iter().collect();
        execute_tool_calls(&calls, context, config, cancel, &events).await;
        if let Some(persisted) = config.persisted {
            persisted().await;
        }
    }
    for message in prompts {
        append(message, context, &events);
    }
    run_to_end(start, start, context, config, cancel, &events).await
}

/// Runs the loop on the messages already in `context`. The last message must not be an
/// assistant message: the next step is the model's reply, not a second one.
pub async fn agent_loop_continue(
    context: &mut Context,
    config: &mut AgentLoopConfig<'_>,
    cancel: &CancellationToken,
    emit: &mut dyn FnMut(AgentEvent),
) -> Result<()> {
    match context.messages.last() {
        None => bail!("Cannot continue: no messages in context"),
        Some(Message::Assistant(_)) => bail!("Cannot continue from message role: assistant"),
        Some(_) => {}
    }
    let events = Events {
        sink: RefCell::new(emit),
        secrets: config.secrets,
        nested: Some(config.nested),
    };
    let start = context.messages.len();
    events.emit(AgentEvent::AgentStart);
    events.emit(AgentEvent::TurnStart);
    // A compaction or rewind may have rebuilt the transcript, so the run's prompt is not findable in
    // it. The stop view then starts at the transcript's beginning: a hook sees more reads and
    // summaries, never fewer.
    run_to_end(start, 0, context, config, cancel, &events).await
}

/// The event sink. The parallel path's futures share it, so it sits behind a `RefCell`; no
/// borrow is held across an await.
struct Events<'s> {
    sink: RefCell<&'s mut dyn FnMut(AgentEvent)>,
    secrets: Option<&'s Secrets>,
    /// The nested calls' events a running tool's `forward_nested` emits. `None` emits none.
    nested: Option<&'s RefCell<UnboundedReceiver<AgentEvent>>>,
}

impl Events<'_> {
    fn emit(&self, mut event: AgentEvent) {
        // Every event leaves the loop here, so a reply's provider error text is masked on the way out.
        // `Secrets::obfuscate_message` does not mask a reply, so this is where its error text is masked.
        if let Some(secrets) = self.secrets {
            match &mut event {
                AgentEvent::MessageStart { message } | AgentEvent::MessageEnd { message } => {
                    if let Message::Assistant(reply) = message {
                        mask_reply_error(secrets, reply);
                    }
                }
                AgentEvent::TurnEnd { message, .. } => mask_reply_error(secrets, message),
                AgentEvent::RetryScheduled { error_message, .. } => {
                    *error_message = secrets.obfuscate(error_message);
                }
                AgentEvent::RetryFinished {
                    final_error: Some(error),
                    ..
                } => *error = secrets.obfuscate(error),
                AgentEvent::AgentEnd { messages } => {
                    for message in messages {
                        if let Message::Assistant(reply) = message {
                            mask_reply_error(secrets, reply);
                        }
                    }
                }
                _ => {}
            }
        }
        let mut sink = self.sink.borrow_mut();
        (*sink)(event);
    }

    /// The message as the transcript keeps it: with every secret replaced by its placeholder.
    fn masked(&self, mut message: Message) -> Message {
        if let Some(secrets) = self.secrets {
            secrets.obfuscate_message(&mut message);
        }
        message
    }
}

async fn run_to_end(
    start: usize,
    prompt_start: usize,
    context: &mut Context,
    config: &mut AgentLoopConfig<'_>,
    cancel: &CancellationToken,
    events: &Events<'_>,
) -> Result<()> {
    let result = run_loop(prompt_start, context, config, cancel, events).await;
    events.emit(AgentEvent::AgentEnd {
        messages: context.messages[start..].to_vec(),
    });
    result
}

/// The aborted reply of a request that was not sent: empty, on the model the request would have gone to.
fn unsent_aborted(config: &AgentLoopConfig<'_>) -> AssistantMessage {
    let model = config.model.borrow();
    AssistantMessage {
        content: Vec::new(),
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        response_model: None,
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::Aborted,
        error_message: Some("Request aborted".to_owned()),
        timestamp: now_ms(),
        duration_ms: None,
        thinking_level: None,
        web_sources: Vec::new(),
        paused_blocks: Vec::new(),
        replay_key: None,
    }
}

/// Ends a cancelled run whose next request was not sent, with its one aborted reply.
fn end_unsent_aborted(context: &mut Context, config: &AgentLoopConfig<'_>, events: &Events<'_>) {
    let reply = unsent_aborted(config);
    finish_call(
        reply.clone(),
        false,
        config.thinking_level.get(),
        context,
        events,
    );
    events.emit(AgentEvent::TurnEnd {
        message: reply,
        tool_results: Vec::new(),
    });
}

async fn run_loop(
    prompt_start: usize,
    context: &mut Context,
    config: &mut AgentLoopConfig<'_>,
    cancel: &CancellationToken,
    events: &Events<'_>,
) -> Result<()> {
    let mut first_turn = true;
    let mut stop_hook_active = false;
    let mut pending = if cancel.is_cancelled() { Vec::new() } else { (config.get_steering_messages)() };
    // Brief edits taken but not yet applied. A queued edit is pending work like a steering message.
    let mut edits: Vec<BriefEdit> = Vec::new();
    let mut chain = RepeatChain::default();
    let mut fired = vec![false; config.stream_rules.len()];
    // The tool calls each tool-run rule has counted this run, parallel to `stream_rules`.
    let mut tool_counts = vec![0usize; config.stream_rules.len()];
    let mut consecutive_bad_replies = 0usize;
    // Paused replies sent back in a row. Above 0, the next request goes on from a paused reply.
    let mut consecutive_pauses = 0usize;
    // The context tenth the model was last told this run. The figure rides a request only when the use has moved to another tenth.
    let mut figure_tenth: Option<u64> = None;
    loop {
        let mut has_more_tool_calls = true;
        let mut reminders = Vec::new();
        while has_more_tool_calls || !pending.is_empty() || !edits.is_empty() {
            if !config.budget.take_request() {
                // An edit drained after the last tool batch is applied (and journaled) here, so the
                // refused round does not drop it. A steer or child result already taken off the queue
                // is the same kind of pending work: get_steering_messages has the only copy, so writing
                // it here is what keeps it.
                for message in std::mem::take(&mut pending) {
                    append(message, context, events);
                }
                for edit in std::mem::take(&mut edits) {
                    apply_brief_edit(edit, context, events, config.cache_prefix);
                }
                return Ok(());
            }
            if first_turn {
                first_turn = false;
            } else {
                events.emit(AgentEvent::TurnStart);
            }
            // Messages from outside the loop start a new context, and repetition across one is not
            // a loop.
            if !pending.is_empty() {
                chain.reset();
            }
            for message in std::mem::take(&mut pending) {
                append(message, context, events);
            }
            // Taken here too, so an edit queued while a reply streams reaches the next request. A request
            // that goes on from a paused reply must end with that reply, so an edit waits for the one after.
            if consecutive_pauses == 0 {
                edits.extend((config.take_brief_edits)());
            }
            for edit in std::mem::take(&mut edits) {
                apply_brief_edit(edit, context, events, config.cache_prefix);
            }
            // A cancelled run sends no request. Its one aborted reply is written here, so the
            // provider is not asked to answer a cancelled request, and the transcript holds one
            // aborted turn.
            if cancel.is_cancelled() {
                end_unsent_aborted(context, config, events);
                return Ok(());
            }
            apply_staged(config);
            // Repeat reminders from the batch before ride on this request.
            for message in std::mem::take(&mut reminders) {
                append(message, context, events);
            }
            // The context figure rides after them: on the run's first request, then each time the use moves to
            // another tenth of the window. Nothing when the window is unknown, and nothing on a request that goes
            // on from a paused reply, which must end with that reply.
            if consecutive_pauses == 0
                && let Some(budget) = (config.output_budget)(&context.messages)
                && let Some(percent) = budget
                    .used_tokens
                    .saturating_mul(100)
                    .checked_div(budget.window_tokens)
                && figure_tenth != Some(percent / 10)
            {
                figure_tenth = Some(percent / 10);
                let mut text = format!(
                    "Context: {} of {} tokens used ({percent}%).",
                    budget.used_tokens, budget.window_tokens
                );
                if percent >= 70 && new_context_offered(config) {
                    text.push_str(
                        " new_context can continue in a fresh context from a handoff summary.",
                    );
                }
                append(
                    Message::Custom(CustomMessage {
                        custom_type: CONTEXT_FIGURE_TYPE.to_owned(),
                        content: UserMessageContent::Text(text),
                        display: false,
                        details: Some(
                            serde_json::json!({"origin": "frank-harness", "customType": CONTEXT_FIGURE_TYPE}),
                        ),
                        timestamp: now_ms(),
                    }),
                    context,
                    events,
                );
            }

            if !await_request_hold(config, cancel).await {
                end_unsent_aborted(context, config, events);
                return Ok(());
            }
            if let Some(persisted) = config.persisted {
                persisted().await;
                // A cancel that landed during the write wait still sends no request.
                if cancel.is_cancelled() {
                    end_unsent_aborted(context, config, events);
                    return Ok(());
                }
            }
            // A model staged during the holds above is the one this request goes to: the envelope the
            // call records next names it.
            apply_staged(config);

            let mut hit = None;
            let message =
                stream_assistant_response(context, config, cancel, events, &fired, &mut hit)
                    .await?;
            // A rule hit cut this reply short. Its reminder is held and rides the next request below.
            let rule_reminder = hit.take().map(|(rule, reminder)| {
                fired[rule] = true;
                Message::Custom(CustomMessage {
                    custom_type: frank_types::RULE_INTERRUPT_TYPE.to_owned(),
                    content: UserMessageContent::Text(reminder),
                    display: true,
                    details: Some(serde_json::json!({"origin": "frank-harness", "customType": frank_types::RULE_INTERRUPT_TYPE, "reason": "rule_violation"})),
                    timestamp: now_ms(),
                })
            });
            if message
                .content
                .iter()
                .any(|block| matches!(block, AssistantContent::Text(text) if !text.text.trim().is_empty()))
            {
                for (index, rule) in config.stream_rules.iter().enumerate() {
                    if rule.reach == StreamReach::Opening {
                        fired[index] = true;
                    }
                }
            }
            if matches!(
                message.stop_reason,
                StopReason::Error | StopReason::Aborted | StopReason::Refusal
            ) {
                events.emit(AgentEvent::TurnEnd {
                    message,
                    tool_results: Vec::new(),
                });
                return Ok(());
            }

            let calls: Vec<&ToolCall> = message
                .content
                .iter()
                .filter_map(|block| match block {
                    AssistantContent::ToolCall(call) => Some(&**call),
                    _ => None,
                })
                .collect();
            // The owner dropped this reply from the run, so no steer, follow-up or stop hook may send a request over it.
            if calls.is_empty() && config.reply_omitted.get() {
                events.emit(AgentEvent::TurnEnd {
                    message,
                    tool_results: Vec::new(),
                });
                return Ok(());
            }
            // The provider paused the reply: the next request sends it back as the last message, with
            // nothing added, and the provider goes on from it.
            let paused = calls.is_empty() && message.stop_reason == StopReason::Pause;
            if paused && consecutive_pauses < config.bad_reply.pause_cap {
                consecutive_pauses += 1;
                has_more_tool_calls = true;
                events.emit(AgentEvent::TurnEnd {
                    message,
                    tool_results: Vec::new(),
                });
                continue;
            }
            consecutive_pauses = 0;
            let mut refused = 0;
            let mut valid = 0;
            let mut tool_run_hit: Vec<String> = Vec::new();
            let finalized = if calls.is_empty() {
                Vec::new()
            } else if message.stop_reason == StopReason::Length {
                fail_truncated(&calls, config.tools, config.tool_alias, context, events)
            } else {
                let (allowed, over) = config.budget.take_tool_calls(calls.len());
                refused = over;
                let (run, unrun) = calls.split_at(allowed);
                if let Some(persisted) = config.persisted {
                    persisted().await;
                }
                let (mut finalized, ran) =
                    execute_tool_calls(run, context, config, cancel, events).await;
                valid = ran;
                tool_run_hit = fire_tool_run(
                    config.stream_rules,
                    &mut tool_counts,
                    config.tools,
                    config.tool_alias,
                    run,
                );
                finalized.extend(refuse(
                    unrun,
                    config.tools,
                    config.tool_alias,
                    config.budget.unexecuted(),
                    context,
                    events,
                ));
                if let Some(persisted) = config.persisted {
                    persisted().await;
                }
                finalized
            };
            let terminate = !finalized.is_empty() && finalized.iter().all(|f| f.terminate);
            has_more_tool_calls = !calls.is_empty() && !terminate;
            // Each path above returns one result per call, in call order.
            let results = finalized.iter().map(|f| &f.message);
            reminders = repeat_reminders(&calls, results, &mut chain, config.tool_policy, config.tools, config.tool_alias)
                .into_iter()
                .map(|text| {
                    Message::User(UserMessage {
                        content: UserMessageContent::Text(text),
                        timestamp: now_ms(),
                    })
                })
                .collect();
            // A tool-run rule fires on the calls that were just made: its reminder rides the next
            // request as the text rules' interrupt does, and the model answers again. A batch whose
            // calls end the run takes no reminder, since the run sends no request after it.
            for reminder in tool_run_hit.iter().filter(|_| !terminate) {
                reminders.push(Message::Custom(CustomMessage {
                    custom_type: frank_types::RULE_INTERRUPT_TYPE.to_owned(),
                    content: UserMessageContent::Text(reminder.clone()),
                    display: true,
                    details: Some(serde_json::json!({"origin": "frank-harness", "customType": frank_types::RULE_INTERRUPT_TYPE, "reason": "rule_violation"})),
                    timestamp: now_ms(),
                }));
                has_more_tool_calls = true;
            }
            // A text rule hit on this reply rides the next request as a tool-run reminder does: the
            // reply is answered again so the model can comply. A batch whose calls end the run takes
            // no reminder, since the run sends no request after it.
            let rule_fired = rule_reminder.is_some();
            if let Some(reminder) = rule_reminder.filter(|_| !terminate) {
                reminders.push(reminder);
                has_more_tool_calls = true;
            }
            // A reply with no valid call is bad, and a valid call resets the count. The loop goes on
            // after a bad reply only when it has a call to answer or the nudge is on. The nudge is on only
            // with a cap (runtime.rs), so a no-call reply is bounded by it; with the cap at 0 and no nudge,
            // a reply with no call ends the run.
            consecutive_bad_replies = if valid == 0 {
                consecutive_bad_replies + 1
            } else {
                0
            };
            // A reply still paused at the cap ends the turn, so it takes no nudge.
            let nudge = config.bad_reply.nudge && !paused;
            let continues = !calls.is_empty() || nudge;
            let capped = config.bad_reply.cap > 0
                && continues
                && consecutive_bad_replies >= config.bad_reply.cap;
            let nudged = calls.is_empty() && nudge && !capped && !rule_fired;
            if nudged {
                reminders.push(Message::User(UserMessage {
                    content: UserMessageContent::Text(NUDGE_REMINDER.to_owned()),
                    timestamp: now_ms(),
                }));
                has_more_tool_calls = true;
            }
            let final_reply = calls.is_empty();
            let tool_results: Vec<ToolResultMessage> =
                finalized.into_iter().map(|f| f.message).collect();
            events.emit(AgentEvent::TurnEnd {
                message,
                tool_results,
            });
            edits.extend((config.take_brief_edits)());
            // A reply with no call ends the model's turn. An edit that arrived while it streamed is
            // applied here, as the refused and capped exits below apply theirs, so no request starts from
            // that assistant reply. The next request comes only from a continuation (a steer, a follow-up or a
            // stop hook), which the outer loop starts with a user message.
            if final_reply {
                for edit in std::mem::take(&mut edits) {
                    apply_brief_edit(edit, context, events, config.cache_prefix);
                }
            }
            if paused {
                // Left out of the run's returned messages, so they still end in the reply.
                let notice = events.masked(Message::Custom(CustomMessage {
                        custom_type: PAUSE_NOTICE_TYPE.to_owned(),
                        content: UserMessageContent::Text(format!(
                            "The provider paused the turn again after {} continuations, so Frank stopped. Send another prompt to go on.",
                            config.bad_reply.pause_cap
                        )),
                        display: true,
                        details: Some(serde_json::json!({"origin": "frank-harness", "customType": PAUSE_NOTICE_TYPE})),
                        timestamp: now_ms(),
                }));
                events.emit(AgentEvent::MessageStart {
                    message: notice.clone(),
                });
                events.emit(AgentEvent::MessageEnd { message: notice });
            }
            if capped {
                // The run's last message is an error reply that names the reason, as a failed run ends.
                let reply = {
                    let model = config.model.borrow();
                    AssistantMessage {
                        content: Vec::new(),
                        api: model.api.clone(),
                        provider: model.provider.clone(),
                        model: model.id.clone(),
                        response_model: None,
                        response_id: None,
                        usage: Usage::default(),
                        stop_reason: StopReason::Error,
                        error_message: Some(format!(
                            "{CONSECUTIVE_BAD_REPLIES}: {} replies in a row had no valid tool call, so the run stopped",
                            config.bad_reply.cap
                        )),
                        timestamp: now_ms(),
                        duration_ms: None,
                        thinking_level: None,
                        web_sources: Vec::new(),
                        paused_blocks: Vec::new(),
                        replay_key: None,
                    }
                };
                finish_call(
                    reply.clone(),
                    false,
                    config.thinking_level.get(),
                    context,
                    events,
                );
                events.emit(AgentEvent::TurnEnd {
                    message: reply,
                    tool_results: Vec::new(),
                });
            }
            if refused > 0 || capped {
                // An edit queued during a refused batch is applied and journaled here, since the run ends.
                for edit in std::mem::take(&mut edits) {
                    apply_brief_edit(edit, context, events, config.cache_prefix);
                }
                return Ok(());
            }
            // The context check sits before the drain, so queued steering stays queued for the
            // continuation. It asks only where the run goes on, and not after a paused or final
            // assistant reply, which the continuation cannot start from.
            if has_more_tool_calls
                && !cancel.is_cancelled()
                && (!reminders.is_empty()
                    || !matches!(context.messages.last(), Some(Message::Assistant(_))))
                && (config.context_due)(&context.messages)
            {
                for message in reminders {
                    append(message, context, events);
                }
                for edit in std::mem::take(&mut edits) {
                    apply_brief_edit(edit, context, events, config.cache_prefix);
                }
                return Ok(());
            }
            if let Some(job_reads) = config.job_reads {
                tokio::select! {
                    () = cancel.cancelled() => {}
                    () = job_reads() => {}
                }
            }
            // A cancelled run asks no model and stops here, so queued steering and follow-ups stay
            // queued for whoever answers them next instead of landing with no answer.
            pending = if cancel.is_cancelled() { Vec::new() } else { (config.get_steering_messages)() };
        }

        // A queued follow-up is answered by the owner as the next prompt's run once this one ends,
        // so it never starts a turn inside the current prompt.
        match forward_nested(
            events,
            stop_verdict(
                config.hooks,
                context,
                stop_hook_active,
                prompt_start,
                cancel,
            ),
        )
        .await
        {
            StopVerdict::Continue(messages) => {
                stop_hook_active = true;
                pending = messages;
            }
            StopVerdict::Stop => return Ok(()),
        }
    }
}

async fn stop_verdict(
    hooks: &Hooks,
    context: &Context,
    stop_hook_active: bool,
    prompt_start: usize,
    cancel: &CancellationToken,
) -> StopVerdict {
    let view = StopView {
        messages: &context.messages,
        reason: last_stop_reason(context),
        stop_hook_active,
        prompt_start,
    };
    for hook in hooks.stop.iter() {
        if cancel.is_cancelled() {
            return StopVerdict::Stop;
        }
        let verdict = tokio::select! {
            verdict = hook.turn_stopping(&view, cancel) => verdict,
            () = cancel.cancelled() => return StopVerdict::Stop,
        };
        if matches!(verdict, StopVerdict::Continue(_)) {
            return verdict;
        }
    }
    StopVerdict::Stop
}

fn last_stop_reason(context: &Context) -> StopReason {
    let last = context
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::Assistant(reply) => Some(reply.stop_reason),
            _ => None,
        });
    // A turn that ends on a paused reply ends as a stopped one does, so the stop hooks run.
    match last {
        None | Some(StopReason::Pause) => StopReason::Stop,
        Some(reason) => reason,
    }
}

/// One model call, retried while it fails before any content and the policy allows it, or while it
/// ends in an empty reply. A reply a drop cut short after text is continued from that text. Stream
/// events are forwarded as they arrive; the final message goes into the context. A failure before
/// the reply shows content propagates as `Err`, unchanged, unless a reply is carried: then the call
/// ends as an `Error` reply holding that text (`give_up_call`). A failure after text moves to the next
/// chain step when the route moves and the call goes on from the text already shown; otherwise it
/// ends the call as an `Error` reply.
async fn stream_assistant_response(
    context: &mut Context,
    config: &AgentLoopConfig<'_>,
    cancel: &CancellationToken,
    events: &Events<'_>,
    fired: &[bool],
    hit: &mut Option<(usize, String)>,
) -> Result<AssistantMessage> {
    // The offered list is rebuilt for every request: a `load_tools` call adds schemas to the next one.
    // The freeze leaves these loads out of the stored list.
    context.tools = Some(offered_definitions(config.tools, config.offered));
    // One level for the whole request: its envelope, its stream and its reply all carry it. A model
    // staged during a wait replaces both for the sends that follow.
    let mut thinking_level = config.thinking_level.get();
    let mut named = config.model.borrow().clone();
    emit_request_envelope(context, config, events, thinking_level);
    config.provider.begin_call();
    let prefix = {
        let model = config.model.borrow();
        let model = (
            model.api.as_str(),
            model.provider.as_str(),
            model.id.as_str(),
        );
        match config.cache_prefix.take() {
            Some(previous) => {
                let (prefix, at) = previous.advance(context, model);
                events.emit(AgentEvent::CachePrefix {
                    same: at.is_none(),
                    at,
                });
                prefix
            }
            None => CachePrefix::of(context, model),
        }
    };
    *config.cache_prefix.borrow_mut() = Some(prefix);
    let mut attempt = 0u32;
    // Backoff retries this model call has made across its routes; `retry.maxEpisodeRetries` caps them.
    let mut episode_retries = 0u32;
    // Rate-limit parks this model call has waited out. They have their own count, capped by `retry.maxRetries`.
    let mut parks = 0u32;
    // The number in the last RetryScheduled not yet closed by RetryFinished.
    let mut announced = 0u32;
    // Counts the records written, so no two sends in one model call share a number. A retry or a
    // route move resets `attempt`, not this.
    let mut sent = 0u16;
    let mut calls = Vec::new();
    let mut carried: Option<Carried> = None;
    // When this call's retries first ran out on a dropped network: the clock `retry.outage_wait_secs` runs against.
    let mut outage_since: Option<Instant> = None;
    loop {
        // A model staged since the last send is the one the next send goes to. A move to another model passes
        // the request hold a fresh request passes, and the envelope the send records names the model it goes to.
        apply_staged(config);
        let moved = *config.model.borrow() != named;
        if moved && !await_request_hold(config, cancel).await {
            let reply = unsent_aborted(config);
            finish_call(reply.clone(), false, thinking_level, context, events);
            return Ok(reply);
        }
        if config.thinking_level.get() != thinking_level || *config.model.borrow() != named {
            thinking_level = config.thinking_level.get();
            named = config.model.borrow().clone();
            emit_request_envelope(context, config, events, thinking_level);
        }
        let attempt_cancel = cancel.child_token();
        let sent_attempt = {
            let request = carried.as_ref().map_or(&*context, |held| &held.request);
            let mut ledger = Ledger::new(sent, Purpose::Turn, &mut calls);
            stream_attempt(
                request,
                config,
                &attempt_cancel,
                events,
                &mut ledger,
                carried.is_some(),
                thinking_level,
                attempt,
                StreamWatch {
                    rules: config.stream_rules,
                    reaches: config.stream_reaches,
                    fired,
                    hit: &mut *hit,
                    tool_called: turn_has_tool_call(&context.messages),
                },
            )
            .await
        };
        let Some(Attempt {
            result,
            started,
            shown,
            partial,
            looped,
            tool_completed,
        }) = sent_attempt
        else {
            // A model staged during the hold ended it before anything was sent: the call sends again on
            // that model, with the retry policy fresh.
            attempt = 0;
            episode_retries = 0;
            parks = 0;
            continue;
        };
        // A cancelled run sends no next request, so a hit it recorded takes no reminder.
        if cancel.is_cancelled() {
            *hit = None;
        }
        for call in calls.drain(..) {
            sent = sent.saturating_add(1);
            events.emit(AgentEvent::Call { call });
        }
        if let Some(error) = looped {
            // The guard cut this attempt, so a rule it matched belongs to a reply that is not kept.
            *hit = None;
            // The guard cut this attempt off for repeating itself. The turn is re-sampled on the
            // guard's own budget, and the cut-off reply keeps the attempt's usage and timing, so a
            // spent budget ends the turn naming the loop instead of keeping the repeated text.
            let mut reply = match result {
                Ok(reply) => reply,
                Err(error) => {
                    return give_up_call(
                        error,
                        announced,
                        carried.take().map(|held| held.prefix),
                        thinking_level,
                        context,
                        events,
                    );
                }
            };
            let next = attempt + 1;
            let mut aborted = cancel.is_cancelled();
            if !aborted && next < config.loop_guard.max_attempts {
                attempt = next;
                announced = attempt;
                let delay = delay_before(&config.retry, attempt, None);
                events.emit(AgentEvent::RetryScheduled {
                    attempt,
                    max_attempts: config.loop_guard.max_attempts,
                    delay_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                    error_message: error.message.clone(),
                });
                if matches!(
                    wait_until(config, cancel, tokio::time::Instant::now() + delay).await,
                    Ended::Cancelled
                ) {
                    aborted = true;
                }
                if !aborted {
                    continue;
                }
            }
            if announced > 0 {
                events.emit(AgentEvent::RetryFinished {
                    success: false,
                    attempt: announced,
                    final_error: Some(error.message.clone()),
                });
            }
            if aborted {
                reply.stop_reason = StopReason::Aborted;
                reply.error_message = Some("Request aborted".to_owned());
            }
            finish_call(reply.clone(), started, thinking_level, context, events);
            return Ok(reply);
        }
        let result = match result {
            // With the nudge on, an empty reply is a reply with no call: the nudge answers it, not a retry.
            Ok(reply)
                if !config.bad_reply.nudge
                    && reply.content.is_empty()
                    && reply.stop_reason == StopReason::Stop =>
            {
                Err(ProviderError {
                    code: FailureCode::EmptyResponse,
                    message: "the model returned an empty reply".into(),
                    retry_after: None,
                    no_retry: false,
                }
                .into())
            }
            other => other,
        };
        let error = match result {
            Ok(reply) => {
                // A refusal is the model declining this request, not the end of the turn: when the
                // route can move, the call goes to the next chain model with the same request, and
                // the refusal reply is not kept.
                if reply.stop_reason == StopReason::Refusal && !cancel.is_cancelled() {
                    let refusal = ProviderError {
                        code: FailureCode::Refused,
                        message: reply
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "refusal".to_owned()),
                        retry_after: None,
                        no_retry: false,
                    };
                    if config.provider.advance(&refusal, true) {
                        if announced > 0 {
                            // The scheduled retries on the old route ended, so the pair a retry_scheduled
                            // consumer tracks must close.
                            events.emit(AgentEvent::RetryFinished {
                                success: true,
                                attempt: announced,
                                final_error: None,
                            });
                        }
                        announced = 0;
                        *hit = None;
                        attempt = 0;
                        continue;
                    }
                }
                // A relay cut with no finished tool call and no shown text: nothing of the reply has run, so the
                // same request is sent again. A cut that showed text goes on from that text (below), because the
                // screen cannot take back a shown row, and a replay would show the text twice.
                let resend = reply.stop_reason == StopReason::Error
                    && reply
                        .error_message
                        .as_deref()
                        .is_some_and(FailureCode::is_relay_cut)
                    && !tool_completed
                    && shown_prefix(&reply).is_none()
                    && !cancel.is_cancelled()
                    && config.retry.allows(attempt + 1)
                    && config.retry.allows_episode(episode_retries);
                let held = if resend { None } else { carried.take() };
                let mut reply = match &held {
                    Some(held) => merge_reply(&held.prefix, reply),
                    None => reply,
                };
                let prefix = if resend {
                    None
                } else {
                    continuation_prefix(&reply)
                };
                let replay = resend || (prefix.is_none() && replays_dropped_reply(&reply));
                if (prefix.is_some() || replay)
                    && !cancel.is_cancelled()
                    && config.retry.allows(attempt + 1)
                    && config.retry.allows_episode(episode_retries)
                {
                    attempt += 1;
                    announced = attempt;
                    episode_retries += 1;
                    let delay = delay_before(&config.retry, attempt, None);
                    events.emit(AgentEvent::RetryScheduled {
                        attempt,
                        max_attempts: config.retry.max_retries,
                        delay_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                        error_message: reply.error_message.clone().unwrap_or_default(),
                    });
                    let ended = wait_until(config, cancel, tokio::time::Instant::now() + delay).await;
                    if ended == Ended::Cancelled {
                        events.emit(AgentEvent::RetryFinished {
                            success: false,
                            attempt,
                            final_error: Some(reply.error_message.clone().unwrap_or_default()),
                        });
                        // A resend left `carried` in place: its text was shown, so the reply keeps it.
                        let reply = match carried.take() {
                            Some(held) => merge_reply(&held.prefix, reply),
                            None => reply,
                        };
                        let reply = AssistantMessage {
                            stop_reason: StopReason::Aborted,
                            error_message: Some("Request aborted".to_owned()),
                            ..reply
                        };
                        finish_call(reply.clone(), true, thinking_level, context, events);
                        return Ok(reply);
                    }
                    if let Some(prefix) = prefix {
                        let request = continuation_request(context, &prefix, config.continuation_prompt);
                        carried = Some(Carried { prefix, request });
                    }
                    if ended == Ended::Staged {
                        if announced > 0 {
                            events.emit(AgentEvent::RetryFinished {
                                success: true,
                                attempt: announced,
                                final_error: None,
                            });
                        }
                        announced = 0;
                        attempt = 0;
                        episode_retries = 0;
                        parks = 0;
                    }
                    continue;
                }
                // A reply that failed after showing text moves to the next chain step, and the call goes
                // on from the text already shown, when the route can move.
                if reply.stop_reason == StopReason::Error
                    && !cancel.is_cancelled()
                    && let Some(kept) = shown_prefix(&reply)
                {
                    let message = reply.error_message.clone().unwrap_or_default();
                    let failure = ProviderError {
                        code: transient_code(&message).unwrap_or(FailureCode::Server),
                        message,
                        retry_after: None,
                        no_retry: false,
                    };
                    if config.provider.advance(&failure, true) {
                        if announced > 0 {
                            // The scheduled retries on the old route ended, so the pair a retry_scheduled
                            // consumer tracks must close.
                            events.emit(AgentEvent::RetryFinished {
                                success: true,
                                attempt: announced,
                                final_error: None,
                            });
                        }
                        announced = 0;
                        attempt = 0;
                        let request =
                            continuation_request(context, &kept, config.continuation_prompt);
                        carried = Some(Carried { prefix: kept, request });
                        continue;
                    }
                }
                // The retries are spent on a stream the network cut: wait for the provider, then go on from the
                // text already shown, or send the call again when there is none.
                if (prefix.is_some() || replay) && is_network_drop(&reply) {
                    let message = reply.error_message.clone().unwrap_or_default();
                    match wait_for_outage(
                        config,
                        cancel,
                        events,
                        &mut outage_since,
                        announced,
                        &message,
                    )
                    .await
                    {
                        Waited::Answered | Waited::Staged => {
                            // An answered probe, or a model staged meanwhile, starts a new episode: the retry
                            // ceiling counts from here.
                            attempt = 0;
                            announced = 0;
                            episode_retries = 0;
                            if let Some(prefix) = prefix {
                                let request = continuation_request(
                                    context,
                                    &prefix,
                                    config.continuation_prompt,
                                );
                                carried = Some(Carried { prefix, request });
                            }
                            continue;
                        }
                        Waited::Expired => {
                            reply.error_message =
                                Some(format!("{}: {message}", expired_note(config)));
                        }
                        Waited::Skipped => {}
                    }
                }
                if announced > 0 {
                    let failed = reply.stop_reason == StopReason::Error;
                    events.emit(AgentEvent::RetryFinished {
                        success: !failed,
                        attempt: announced,
                        final_error: if failed {
                            reply.error_message.clone()
                        } else {
                            None
                        },
                    });
                }
                finish_call(
                    reply.clone(),
                    started || held.is_some(),
                    thinking_level,
                    context,
                    events,
                );
                return Ok(reply);
            }
            Err(error) => error,
        };
        let next = attempt + 1;
        // A rate-limit park is the provider asking for a wait, not a failed attempt: it counts in `parks`
        // and leaves `attempt` (so the retries for other failures) where it was.
        let parked = error
            .downcast_ref::<ProviderError>()
            .is_some_and(|provider| provider.code == FailureCode::RateLimited);
        let can_retry = config.retry.allows(if parked { parks + 1 } else { next })
            && config.retry.allows_episode(episode_retries);
        // A moved route is not a retry: no backoff is taken, and the retries already scheduled
        // for the old route end here. A call that showed text goes on from it on the new route.
        if let Some(provider_error) = error.downcast_ref::<ProviderError>()
            && config.provider.advance(provider_error, !can_retry)
        {
            if announced > 0 {
                // The scheduled retries on the old route ended, so the pair a retry_scheduled consumer tracks must close.
                events.emit(AgentEvent::RetryFinished {
                    success: true,
                    attempt: announced,
                    final_error: None,
                });
            }
            announced = 0;
            attempt = 0;
            if let Some(partial) = partial {
                let reply = match carried.take() {
                    Some(held) => merge_reply(&held.prefix, partial),
                    None => partial,
                };
                if let Some(prefix) = shown_prefix(&reply) {
                    let request =
                        continuation_request(context, &prefix, config.continuation_prompt);
                    carried = Some(Carried { prefix, request });
                }
            }
            continue;
        }
        // A reply that showed content is never replayed: the user would see its text twice. A reply
        // that showed none may be retried, an empty reply among them. A reply a drop cut short
        // continues from its text, or is sent again when it has no text (the `Ok` arm).
        let retry_after = match error.downcast_ref::<ProviderError>() {
            Some(provider) if !shown && provider.is_retryable() => provider.retry_after,
            _ => {
                // The text this attempt showed stays with the carried text, as a dropped stream keeps it.
                let kept = match (carried.take(), partial) {
                    (Some(held), Some(partial)) => Some(merge_reply(&held.prefix, partial)),
                    (Some(held), None) => Some(held.prefix),
                    (None, partial) => partial,
                };
                return give_up_call(error, announced, kept, thinking_level, context, events);
            }
        };
        if !can_retry {
            // A request that got no response, with the retries spent, waits for the provider like a cut stream.
            let mut error = error;
            if error
                .downcast_ref::<ProviderError>()
                .is_some_and(|provider| provider.code == FailureCode::Transport)
            {
                match wait_for_outage(
                    config,
                    cancel,
                    events,
                    &mut outage_since,
                    announced,
                    &format!("{error:#}"),
                )
                .await
                {
                    Waited::Answered | Waited::Staged => {
                        attempt = 0;
                        announced = 0;
                        episode_retries = 0;
                        parks = 0;
                        continue;
                    }
                    Waited::Expired => error = error.context(expired_note(config)),
                    Waited::Skipped => {}
                }
            }
            return give_up_call(
                error,
                announced,
                carried.take().map(|held| held.prefix),
                thinking_level,
                context,
                events,
            );
        }
        if parked {
            parks += 1;
            announced = parks;
        } else {
            attempt = next;
            announced = attempt;
        }
        episode_retries += 1;
        let delay = delay_before(&config.retry, announced, retry_after);
        events.emit(AgentEvent::RetryScheduled {
            attempt: announced,
            max_attempts: config.retry.max_retries,
            delay_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            error_message: format!("{error:#}"),
        });
        match wait_until(config, cancel, tokio::time::Instant::now() + delay).await {
            Ended::Elapsed => {}
            Ended::Staged => {
                if announced > 0 {
                    events.emit(AgentEvent::RetryFinished {
                        success: true,
                        attempt: announced,
                        final_error: None,
                    });
                }
                announced = 0;
                attempt = 0;
                episode_retries = 0;
                parks = 0;
            }
            Ended::Cancelled => {
                return give_up_call(
                    error,
                    announced,
                    carried.take().map(|held| held.prefix),
                    thinking_level,
                    context,
                    events,
                );
            }
        }
    }
}

/// How a wait for the provider after a dropped network ended.
enum Waited {
    /// A probe of the provider answered: the call is sent again with a fresh retry policy.
    Answered,
    /// The call ends with its error: nothing to wait on, the wait or the retries are off, or the run was cancelled.
    Skipped,
    /// The provider stayed unreachable for the whole of `retry.outage_wait_secs`: the call ends with its error, and says so.
    Expired,
    /// A model was staged for the run while the call waited: the call is sent again on it, with a fresh retry policy.
    Staged,
}

/// What a call that waited in vain for its provider puts before its error. The daemon reads it in a lane's
/// error (`frank-daemon::lanes::revive::is_unreachable_outage`): no revive goes to another row of that provider.
pub const UNREACHABLE: &str = "the provider stayed unreachable past retry.outageWaitSecs";

/// The text a call that waited in vain puts before its error.
fn expired_note(config: &AgentLoopConfig<'_>) -> String {
    format!("{UNREACHABLE} ({} s)", config.retry.outage_wait_secs)
}

/// Waits for the provider after a dropped network, once the retry policy is spent: until `config.outage_wait`
/// sees a probe of the provider answer, for at most `retry.outage_wait_secs` counted from `since`, which is set at
/// the first wait of the call.
async fn wait_for_outage(
    config: &AgentLoopConfig<'_>,
    cancel: &CancellationToken,
    events: &Events<'_>,
    since: &mut Option<Instant>,
    announced: u32,
    error_message: &str,
) -> Waited {
    let Some(wait) = config
        .outage_wait
        .filter(|_| config.retry.enabled && config.retry.outage_wait_secs > 0)
    else {
        return Waited::Skipped;
    };
    if cancel.is_cancelled() {
        return Waited::Skipped;
    }
    let limit = Duration::from_secs(config.retry.outage_wait_secs);
    let left = limit.saturating_sub(since.get_or_insert_with(Instant::now).elapsed());
    if left.is_zero() {
        return Waited::Expired;
    }
    let model = {
        let model = config.model.borrow();
        format!("{}/{}", model.provider, model.id)
    };
    // The wait is one probe registration for its whole length: a future dropped before the answer withdraws
    // it, so each tick is a sleep beside that future, never a new one. Each `hold_tick` re-announces the retry
    // that is due when the wait runs out, with the time left, so a lane waiting out an outage is not silent for
    // a whole stall window (the cadence `wait_for_hold` uses).
    let until = tokio::time::Instant::now() + left;
    let mut answered = std::pin::pin!(wait.until_answered(&model));
    let waited = loop {
        let left = until.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break Waited::Expired;
        }
        if announced > 0 {
            events.emit(AgentEvent::RetryScheduled {
                attempt: announced,
                max_attempts: config.retry.max_retries,
                delay_ms: u64::try_from(left.as_millis()).unwrap_or(u64::MAX),
                error_message: error_message.to_owned(),
            });
        }
        let step = config.hold_tick.map_or(left, |tick| tick.min(left));
        tokio::select! {
            () = &mut answered => break Waited::Answered,
            () = tokio::time::sleep(step) => {
                if apply_staged(config) {
                    break Waited::Staged;
                }
            }
            () = cancel.cancelled() => break Waited::Skipped,
            () = config.staged.notified() => {
                if apply_staged(config) {
                    break Waited::Staged;
                }
            }
        }
    };
    if matches!(waited, Waited::Answered | Waited::Staged) && announced > 0 {
        events.emit(AgentEvent::RetryFinished {
            success: true,
            attempt: announced,
            final_error: None,
        });
    }
    waited
}

/// Why a wait of a call ended: its time ran out, the run was cancelled, or a model was staged for the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    Elapsed,
    Staged,
    Cancelled,
}

/// Waits until `until`, unless the run is cancelled or a model is staged for it meanwhile. A staged model is
/// taken and applied to the call here, so the wait ends at once and the call's next send goes to it.
/// Each `hold_tick` checks for a staged model too, so a settings change the run's refresh stages
/// ends the wait at that tick.
async fn wait_until(
    config: &AgentLoopConfig<'_>,
    cancel: &CancellationToken,
    until: tokio::time::Instant,
) -> Ended {
    loop {
        let tick = config
            .hold_tick
            .map_or(until, |tick| until.min(tokio::time::Instant::now() + tick));
        tokio::select! {
            () = tokio::time::sleep_until(tick) => {
                if tokio::time::Instant::now() >= until {
                    return Ended::Elapsed;
                }
                if apply_staged(config) {
                    return Ended::Staged;
                }
            }
            () = cancel.cancelled() => return Ended::Cancelled,
            () = config.staged.notified() => {
                if apply_staged(config) {
                    return Ended::Staged;
                }
            }
        }
    }
}

/// Takes the model staged for the run and applies it to the call: its model and reasoning level. The take
/// runs the staged `on_apply` too, which moves the route the next send uses. Returns whether one was staged.
fn apply_staged(config: &AgentLoopConfig<'_>) -> bool {
    let Some(next) = (config.take_request_settings)() else {
        return false;
    };
    *config.model.borrow_mut() = next.model;
    config.thinking_level.set(next.thinking_level);
    true
}

/// Awaits the owner's request hold (`AgentLoopConfig::request_hold`) before a request is sent. Returns false when
/// the run was cancelled while it waited; with no hold it returns true at once.
async fn await_request_hold(config: &AgentLoopConfig<'_>, cancel: &CancellationToken) -> bool {
    let Some(hold) = config.request_hold else {
        return true;
    };
    tokio::select! {
        () = cancel.cancelled() => {}
        () = hold() => {}
    }
    !cancel.is_cancelled()
}

/// Records the request the loop builds: the model and level it names, and the context it carries. It is
/// recorded before any request hook shapes the copy the provider streams. The session sink can persist this
/// event for keyless replay without retaining credentials.
fn emit_request_envelope(
    context: &Context,
    config: &AgentLoopConfig<'_>,
    events: &Events<'_>,
    thinking_level: ThinkingLevel,
) {
    let (request_model, request_api, request_provider) = {
        let model = config.model.borrow();
        (model.id.clone(), model.api.clone(), model.provider.clone())
    };
    events.emit(AgentEvent::RequestEnvelope {
        model: request_model,
        api: request_api,
        provider: request_provider,
        thinking_level,
        message_count: context.messages.len(),
        context: if config.record_request_context {
            context.clone()
        } else {
            Context {
                system_prompt: context.system_prompt.clone(),
                messages: Vec::new(),
                tools: context.tools.clone(),
                thinking_floor: context.thinking_floor,
                conversation_key: context.conversation_key,
            }
        },
    });
}

/// Waits out an account's Retry-After hold before a request is sent. The wait is announced as a
/// retry, now and again every `hold_tick`, with the time left, so a lane waiting one out does not
/// read as stalled. `RetryFinished` closes the announcement when the send goes on, or the
/// run is cancelled. A model staged meanwhile ends the hold (`Ended::Staged`).
async fn wait_for_hold(
    config: &AgentLoopConfig<'_>,
    cancel: &CancellationToken,
    events: &Events<'_>,
    attempt: u32,
    hold: Duration,
) -> Ended {
    let until = tokio::time::Instant::now() + hold;
    let ended = loop {
        let left = until.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break Ended::Elapsed;
        }
        events.emit(AgentEvent::RetryScheduled {
            attempt,
            max_attempts: config.retry.max_retries,
            delay_ms: u64::try_from(left.as_millis()).unwrap_or(u64::MAX),
            error_message: "the account holds calls after a 429".to_owned(),
        });
        let step = config.hold_tick.map_or(left, |tick| tick.min(left));
        match wait_until(config, cancel, tokio::time::Instant::now() + step).await {
            Ended::Elapsed => {}
            other => break other,
        }
    };
    events.emit(AgentEvent::RetryFinished {
        success: true,
        attempt,
        final_error: None,
    });
    ended
}

/// One model call, and what the attempt loop reads off it.
struct Attempt {
    result: Result<AssistantMessage>,
    /// Whether the stream emitted any event.
    started: bool,
    /// Whether any of it was content: a failure before content shows the user nothing.
    shown: bool,
    /// The message holding the text a call that returned an error streamed before it failed.
    partial: Option<AssistantMessage>,
    /// The error a guard trip retries with. The reply in `result` is then the cut-off attempt's.
    looped: Option<ProviderError>,
    /// Whether a tool call arrived whole in this attempt.
    tool_completed: bool,
}

/// One model call. Reports whether the stream emitted any event, and whether any of it was content:
/// a failure before content shows the user nothing and may be retried. A continuing call emits no
/// `MessageStart`: the reply it goes on from has started. Every event also runs through the stream
/// guard, which cancels the stream when the model repeats itself. A stream rule that matches text
/// cuts the stream after the chunk that hit; the reply it keeps ends as a normal stop with only its
/// finished tool calls, and its call record is corrected to match.
#[allow(clippy::too_many_arguments)]
async fn stream_attempt(
    context: &Context,
    config: &AgentLoopConfig<'_>,
    cancel: &CancellationToken,
    events: &Events<'_>,
    ledger: &mut Ledger<'_>,
    continuing: bool,
    thinking_level: ThinkingLevel,
    attempt: u32,
    watch: StreamWatch<'_>,
) -> Option<Attempt> {
    let mut started = false;
    let mut shown = false;
    let mut text = String::new();
    // The content index of the note `text` ends in, so a note's words do not join its neighbours'.
    let mut note_block: Option<usize> = None;
    // The text this attempt showed, kept so a moved route can go on from it. Text after a tool call
    // is not kept: a tool call that arrived mid-stream is incomplete.
    let mut shown_text = String::new();
    let mut tool_shown = false;
    let mut tool_completed = false;
    let mut opened: Option<AssistantMessage> = None;
    let StreamWatch {
        rules,
        reaches,
        fired,
        hit,
        mut tool_called,
    } = watch;
    let mut scan = RuleScan::new(reaches);
    let begun = Instant::now();
    let mut guard = LoopGuard::new(config.loop_guard.clone());
    let mut looped: Option<String> = None;
    let mut cut = false;
    let mut closed = false;
    // The content indexes of the tool calls that started and have not ended.
    let mut unfinished: Vec<usize> = Vec::new();
    let mut forward = |event: AssistantMessageEvent| {
        if looped.is_none()
            && let Feed::Loop { reason } = guard.feed(
                &event,
                u64::try_from(begun.elapsed().as_millis()).unwrap_or(u64::MAX),
            )
        {
            looped = Some(reason);
            cancel.cancel();
            return;
        }
        match event {
            // A note is the reply's own words to the reader, so rules check it as they check text.
            // Private reasoning is never checked.
            AssistantMessageEvent::TextDelta {
                ref delta,
                content_index,
            }
            | AssistantMessageEvent::ThinkingDelta {
                ref delta,
                content_index,
                note: true,
            } => {
                started = true;
                shown = true;
                let note = matches!(event, AssistantMessageEvent::ThinkingDelta { .. });
                if !note && !tool_shown {
                    shown_text.push_str(delta);
                }
                if hit.is_none() && !rules.is_empty() {
                    let before = text.len();
                    let block = note.then_some(content_index);
                    if block != note_block && !text.is_empty() {
                        text.push('\n');
                    }
                    note_block = block;
                    text.push_str(delta);
                    // A match cuts the reply here: the stream is stopped, and the reply it keeps ends as a
                    // normal stop, so the loop answers again with the rule's reminder on the next request.
                    if let Some(found) =
                        scan.match_rule(rules, fired, tool_called, closed, &text, before)
                    {
                        *hit = Some(found);
                        cut = true;
                        cancel.cancel();
                    }
                }
                events.emit(AgentEvent::MessageUpdate { event });
            }
            AssistantMessageEvent::Start { partial } => {
                started = true;
                opened = Some(partial.clone());
                if continuing {
                    events.emit(AgentEvent::MessageUpdate {
                        event: AssistantMessageEvent::Start { partial },
                    });
                } else {
                    events.emit(AgentEvent::MessageStart {
                        message: Message::Assistant(partial),
                    });
                }
            }
            AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. } => {}
            event => {
                started = true;
                shown = true;
                match event {
                    AssistantMessageEvent::ToolcallStart { content_index, .. } => {
                        unfinished.push(content_index);
                        tool_called = true;
                        tool_shown = true;
                        closed |= !text.is_empty();
                    }
                    AssistantMessageEvent::ToolcallEnd { content_index, .. } => {
                        unfinished.retain(|&open| open != content_index);
                        tool_completed = true;
                    }
                    _ => {}
                }
                events.emit(AgentEvent::MessageUpdate { event });
            }
        }
    };
    // A request hook shapes this request only: the shaped copy is streamed, and the transcript is not touched.
    let shaped = shape_request(config.hooks, context, cancel).await;
    let context = shaped.as_ref().unwrap_or(context);
    // An account's Retry-After hold is waited out before the request leaves. The wait is
    // announced as a retry, so the lane shows it is waiting and does not read as stalled. A model
    // staged during the hold ends it before anything is sent: the caller sends again on that model.
    if let Some(hold) = config.provider.send_hold().filter(|hold| !hold.is_zero()) {
        // A model staged while the hold ran, or at its end, is the one this send would go to: the caller
        // sends again on it.
        if matches!(wait_for_hold(config, cancel, events, attempt, hold).await, Ended::Staged)
            || apply_staged(config)
        {
            return None;
        }
    }
    // Stamped from the context this send carried, hook shaping included.
    let result = config
        .provider
        .stream(context, thinking_level, cancel, ledger, &mut forward)
        .await
        .map(|reply| AssistantMessage {
            replay_key: Some(replay_key(context)),
            ..reply
        });
    // The provider reports a stream the rule cut as aborted, with the text it kept. The cut is the
    // rule's own, so that reply ends as a normal stop.
    let result = match result {
        Ok(mut reply) if cut => {
            reply.stop_reason = StopReason::Stop;
            reply.error_message = None;
            // A call the cut left unfinished has no arguments, so it must not run.
            let mut index = 0;
            reply.content.retain(|block| {
                let cut_off =
                    matches!(block, AssistantContent::ToolCall(_)) && unfinished.contains(&index);
                index += 1;
                !cut_off
            });
            // The provider recorded this send as aborted, because the rule's cancel is the token it watches.
            // The cut is not an abort, so the record is a normal stop with its usage kept.
            if let Some(call) = ledger.calls.last_mut() {
                call.outcome = Outcome::Ok;
                call.stop_reason = Some(StopReason::Stop);
                call.error_class = None;
            }
            Ok(reply)
        }
        other => other,
    };
    let Some(reason) = looped else {
        // A call that errored after showing text keeps that text as a message, so a moved route
        // goes on from it as a drop continuation does.
        let partial = if result.is_err()
            && !shown_text.is_empty()
            && let Some(mut opened) = opened
        {
            opened.content = vec![AssistantContent::Text(TextContent {
                text: shown_text,
            })];
            opened.stop_reason = StopReason::Pending;
            opened.error_message = None;
            Some(opened)
        } else {
            None
        };
        return Some(Attempt {
            result,
            started,
            shown,
            partial,
            looped: None,
            tool_completed,
        });
    };
    let (error, cut) = {
        let model = config.model.borrow();
        guard.abort(&reason, &model.api, &model.provider, &model.id)
    };
    // The reply the attempt ends as keeps the usage and timing the provider reported, and drops
    // the repeated text so a re-sample starts the turn over. A stream that handed back nothing
    // gets the guard's copy of the last partial it saw.
    let reply = match result {
        Ok(mut reply) => {
            reply.content.clear();
            reply.stop_reason = StopReason::Error;
            reply.error_message = Some(loop_message(&reason));
            reply
        }
        Err(_) => cut,
    };
    Some(Attempt {
        result: Ok(reply),
        started: true,
        shown,
        partial: None,
        looped: Some(error),
        tool_completed,
    })
}

/// What one call checks its streamed text against, and where it records the first rule that fires.
struct StreamWatch<'w> {
    rules: &'w [StreamRule],
    /// How each rule is scanned, parallel to `rules`.
    reaches: &'w [std::sync::OnceLock<Reach>],
    fired: &'w [bool],
    hit: &'w mut Option<(usize, String)>,
    /// A tool call was made this turn: before this reply, or earlier in it.
    tool_called: bool,
}

/// A run of tool calls that fires a [`StreamRule`], from the rule's `toolRun` frontmatter: `limit`
/// calls to one of `tools` with no call to `without` among them. The loop counts the calls a run
/// makes and sends the rule's reminder when the count reaches the limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRun {
    /// The tool names whose calls count.
    pub tools: Vec<String>,
    /// The tool whose call resets the count; `None` resets on no tool.
    pub without: Option<String>,
    /// The count that fires the rule.
    pub limit: usize,
}

/// The reminders the tool-run rules fire as they read `calls` in order: one per rule each time its
/// count reaches `limit`, after which that rule counts again from zero. A rule counts a call to one
/// of its `tools` under the name the tool is registered as, and a call to its `without` tool sets the
/// count to zero. `counts` is parallel to `rules` and lasts as long as the run.
fn fire_tool_run(
    rules: &[StreamRule],
    counts: &mut [usize],
    tools: &[Box<dyn AgentTool>],
    alias: Option<crate::hooks::ToolAlias>,
    calls: &[&ToolCall],
) -> Vec<String> {
    let mut fired = Vec::new();
    for call in calls {
        let name = find_tool(tools, alias, &call.name)
            .map_or(call.name.as_str(), |tool| tool.definition().name.as_str());
        for (index, rule) in rules.iter().enumerate() {
            let Some(run) = &rule.tool_run else {
                continue;
            };
            if run.without.as_deref() == Some(name) {
                counts[index] = 0;
            } else if run.tools.iter().any(|tool| tool == name) {
                counts[index] = counts[index].saturating_add(1);
            }
            if counts[index] >= run.limit {
                let reached = counts[index];
                counts[index] = 0;
                let what = match &run.without {
                    Some(without) => format!("{reached} tool calls in a row with no {without} call"),
                    None => format!("{reached} tool calls in a row"),
                };
                fired.push(
                    rule.reminder
                        .replace("{matched}", &serde_json::to_string(&what).unwrap_or_default()),
                );
            }
        }
    }
    fired
}

/// Whether the turn has made a tool call: an assistant message holding a tool call, after the last prompt message.
fn turn_has_tool_call(messages: &[Message]) -> bool {
    messages
        .iter()
        .rev()
        .take_while(|message| !message.is_prompt())
        .any(|message| matches!(message, Message::Assistant(reply) if reply.content.iter().any(|block| matches!(block, AssistantContent::ToolCall(_)))))
}

/// A reply a drop cut short: the text so far, and the request that asks the model to go on from it.
struct Carried {
    prefix: AssistantMessage,
    request: Context,
}

/// The part of a dropped reply a continuation continues from: its shown text, up to the first
/// tool call.
fn continuation_prefix(reply: &AssistantMessage) -> Option<AssistantMessage> {
    if !(is_network_drop(reply) || error_is(reply, FailureCode::is_transport_drop)) {
        return None;
    }
    shown_prefix(reply)
}

/// The text a call that goes on from a reply keeps: the text blocks up to the first tool call. A
/// tool call that arrived mid-stream is incomplete, so it is dropped, and thinking is dropped so a
/// moved route's model does not read another model's thinking. `None` when no text was shown.
fn shown_prefix(reply: &AssistantMessage) -> Option<AssistantMessage> {
    let cut = reply
        .content
        .iter()
        .position(|block| matches!(block, AssistantContent::ToolCall(_)))
        .unwrap_or(reply.content.len());
    let content: Vec<AssistantContent> = reply.content[..cut]
        .iter()
        .filter(|block| matches!(block, AssistantContent::Text(_)))
        .cloned()
        .collect();
    if !has_text(&content) {
        return None;
    }
    let mut prefix = reply.clone();
    prefix.content = content;
    prefix.stop_reason = StopReason::Pending;
    prefix.error_message = None;
    Some(prefix)
}

/// Whether a reply ended in an error whose text answers `asks`.
fn error_is(reply: &AssistantMessage, asks: fn(&str) -> bool) -> bool {
    reply.stop_reason == StopReason::Error && reply.error_message.as_deref().is_some_and(asks)
}

/// Whether a reply ended in a stream the network cut, as the reader words it: not a provider's own
/// error frame. Only these are waited on once the retries are spent: a provider's frame can name a
/// dropped connection too, and a provider that keeps sending it is not an outage.
fn is_network_drop(reply: &AssistantMessage) -> bool {
    error_is(reply, FailureCode::is_cut_while_read)
        || error_is(reply, FailureCode::is_relay_cut)
}

/// Whether a reply that ended in an error is a drop worth sending again. A provider error frame
/// that names a throttle or outage is sent again only while no text was shown. Any other error (a
/// parse error, an unknown finish reason) would fail the same way on a second try, so it ends the
/// turn.
fn replays_dropped_reply(reply: &AssistantMessage) -> bool {
    is_network_drop(reply)
        || error_is(reply, FailureCode::is_transport_drop)
        || (reply.stop_reason == StopReason::Error
            && !has_text(&reply.content)
            && reply
                .error_message
                .as_deref()
                .is_some_and(transient_wording))
}

/// Whether the content holds any text block with visible text in it: whitespace alone is not shown.
fn has_text(content: &[AssistantContent]) -> bool {
    content
        .iter()
        .any(|block| matches!(block, AssistantContent::Text(text) if !text.text.trim().is_empty()))
}

/// The reply plus the part after the drop, as one message. The retry's first text is joined to the
/// prefix's last text block: a retry that restates that block continues it, so only the part after
/// the restated block is added; a retry that does not restate it is appended to it. Thinking blocks
/// are kept.
pub fn merge_reply(prefix: &AssistantMessage, next: AssistantMessage) -> AssistantMessage {
    let mut content = prefix.content.clone();
    let mut tail = next.content;
    let opening = tail.iter().position(|block| !matches!(block, AssistantContent::Thinking(_)));
    if let Some(at) = opening
        && let AssistantContent::Text(first) = &tail[at]
        && let Some(last) = content.iter_mut().rev().find_map(|block| match block {
            AssistantContent::Text(text) => Some(text),
            _ => None,
        })
    {
        let rest = first.text.strip_prefix(last.text.as_str()).unwrap_or(first.text.as_str());
        last.text.push_str(rest);
        tail.remove(at);
    }
    content.extend(tail);
    let duration_ms = match (prefix.duration_ms, next.duration_ms) {
        (Some(before), Some(after)) => Some(before.saturating_add(after)),
        (before, after) => before.or(after),
    };
    AssistantMessage { content, duration_ms, ..next }
}

/// Masks the provider's error text of a reply: it can echo a secret the request carried.
fn mask_reply_error(secrets: &Secrets, reply: &mut AssistantMessage) {
    if let Some(error) = reply.error_message.as_mut() {
        *error = secrets.obfuscate(error);
    }
}

/// Ends the model call: one `MessageStart` when the reply has not started, then the reply into
/// the context and one `MessageEnd`.
fn finish_call(
    mut reply: AssistantMessage,
    already_started: bool,
    level: ThinkingLevel,
    context: &mut Context,
    events: &Events<'_>,
) {
    reply.thinking_level = Some(level.name().to_owned());
    if let Some(secrets) = events.secrets {
        mask_reply_error(secrets, &mut reply);
    }
    if !already_started {
        events.emit(AgentEvent::MessageStart {
            message: Message::Assistant(reply.clone()),
        });
    }
    context.messages.push(Message::Assistant(reply.clone()));
    events.emit(AgentEvent::MessageEnd {
        message: Message::Assistant(reply),
    });
}

/// The request that asks the model to go on from a carried reply: the run's context, the reply so
/// far as the assistant turn, then the continuation turn that makes the model resume it. A trailing
/// assistant turn alone is not enough: a wire may refuse assistant prefill outright ("This model
/// does not support assistant message prefill"), so every wire gets the turn too. The turn's text
/// comes from the caller.
fn continuation_request(context: &Context, prefix: &AssistantMessage, prompt: &str) -> Context {
    let mut request = context.clone();
    request.messages.push(Message::Assistant(prefix.clone()));
    request.messages.push(Message::User(UserMessage {
        content: UserMessageContent::Text(prompt.to_owned()),
        timestamp: now_ms(),
    }));
    request
}

/// The error the loop returns when it stops retrying. After a scheduled retry, the chat also
/// learns the retry ended, with the same text the caller gets.
fn give_up(error: anyhow::Error, announced: u32, events: &Events<'_>) -> anyhow::Error {
    if announced > 0 {
        events.emit(AgentEvent::RetryFinished {
            success: false,
            attempt: announced,
            final_error: Some(format!("{error:#}")),
        });
    }
    error
}

/// Ends a model call that failed for good. A reply kept from the call's shown text ends as an `Error`
/// reply with its text, as a dropped stream does, so the text on screen stays in the transcript. Without
/// one, the error propagates.
fn give_up_call(
    error: anyhow::Error,
    announced: u32,
    kept: Option<AssistantMessage>,
    level: ThinkingLevel,
    context: &mut Context,
    events: &Events<'_>,
) -> Result<AssistantMessage> {
    let error = give_up(error, announced, events);
    let Some(prefix) = kept else {
        return Err(error);
    };
    let reply = AssistantMessage {
        stop_reason: StopReason::Error,
        error_message: Some(format!("{error:#}")),
        ..prefix
    };
    finish_call(reply.clone(), true, level, context, events);
    Ok(reply)
}

/// One tool call's outcome, settled: its result message, and whether it asks the loop to stop.
struct Finalized {
    message: ToolResultMessage,
    terminate: bool,
}

/// The results of one batch as its calls settle. Each enters the transcript once it and every result
/// before it are in, so a finished result does not wait for the calls after it. The first yield and
/// every result after it wait for the end of the batch: a yield counts its earlier refusals in the
/// journal, so it must not find the result of another yield of its own reply there.
struct BatchResults<'a, 's> {
    calls: &'a [&'a ToolCall],
    /// The index of the first yield, or the count of calls when there is none.
    first_yield: usize,
    /// One slot per call. A result leaves its slot when it is committed.
    slots: Vec<Option<Finalized>>,
    /// The committed results, in call order.
    finalized: Vec<Finalized>,
    context: &'a mut Context,
    events: &'a Events<'s>,
}

impl BatchResults<'_, '_> {
    /// Keeps the result of the call at `index`, then commits the results before the first yield that no
    /// earlier call holds back.
    fn record(&mut self, index: usize, settled: Finalized) {
        self.slots[index] = Some(settled);
        while let Some(next) = self.slots[..self.first_yield]
            .get_mut(self.finalized.len())
            .and_then(Option::take)
        {
            commit(&next.message, self.context, self.events);
            self.finalized.push(next);
        }
    }

    /// Commits the results still held, in call order, once every call has settled.
    fn finish(mut self) -> Vec<Finalized> {
        for held in self.slots.into_iter().flatten() {
            commit(&held.message, self.context, self.events);
            self.finalized.push(held);
        }
        self.finalized
    }
}

/// Runs the batch and returns its results with the count of calls that prepared (named a tool and
/// passed its schema). A call that did not prepare is an error result the model sees.
async fn execute_tool_calls(
    calls: &[&ToolCall],
    context: &mut Context,
    config: &AgentLoopConfig<'_>,
    cancel: &CancellationToken,
    events: &Events<'_>,
) -> (Vec<Finalized>, usize) {
    let policy = config.tool_policy;
    let hooks = config.hooks;
    let aborted = config.aborted;
    let output_budget = (config.output_budget)(&context.messages);
    let batch_tokens = &Cell::new(0u64);
    let mut steering = Steering::new(policy, config.steering_queued, config.steering_forced);
    // A yield judges the list once every other call of its reply has settled, so the yields go last.
    // Each keeps its own index, so the result slots and the commit order stay in call order.
    let (others, yields): (Vec<usize>, Vec<usize>) =
        (0..calls.len()).partition(|&index| calls[index].name != "yield");
    let mut results = BatchResults {
        calls,
        first_yield: yields.first().copied().unwrap_or(calls.len()),
        slots: calls.iter().map(|_| None).collect(),
        finalized: Vec::with_capacity(calls.len()),
        context,
        events,
    };
    let mut running = FuturesUnordered::new();
    let mut prepared = 0;
    for index in others.into_iter().chain(yields) {
        let call = calls[index];
        match prepare(
            config.tools,
            config.tool_alias,
            call,
            cancel,
            aborted,
            config.secrets,
        ) {
            Prepared::Immediate(result) => {
                emit_start(call, events);
                let recorded = recorded_name(config.tools, config.tool_alias, &call.name);
                let settled = settle(call, recorded, result, None, events);
                steering.record(&mut results, index, settled);
            }
            Prepared::Ready { tool, args } => {
                prepared += 1;
                // A call that is not concurrency-safe runs alone: the calls before it finish
                // first, and the calls after it wait for it.
                let exclusive = policy.max_parallel_calls == 1 || !tool.is_concurrency_safe(&args);
                let limit = if exclusive {
                    1
                } else {
                    policy.max_parallel_calls
                };
                steering
                    .settle_until(&mut running, &mut results, limit)
                    .await;
                emit_start(call, events);
                // The call waited behind the running calls: a cancel that landed meanwhile answers the
                // aborted text here, and the tool is never polled.
                if cancel.is_cancelled() {
                    let resolved = tool.definition().name.as_str();
                    let result = AgentToolResult::error(aborted.into());
                    let settled = settle(call, resolved, result, None, events);
                    steering.record(&mut results, index, settled);
                    continue;
                }
                let steer = steering.token(index, tool.interruptible(&args));
                running.push(async move {
                    let (result, duration_ms) = run_ready(
                        tool, call, args, None, cancel, &steer, events, policy, hooks, aborted,
                    )
                    .await;
                    let resolved = tool.definition().name.as_str();
                    let result = apply_output_gate(result, output_budget, batch_tokens);
                    (index, settle(call, resolved, result, duration_ms, events))
                });
                if exclusive {
                    steering.settle_until(&mut running, &mut results, 1).await;
                }
            }
        }
    }
    steering.settle_until(&mut running, &mut results, 1).await;
    (results.finish(), prepared)
}

/// Applies the large-output gate to one ready call's result. The budget was read once for the
/// batch, and `batch_tokens` adds up what the batch's results put in the context. Only a result that
/// ran reaches the gate: a prepare failure, a refused or truncated call is not gated.
fn apply_output_gate(
    result: AgentToolResult,
    budget: Option<OutputBudget>,
    batch_tokens: &Cell<u64>,
) -> AgentToolResult {
    let Some(budget) = budget else {
        return result;
    };
    let mut added = batch_tokens.get();
    let result = guard(result, budget, &mut added);
    batch_tokens.set(added);
    result
}

/// One call's steer signal, and the note that names the earlier call which did not run when that is
/// what fired it. A queued message leaves the note unset. `index` is the call's place in its batch, and
/// `earliest` is the batch's earliest call that did not run so far, with its note. A call outside a
/// batch has the defaults, so no earlier call ends it.
#[derive(Clone, Default)]
struct Steer {
    token: CancellationToken,
    note: Rc<OnceLock<String>>,
    index: usize,
    earliest: Rc<RefCell<Option<(usize, String)>>>,
}

impl Steer {
    /// Fires the signal for an earlier call that did not run. The first event that fired the signal
    /// stands: one a message or an earlier refusal already fired takes no note.
    fn refuse(&self, note: &str) {
        if self.token.is_cancelled() {
            return;
        }
        let _ = self.note.set(note.to_owned());
        self.token.cancel();
    }

    /// Ends a call that a hook rewrote into a wait after it was classified as a side effect, which the
    /// batch did not know to refuse when it launched. An earlier call that did not run ends it with its
    /// note, as `Steering::refuse` ends a wait placed after that call.
    fn refuse_rewritten_wait(&self, interruptible: bool) {
        if !interruptible {
            return;
        }
        let earliest = self.earliest.borrow();
        if let Some((_, note)) = earliest.as_ref().filter(|(at, _)| *at < self.index) {
            self.refuse(note);
        }
    }
}

/// Most characters of the call's arguments that [`unrun_note`] quotes.
const NOTE_ARGUMENTS_CHARS: usize = 120;

/// Most characters of the result's first line that [`unrun_note`] quotes.
const NOTE_RESULT_CHARS: usize = 160;

/// What a wait says of the earlier call that did not run: the call as the model wrote it, and the
/// first line of its result.
fn unrun_note(call: &ToolCall, result: &ToolResultMessage) -> String {
    let arguments = serde_json::to_string(&call.arguments).unwrap_or_default();
    let why = result
        .content
        .iter()
        .find_map(|part| match part {
            UserContent::Text(text) => text.text.lines().next(),
            UserContent::Image(_) => None,
        })
        .unwrap_or_default();
    let arguments: String = arguments.chars().take(NOTE_ARGUMENTS_CHARS).collect();
    let why: String = why.chars().take(NOTE_RESULT_CHARS).collect();
    format!("{} {arguments} did not run: {why}", call.name)
}

/// The steering half of one batch: the peek at the queue that never drains it, and the per-call
/// signals a queued message fires. A call that did not run fires the signals of the pure waits after
/// it, with no message queued. A pure wait's signal ends its call. A call with a side effect
/// gets one too when `chat.interruptMode` is `immediate` (the default, so a shell can background
/// itself and the message reaches the model now) or when the message was sent forced
/// (`Agent::steer_now`), whatever the mode. A plain message under `wait` leaves those calls to
/// finish.
struct Steering<'a> {
    queued: &'a dyn Fn() -> bool,
    forced: &'a dyn Fn() -> bool,
    poll: Duration,
    soft: bool,
    /// The signals of the batch's pure waits, which a queued message always ends, each with its call's
    /// index.
    waiting: Vec<(usize, Steer)>,
    /// The signals of the batch's calls with a side effect, which the others rule fires.
    others: Vec<CancellationToken>,
    /// Set once the waiting signals fired.
    fired: bool,
    /// Set once the others signals fired.
    others_fired: bool,
    /// The note of the first call that did not run. A wait launched after it ends at once.
    refused: Option<String>,
    /// The batch's earliest call that did not run so far, with its index and note. A call a hook
    /// rewrites into a wait after its launch reads it through its `Steer`.
    earliest: Rc<RefCell<Option<(usize, String)>>>,
}

impl<'a> Steering<'a> {
    fn new(
        policy: &ToolPolicy,
        queued: &'a dyn Fn() -> bool,
        forced: &'a dyn Fn() -> bool,
    ) -> Self {
        Self {
            queued,
            forced,
            poll: policy.steer_poll,
            soft: policy.interrupt_mode == InterruptMode::Immediate,
            waiting: Vec::new(),
            others: Vec::new(),
            fired: false,
            others_fired: false,
            refused: None,
            earliest: Rc::default(),
        }
    }

    /// The signal for the call at `index`, kept here until a queued message or a call that did not run
    /// fires it. The queue is peeked before each call launches, so a message already queued ends a call
    /// that launches after it the same way it ends the calls already running. A wait launched after a
    /// call that did not run is handed a fired signal.
    fn token(&mut self, index: usize, interruptible: bool) -> Steer {
        self.fire_if_queued();
        let steer = Steer {
            token: CancellationToken::new(),
            note: Rc::default(),
            index,
            earliest: Rc::clone(&self.earliest),
        };
        let ends_now = (self.queued)()
            && ((interruptible && self.fired)
                || ((self.soft || (self.forced)()) && self.others_fired));
        if ends_now {
            steer.token.cancel();
        }
        if interruptible {
            if let Some(note) = &self.refused {
                steer.refuse(note);
            }
            self.waiting.push((index, steer.clone()));
        } else {
            self.others.push(steer.token.clone());
        }
        steer
    }

    /// Records the result of the call at `index`. A call that did not run is the one with no duration,
    /// and the waits after it end, since the model placed them behind work that never started.
    fn record(&mut self, results: &mut BatchResults<'_, '_>, index: usize, settled: Finalized) {
        if settled.message.duration_ms.is_none() {
            self.refuse(index, unrun_note(results.calls[index], &settled.message));
        }
        results.record(index, settled);
    }

    /// Ends the waits placed after the call at `index`, which did not run: those in flight now, and
    /// those launched later. A wait placed before it goes on, and so does a call with a side effect.
    /// The call also becomes the batch's earliest unrun call when no earlier one is recorded.
    fn refuse(&mut self, index: usize, note: String) {
        for (at, steer) in &self.waiting {
            if *at > index {
                steer.refuse(&note);
            }
        }
        let mut earliest = self.earliest.borrow_mut();
        if !matches!(&*earliest, Some((at, _)) if *at < index) {
            *earliest = Some((index, note.clone()));
        }
        self.refused.get_or_insert(note);
    }

    /// Whether a queued message can still end something in this batch.
    fn watching(&self) -> bool {
        (!self.waiting.is_empty() && !self.fired) || (!self.others.is_empty() && !self.others_fired)
    }

    /// Fires the batch's signals when a message is queued: the waiting ones once, the others once
    /// the rule allows it. A second message of the same batch reaches the model at the boundary
    /// the first one opens.
    fn fire_if_queued(&mut self) {
        if !(self.queued)() {
            return;
        }
        if !self.fired {
            self.fired = true;
            for (_, steer) in &self.waiting {
                steer.token.cancel();
            }
        }
        if !self.others_fired && (self.soft || (self.forced)()) {
            self.others_fired = true;
            for token in &self.others {
                token.cancel();
            }
        }
    }

    /// Waits until fewer than `limit` calls are in flight, recording each call that settles on the
    /// way and asking for a steering message every `poll` while it waits.
    async fn settle_until<F>(
        &mut self,
        running: &mut FuturesUnordered<F>,
        results: &mut BatchResults<'_, '_>,
        limit: usize,
    ) where
        F: Future<Output = (usize, Finalized)>,
    {
        while running.len() >= limit {
            tokio::select! {
                settled = running.next() => {
                    let Some((index, settled)) = settled else {
                        break;
                    };
                    self.record(results, index, settled);
                }
                () = tokio::time::sleep(self.poll), if self.watching() && !self.poll.is_zero() => self.fire_if_queued(),
            }
        }
    }
}

/// The calls of a truncated reply are not run: their arguments may be cut off mid-object.
/// Each gets an error result telling the model to re-issue it.
fn fail_truncated(
    calls: &[&ToolCall],
    tools: &[Box<dyn AgentTool>],
    alias: Option<crate::hooks::ToolAlias>,
    context: &mut Context,
    events: &Events<'_>,
) -> Vec<Finalized> {
    let mut finalized = Vec::with_capacity(calls.len());
    for &call in calls {
        emit_start(call, events);
        let result = AgentToolResult::error(format!(
            "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
            call.name
        ));
        let recorded = recorded_name(tools, alias, &call.name);
        let settled = settle(call, recorded, result, None, events);
        commit(&settled.message, context, events);
        finalized.push(settled);
    }
    finalized
}

/// Answers the calls a spent budget no longer covers. Each gets an error result naming the
/// budget, so the transcript still holds one result per call, in call order.
fn refuse(
    calls: &[&ToolCall],
    tools: &[Box<dyn AgentTool>],
    alias: Option<crate::hooks::ToolAlias>,
    reason: &str,
    context: &mut Context,
    events: &Events<'_>,
) -> Vec<Finalized> {
    let mut finalized = Vec::with_capacity(calls.len());
    for &call in calls {
        emit_start(call, events);
        let result = AgentToolResult::error(format!(
            "Tool call \"{}\" was not executed: {reason}",
            call.name
        ));
        let recorded = recorded_name(tools, alias, &call.name);
        let settled = settle(call, recorded, result, None, events);
        commit(&settled.message, context, events);
        finalized.push(settled);
    }
    finalized
}

enum Prepared<'t> {
    Immediate(AgentToolResult),
    Ready {
        tool: &'t dyn AgentTool,
        args: JsonObject,
    },
}

/// The tool name a result records for a call that no registered tool matches, by its exact name or
/// an alias. The name the model wrote is not a tool, so it never becomes the name the transcript and
/// the metrics count under.
const UNREGISTERED_TOOL: &str = "(unregistered)";

/// The registered tool a call names. The exact name comes first, so an extension tool named like an
/// alias keeps its name. A model may call a tool by an alias; the definition carries the tool's own
/// name.
pub(crate) fn find_tool<'t>(
    tools: &'t [Box<dyn AgentTool>],
    alias: Option<crate::hooks::ToolAlias>,
    name: &str,
) -> Option<&'t dyn AgentTool> {
    let by_name = |name: &str| {
        tools
            .iter()
            .find(|tool| tool.definition().name == name)
            .map(|tool| &**tool)
    };
    by_name(name).or_else(|| alias.and_then(|alias| alias(name)).and_then(by_name))
}

/// Whether a call of a host batch may run beside the other calls of its batch. It reads the arguments
/// the way `prepare` does, so it gives the answer the model-issued batch gate gives. A name no tool
/// answers to is not safe.
pub(crate) fn concurrency_safe(
    tools: &[Box<dyn AgentTool>],
    alias: Option<crate::hooks::ToolAlias>,
    secrets: Option<&Secrets>,
    name: &str,
    mut arguments: JsonObject,
) -> bool {
    let Some(tool) = find_tool(tools, alias, name) else {
        return false;
    };
    if let Some(secrets) = secrets {
        secrets.restore_arguments(&mut arguments);
    }
    strip_intent(&tool.definition().parameters, &mut arguments);
    let mut args = tool.prepare_arguments(arguments);
    normalize_arguments(&tool.definition().parameters, &mut args);
    tool.is_concurrency_safe(&args)
}

/// The name a result records: the registered name of the tool the call names, or `UNREGISTERED_TOOL`
/// when none matches.
fn recorded_name<'t>(
    tools: &'t [Box<dyn AgentTool>],
    alias: Option<crate::hooks::ToolAlias>,
    name: &str,
) -> &'t str {
    find_tool(tools, alias, name).map_or(UNREGISTERED_TOOL, |tool| tool.definition().name.as_str())
}

/// A failure here is an error result, not a tool run: the model sees the reason and the loop
/// continues.
fn prepare<'t>(
    tools: &'t [Box<dyn AgentTool>],
    alias: Option<crate::hooks::ToolAlias>,
    call: &ToolCall,
    cancel: &CancellationToken,
    aborted: &str,
    secrets: Option<&Secrets>,
) -> Prepared<'t> {
    if cancel.is_cancelled() {
        return Prepared::Immediate(AgentToolResult::error(aborted.into()));
    }
    if let Some(error) = &call.arguments_error {
        let (reason, _) = frank_ai::wire::split_raw_arguments(error);
        if call.name == "yield" {
            return Prepared::Immediate(AgentToolResult::error(format!(
                "Tool call \"yield\" was not executed: {reason}. Nothing of your report arrived; send the whole report again in one yield call. The text that did arrive was kept as {} in this lane's folder.",
                frank_ai::wire::refused_yield_file_name(&call.id)
            )));
        }
        return Prepared::Immediate(AgentToolResult::error(format!(
            "Tool call \"{}\" was not executed: {reason}. Re-issue it with complete arguments.",
            call.name
        )));
    }
    let Some(tool) = find_tool(tools, alias, &call.name) else {
        let suggestion = tools
            .iter()
            .map(|tool| tool.definition().name.clone())
            .find(|name| {
                name.replace('-', "_")
                    .eq_ignore_ascii_case(&call.name.replace('-', "_"))
            });
        let message = match suggestion {
            Some(name) => format!(
                "Tool {} not found. Did you mean \"{name}\"? Tool names are case-sensitive.",
                call.name
            ),
            None => format!("Tool {} not found", call.name),
        };
        return Prepared::Immediate(AgentToolResult::error(message));
    };
    let mut arguments = call.arguments.clone();
    if let Some(secrets) = secrets {
        secrets.restore_arguments(&mut arguments);
    }
    strip_intent(&tool.definition().parameters, &mut arguments);
    let mut args = tool.prepare_arguments(arguments);
    normalize_arguments(&tool.definition().parameters, &mut args);
    match validate(tool.definition(), &args) {
        Ok(()) => Prepared::Ready { tool, args },
        Err(message) => Prepared::Immediate(AgentToolResult::error(message)),
    }
}

/// Turns a call's arguments into what `schema` asks for, as `prepare` does before a tool runs: a null
/// for a property that is not required is dropped, and a string that holds the wanted value is read.
pub fn normalize_arguments(schema: &Value, args: &mut JsonObject) {
    let mut value = Value::Object(std::mem::take(args));
    normalize_value(schema, &mut value);
    if let Value::Object(object) = value {
        *args = object;
    }
}

/// The JSON array or object a string holds, when the schema asks for that type. Only closing `}`
/// and `]` characters, and whitespace, may follow the value: any other tail leaves the text as it
/// was, so validation refuses it.
fn container_from_text(schema: &Value, text: &str) -> Option<Value> {
    let trimmed = text.trim();
    let mut stream = serde_json::Deserializer::from_str(trimmed).into_iter::<Value>();
    let parsed = stream.next()?.ok()?;
    let fits = match schema.get("type").and_then(Value::as_str)? {
        "array" => parsed.is_array(),
        "object" => parsed.is_object(),
        _ => return None,
    };
    let tail = &trimmed[stream.byte_offset()..];
    let closers_only = tail
        .chars()
        .all(|c| c.is_whitespace() || matches!(c, '}' | ']'));
    (fits && closers_only).then_some(parsed)
}

fn normalize_value(schema: &Value, value: &mut Value) {
    if let Some(parsed) = value
        .as_str()
        .and_then(|text| container_from_text(schema, text))
    {
        *value = parsed;
    }
    if let Some(properties) = schema.get("properties").and_then(Value::as_object)
        && let Some(object) = value.as_object_mut()
    {
        let required = schema.get("required").and_then(Value::as_array);
        for (name, property) in properties {
            let is_required =
                required.is_some_and(|names| names.iter().any(|v| v.as_str() == Some(name)));
            if !is_required && object.get(name).is_some_and(Value::is_null) {
                object.remove(name);
            } else if let Some(child) = object.get_mut(name) {
                normalize_value(property, child);
            }
        }
    }
    if let Some(items) = schema.get("items")
        && let Some(array) = value.as_array_mut()
    {
        for child in array {
            normalize_value(items, child);
        }
    }
    if let Some(text) = value.as_str() {
        let converted = match schema.get("type").and_then(Value::as_str) {
            Some("boolean") => match text {
                "true" => Some(Value::Bool(true)),
                "false" => Some(Value::Bool(false)),
                _ => None,
            },
            Some("integer") => text
                .trim()
                .parse::<i64>()
                .map(Value::from)
                .ok()
                .or_else(|| text.trim().parse::<u64>().map(Value::from).ok()),
            Some("number") => text
                .trim()
                .parse::<i64>()
                .map(Value::from)
                .ok()
                .or_else(|| text.trim().parse::<u64>().map(Value::from).ok())
                .or_else(|| {
                    text.trim()
                        .parse::<f64>()
                        .ok()
                        .and_then(serde_json::Number::from_f64)
                        .map(Value::Number)
                }),
            _ => None,
        };
        if let Some(converted) = converted {
            *value = converted;
        }
    }
}

/// A compiled validator with the schema it was compiled from.
type ValidatorEntry = (Value, Arc<jsonschema::Validator>);

/// Compiled tool-argument validators, keyed by the FNV-1a hash of each schema's compact JSON. An entry keeps
/// the schema it was compiled from, and a hit is confirmed with `==`. That comparison ignores object key order,
/// so two schemas that differ only in key order share a validator when their hashes collide; they give the same
/// accept and reject verdicts. A colliding schema with other content replaces the entry, which costs one recompile.
static VALIDATORS: LazyLock<Mutex<HashMap<u32, ValidatorEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn validators() -> MutexGuard<'static, HashMap<u32, ValidatorEntry>> {
    VALIDATORS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The compiled validator for a tool's schema. It is keyed on the schema, never on the tool's name, so a
/// changed tool list cannot reuse a validator compiled from an older schema. Only a successful compile is kept.
fn compiled(tool: &Tool) -> Result<Arc<jsonschema::Validator>, String> {
    let mut hasher = Fnv1a32::new();
    serde_json::to_writer(&mut hasher, &tool.parameters).map_err(|error| {
        format!(
            "Could not hash the parameter schema of tool \"{}\": {error}",
            tool.name
        )
    })?;
    let key = hasher.finish();
    let cached = validators()
        .get(&key)
        .filter(|(schema, _)| *schema == tool.parameters)
        .map(|(_, validator)| Arc::clone(validator));
    if let Some(validator) = cached {
        return Ok(validator);
    }
    let validator = Arc::new(jsonschema::validator_for(&tool.parameters).map_err(|error| {
        format!(
            "Invalid parameter schema for tool \"{}\": {error}",
            tool.name
        )
    })?);
    validators().insert(key, (tool.parameters.clone(), Arc::clone(&validator)));
    Ok(validator)
}

/// The message's shape is fixed by the validation error format the model reads.
fn validate(tool: &Tool, args: &JsonObject) -> Result<(), String> {
    let validator = compiled(tool)?;
    let arguments = Value::Object(args.clone());
    let errors: Vec<String> = validator
        .iter_errors(&arguments)
        .map(|error| format!("  - {}: {error}", issue_path(&error)))
        .collect();
    if errors.is_empty() {
        return Ok(());
    }
    let received = serde_json::to_string_pretty(&arguments).map_err(|error| {
        format!(
            "Could not render the arguments of tool \"{}\": {error}",
            tool.name
        )
    })?;
    Err(format!(
        "Validation failed for tool \"{}\":\n{}\n\nReceived arguments:\n{received}",
        tool.name,
        errors.join("\n")
    ))
}

/// A violation's argument path: the JSON Pointer's segments joined with `.`, and `root` for the
/// whole argument object. A missing required property is named by its own path.
fn issue_path(error: &jsonschema::ValidationError<'_>) -> String {
    let base = error
        .instance_path()
        .as_str()
        .strip_prefix('/')
        .unwrap_or_default()
        .replace('/', ".");
    if let jsonschema::error::ValidationErrorKind::Required { property } = error.kind() {
        let name = property
            .as_str()
            .map_or_else(|| property.to_string(), str::to_owned);
        return if base.is_empty() {
            name
        } else {
            format!("{base}.{name}")
        };
    }
    if base.is_empty() {
        "root".to_owned()
    } else {
        base
    }
}

/// Runs `work` and, each time it is polled, emits the events that the nested calls of the running tool
/// sent since the last poll, in the order they were sent. Any still queued go out before `work`'s output
/// is returned.
async fn forward_nested<T>(events: &Events<'_>, work: impl Future<Output = T>) -> T {
    let Some(nested) = events.nested else {
        return work.await;
    };
    let mut work = pin!(work);
    poll_fn(|cx| {
        let output = work.as_mut().poll(cx);
        loop {
            let next = nested.borrow_mut().poll_recv(cx);
            let Poll::Ready(Some(mut event)) = next else {
                break;
            };
            event.mark_nested();
            events.emit(event);
        }
        output
    })
    .await
}

/// Times `execute`. An `Err` from the tool becomes an error result, timed the same way.
/// Each partial result the tool reports goes to `events` as a `ToolExecutionUpdate`. A cancel stops
/// the call at once whatever the tool is doing; the policy's budget, else the tool's own, bounds it
/// in addition.
#[allow(clippy::too_many_arguments)]
async fn run_tool(
    tool: &dyn AgentTool,
    call: &ToolCall,
    args: &JsonObject,
    cancel: &CancellationToken,
    steer: &Steer,
    events: &Events<'_>,
    policy: &ToolPolicy,
    aborted: &str,
) -> (AgentToolResult, u64) {
    let started = Instant::now();
    let on_update = |mut partial: AgentToolResult| {
        if let Some(secrets) = events.secrets {
            secrets.obfuscate_output(&mut partial.content, &mut partial.details);
        }
        events.emit(AgentEvent::ToolExecutionUpdate {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            args: call.arguments.clone(),
            content: partial.content,
            details: partial.details,
        });
    };
    let budget = policy.timeout.or_else(|| tool.timeout());
    let work = async {
        match budget {
            None => {
                run_unbudgeted(
                    tool,
                    call,
                    args,
                    cancel,
                    steer,
                    &on_update,
                    policy.stop_grace,
                    aborted,
                )
                .await
            }
            Some(budget) => {
                run_within(
                    tool,
                    call,
                    args,
                    cancel,
                    steer,
                    &on_update,
                    budget,
                    policy.stop_grace,
                    aborted,
                )
                .await
            }
        }
    };
    let result = forward_nested(events, work).await;
    // Rounds to the nearest millisecond.
    let duration_ms =
        u64::try_from((started.elapsed().as_micros() + 500) / 1000).unwrap_or(u64::MAX);
    (result, duration_ms)
}

/// Runs one prepared call through its hooks: the `before` chain, the tool, then the `after` chain
/// over the result. A block, an answer, a cancel, or a rewrite that fails re-validation holds the
/// result in place of the tool, which then does not run. A call no tool ran has no duration.
#[allow(clippy::too_many_arguments)]
async fn run_ready(
    tool: &dyn AgentTool,
    call: &ToolCall,
    args: JsonObject,
    parent: Option<&str>,
    cancel: &CancellationToken,
    steer: &Steer,
    events: &Events<'_>,
    policy: &ToolPolicy,
    hooks: &Hooks,
    aborted: &str,
) -> (AgentToolResult, Option<u64>) {
    if hooks.call.is_empty() {
        let (result, duration_ms) =
            run_tool(tool, call, &args, cancel, steer, events, policy, aborted).await;
        return (result, Some(duration_ms));
    }
    let mut view = call.clone();
    view.name = tool.definition().name.clone();
    view.arguments = args.clone();
    let mut args = args;
    let mut rewritten = false;
    let mut held = None;
    let mut contexts = Vec::new();
    for hook in hooks.call.iter() {
        let verdict = tokio::select! {
            verdict = hook.before(&view, parent, cancel) => verdict,
            () = cancel.cancelled() => {
                held = Some(AgentToolResult::error(aborted.to_owned()));
                break;
            }
        };
        match verdict {
            HookVerdict::Pass => {}
            HookVerdict::Context(text) => contexts.push(text),
            HookVerdict::Rewrite(mut arguments) => {
                strip_intent(&tool.definition().parameters, &mut arguments);
                normalize_arguments(&tool.definition().parameters, &mut arguments);
                view.arguments = arguments.clone();
                args = arguments;
                rewritten = true;
            }
            HookVerdict::Answer(result) => {
                held = Some(result);
                break;
            }
            HookVerdict::Block(reason) => {
                held = Some(AgentToolResult::error(if reason.is_empty() {
                    "Tool execution was blocked".to_owned()
                } else {
                    reason.to_string()
                }));
                break;
            }
        }
    }
    // A cancel that lands while a hook is pending wins over whatever the hooks returned.
    let rejected = match held {
        _ if cancel.is_cancelled() => Some(AgentToolResult::error(aborted.to_owned())),
        Some(result) => Some(result),
        None if rewritten => validate(tool.definition(), &args)
            .err()
            .map(AgentToolResult::error),
        None => None,
    };
    let (mut result, duration_ms) = match rejected {
        Some(result) => (result, None),
        None => {
            if rewritten {
                steer.refuse_rewritten_wait(tool.interruptible(&args));
            }
            let (result, duration_ms) =
                run_tool(tool, call, &args, cancel, steer, events, policy, aborted).await;
            (result, Some(duration_ms))
        }
    };
    for hook in hooks.call.iter() {
        let verdict = tokio::select! {
            verdict = hook.after(&view, parent, &result, cancel) => verdict,
            () = cancel.cancelled() => break,
        };
        match verdict {
            AfterVerdict::Pass => {}
            AfterVerdict::Edit(edit) => {
                if let Some(content) = edit.content {
                    result.content = content;
                }
                if let Some(details) = edit.details {
                    result.details = Some(details);
                }
                if let Some(is_error) = edit.is_error {
                    result.is_error = is_error;
                }
            }
            AfterVerdict::Replace(replacement) => result = replacement,
        }
    }
    if duration_ms.is_some() && !contexts.is_empty() {
        let text = contexts.join("\n");
        result
            .content
            .insert(0, UserContent::Text(TextContent { text }));
    }
    (result, duration_ms)
}

/// One call outside a turn, through the same hooks as a model call. Its events go to `shown` when it
/// has one, and to no one otherwise: a call whose tool shows a card sends its start, its progress and
/// its end, and the loop of the run that made it emits them.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn call_tool_once(
    tools: &[Box<dyn AgentTool>],
    policy: &ToolPolicy,
    alias: Option<crate::hooks::ToolAlias>,
    hooks: &Hooks,
    call: ToolCall,
    parent: Option<&str>,
    cancel: &CancellationToken,
    aborted: &str,
    secrets: Option<&Secrets>,
    shown: Option<&UnboundedSender<AgentEvent>>,
) -> AgentToolResult {
    let mut forward = |event: AgentEvent| {
        if let Some(shown) = shown {
            // The receiver lives in the run's loop; it is gone only once that run has ended.
            let _ = shown.send(event);
        }
    };
    let sink: &mut dyn FnMut(AgentEvent) = &mut forward;
    let events = Events {
        sink: RefCell::new(sink),
        secrets,
        nested: None,
    };
    // A call a hook makes is no part of a batch, so no steering message reaches it.
    let steer = Steer::default();
    let showing = shown.is_some();
    let mut result = match prepare(tools, alias, &call, cancel, aborted, secrets) {
        Prepared::Immediate(result) => result,
        Prepared::Ready { tool, args } => {
            if showing {
                emit_start(&call, &events);
            }
            let (result, duration_ms) = run_ready(
                tool, &call, args, parent, cancel, &steer, &events, policy, hooks, aborted,
            )
            .await;
            if showing {
                settle(
                    &call,
                    tool.definition().name.as_str(),
                    result.clone(),
                    duration_ms,
                    &events,
                );
            }
            result
        }
    };
    if let Some(secrets) = secrets {
        secrets.obfuscate_output(&mut result.content, &mut result.details);
    }
    result
}

/// Runs one call that has no budget until it finishes or the run is cancelled. A cancel gives the
/// call `stop_grace` to return its own outcome, then drops it and answers the aborted text.
#[allow(clippy::too_many_arguments)]
async fn run_unbudgeted(
    tool: &dyn AgentTool,
    call: &ToolCall,
    args: &JsonObject,
    cancel: &CancellationToken,
    steer: &Steer,
    on_update: ToolUpdate<'_>,
    stop_grace: Duration,
    aborted: &str,
) -> AgentToolResult {
    let child = cancel.child_token();
    let signals = CallSignals {
        cancel: &child,
        steer: &steer.token,
        steer_note: &steer.note,
    };
    let mut running = tool.execute_with(&call.id, args, signals, on_update);
    tokio::select! {
        outcome = &mut running => into_result(outcome),
        () = cancel.cancelled() => {
            child.cancel();
            stop_within_grace(&mut running, stop_grace, aborted).await
        }
    }
}

/// Runs one call under its budget. A result that arrives before the budget expires is the tool's
/// own. When the budget expires first, the call is cancelled and given `stop_grace` to stop. The
/// loop then answers the aborted text if the run itself was cancelled, and the timeout error
/// otherwise, whatever the tool returned. A cancel before the budget gives the call the same
/// `stop_grace`, and answers the aborted text if the call is still running when it ends.
#[allow(clippy::too_many_arguments)]
async fn run_within(
    tool: &dyn AgentTool,
    call: &ToolCall,
    args: &JsonObject,
    cancel: &CancellationToken,
    steer: &Steer,
    on_update: ToolUpdate<'_>,
    budget: Duration,
    stop_grace: Duration,
    aborted: &str,
) -> AgentToolResult {
    let child = cancel.child_token();
    let signals = CallSignals {
        cancel: &child,
        steer: &steer.token,
        steer_note: &steer.note,
    };
    let mut running = tool.execute_with(&call.id, args, signals, on_update);
    let expired = std::pin::pin!(tokio::time::sleep(budget));
    tokio::select! {
        outcome = &mut running => into_result(outcome),
        () = cancel.cancelled() => {
            child.cancel();
            stop_within_grace(&mut running, stop_grace, aborted).await
        }
        () = expired => {
            child.cancel();
            let _ = tokio::time::timeout(stop_grace, &mut running).await;
            if cancel.is_cancelled() {
                AgentToolResult::error(aborted.to_owned())
            } else {
                AgentToolResult::error(format!(
                    "Tool \"{}\" did not finish within {} seconds and was stopped.",
                    call.name,
                    budget.as_secs_f64()
                ))
            }
        }
    }
}

/// Gives a call the run cancelled `stop_grace` to return its own outcome: a bash command returns the
/// output it printed with its abort notice. A call still running when the grace ends is dropped and
/// answers the aborted text.
async fn stop_within_grace(
    running: &mut BoxFuture<'_, Result<AgentToolResult>>,
    stop_grace: Duration,
    aborted: &str,
) -> AgentToolResult {
    match tokio::time::timeout(stop_grace, running).await {
        Ok(outcome) => into_result(outcome),
        Err(_) => AgentToolResult::error(aborted.to_owned()),
    }
}

fn into_result(outcome: Result<AgentToolResult>) -> AgentToolResult {
    match outcome {
        Ok(result) => result,
        Err(error) => AgentToolResult::error(format!("{error:#}")),
    }
}

fn emit_start(call: &ToolCall, events: &Events<'_>) {
    events.emit(AgentEvent::ToolExecutionStart {
        tool_call_id: call.id.clone(),
        tool_name: call.name.clone(),
        args: call.arguments.clone(),
        nested: false,
    });
}

/// Builds the result message and emits the end event. `resolved` is the name the result records:
/// the registered tool's name, or `UNREGISTERED_TOOL`. `duration_ms` is the time the tool took to
/// run, or `None` when the call never ran. Message events come later, in `commit`, so parallel
/// results can be committed in source order.
fn settle(
    call: &ToolCall,
    resolved: &str,
    result: AgentToolResult,
    duration_ms: Option<u64>,
    events: &Events<'_>,
) -> Finalized {
    let details = classified_details(
        result.details,
        crate::accounting::classify(resolved, &call.arguments),
    );
    let mut message = ToolResultMessage {
        tool_call_id: call.id.clone(),
        tool_name: resolved.to_owned(),
        content: result.content.clone(),
        details: details.clone(),
        is_error: result.is_error,
        timestamp: now_ms(),
        duration_ms,
    };
    // Masked here, before the end event and the commit: the transcript, the session file and the
    // provider all read the same message.
    if let Some(secrets) = events.secrets {
        secrets.obfuscate_tool_result(&mut message);
    }
    let terminate = result.terminate;
    events.emit(AgentEvent::ToolExecutionEnd {
        tool_call_id: call.id.clone(),
        tool_name: resolved.to_owned(),
        result: message.clone(),
        duration_ms,
        nested: false,
    });
    Finalized { message, terminate }
}

/// Adds the call's class to the result's details, so a transcript says whether the run wrote
/// anything without re-reading the tools. A details value that is not an object is kept under
/// `value` rather than dropped.
fn classified_details(
    details: Option<Value>,
    class: crate::accounting::CallClass,
) -> Option<Value> {
    let mut object = match details {
        Some(Value::Object(object)) => object,
        Some(other) => {
            let mut object = serde_json::Map::new();
            object.insert("value".to_owned(), other);
            object
        }
        None => serde_json::Map::new(),
    };
    object.insert(
        "callClass".to_owned(),
        Value::String(class.as_str().to_owned()),
    );
    Some(Value::Object(object))
}

fn commit(message: &ToolResultMessage, context: &mut Context, events: &Events<'_>) {
    append(Message::ToolResult(message.clone()), context, events);
}

/// Applies `edit` to the first user message whose text equals `edit.before`, then emits
/// `BriefAmended` with the edited message's timestamp, if one was found. The loop emits it so the
/// transcript and the session edit that same message.
fn apply_brief_edit(
    edit: BriefEdit,
    context: &mut Context,
    events: &Events<'_>,
    cache_prefix: &RefCell<Option<CachePrefix>>,
) {
    let target = context
        .messages
        .iter_mut()
        .find_map(|message| match message {
            Message::User(user) if user_text(&user.content) == edit.before => Some(user),
            _ => None,
        });
    let message_timestamp = target.map(|user| {
        replace_user_text(&mut user.content, &edit.after);
        user.timestamp
    });
    if message_timestamp.is_some() {
        *cache_prefix.borrow_mut() = None;
    }
    events.emit(AgentEvent::BriefAmended {
        edit,
        applied: message_timestamp.is_some(),
        message_timestamp,
    });
}

/// The text of a user message: its text content, or its text parts joined in order.
pub(crate) fn user_text(content: &UserMessageContent) -> String {
    match content {
        UserMessageContent::Text(text) => text.clone(),
        UserMessageContent::Blocks(parts) => parts
            .iter()
            .filter_map(|part| match part {
                UserContent::Text(text) => Some(text.text.as_str()),
                UserContent::Image(_) => None,
            })
            .collect(),
    }
}

/// Replaces a user message's text with `text`. Blocks keep their images, after the new text.
pub(crate) fn replace_user_text(content: &mut UserMessageContent, text: &str) {
    match content {
        UserMessageContent::Text(current) => *current = text.to_owned(),
        UserMessageContent::Blocks(parts) => {
            parts.retain(|part| matches!(part, UserContent::Image(_)));
            parts.insert(
                0,
                UserContent::Text(TextContent {
                    text: text.to_owned(),
                }),
            );
        }
    }
}

/// Puts a message the loop adds to the transcript, announcing it as the loop announces every message.
fn append(message: Message, context: &mut Context, events: &Events<'_>) {
    let message = events.masked(message);
    events.emit(AgentEvent::MessageStart {
        message: message.clone(),
    });
    events.emit(AgentEvent::MessageEnd {
        message: message.clone(),
    });
    context.messages.push(message);
}
