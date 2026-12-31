//! The stateful agent (L2): owns the transcript, the steering and follow-up queues, the run
//! lifecycle, and the listeners. It drives the loop and reduces the loop's events into
//! `AgentState`.
//!
//! Hooks arrive through `AgentOptions::hooks`, and the `context` and `context_with_system` hooks
//! may rewrite a request's messages. No context conversion, no request preparation, no API key
//! lookup, no thinking budgets or transport, no session id. Listeners are synchronous.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use frank_ai::cache::CachePrefix;
use frank_ai::loop_guard::LoopGuardConfig;
use frank_ai::retry::{ProviderError, RetryPolicy};
use frank_types::now_ms;
use frank_types::{
    AgentEvent, AssistantContent, AssistantMessage, AssistantMessageEvent, BriefEdit, Context,
    FailureCode, Ledger, Message, StopReason, TextContent, ThinkingLevel, Tool, ToolCall, Usage,
    UserMessage, UserMessageContent,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::agent_loop::{
    AgentLoopConfig, BadReplyPolicy, PAUSE_NOTICE_TYPE, RequestSettings, agent_loop,
    agent_loop_continue, call_tool_once, concurrency_safe,
};
use crate::hooks::{Hooks, shape_request};
use crate::large_output::OutputBudget;
use crate::offered_definitions::{offered_units, wire_units};
use crate::rule_scan::{Reach, reaches};
use crate::run_guard::RunGuard;
use crate::secrets::Secrets;
use crate::stream::{OutageWait, StreamFn};
use frank_tool_trait::budget::Budget;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolPolicy};
use frank_types::{JsonObject, QueueMode};

/// A queue of messages waiting for the loop to pick them up. `forced` runs alongside `messages`:
/// each message knows whether it is a forced steer (`Agent::steer_now`). A forced message queues
/// ahead of the plain ones, so the forced messages are always the queue's prefix.
struct PendingQueue {
    messages: Vec<Message>,
    /// Hidden model notes that travel with the message at the same index, delivered before it in
    /// the same drain so one-at-a-time mode still sends the note with the typed message.
    notes: Vec<Vec<Message>>,
    forced: Vec<bool>,
    mode: QueueMode,
}

impl PendingQueue {
    fn new(mode: QueueMode) -> Self {
        Self {
            messages: Vec::new(),
            notes: Vec::new(),
            forced: Vec::new(),
            mode,
        }
    }

    /// Queues `message` at the end, or, when `forced`, after the forced messages already queued.
    fn push(&mut self, message: Message, forced: bool) {
        self.push_with_notes(message, Vec::new(), forced);
    }

    /// Queues `message` with hidden notes delivered just before it in the same drain.
    fn push_with_notes(&mut self, message: Message, notes: Vec<Message>, forced: bool) {
        let at = if forced {
            self.forced.iter().take_while(|flag| **flag).count()
        } else {
            self.messages.len()
        };
        self.messages.insert(at, message);
        self.notes.insert(at, notes);
        self.forced.insert(at, forced);
    }

    /// Takes the newest queued message and its notes off the end of the queue.
    fn pop_newest(&mut self) -> Option<(Message, Vec<Message>)> {
        self.forced.pop();
        let notes = self.notes.pop().unwrap_or_default();
        self.messages.pop().map(|message| (message, notes))
    }

    /// Whether the message the next drain takes is a forced steer.
    fn head_forced(&self) -> bool {
        self.forced.first().copied().unwrap_or(false)
    }

    fn take_len(&self) -> usize {
        match self.mode {
            QueueMode::All => self.messages.len(),
            QueueMode::OneAtATime => self.messages.len().min(1),
        }
    }

    fn drain(&mut self) -> Vec<Message> {
        let n = self.take_len();
        self.forced.drain(..n);
        let messages = self.messages.drain(..n);
        let notes = self.notes.drain(..n);
        let mut out = Vec::new();
        for (message, note) in messages.zip(notes) {
            out.extend(note);
            out.push(message);
        }
        out
    }

    fn clear(&mut self) {
        self.messages.clear();
        self.notes.clear();
        self.forced.clear();
    }

    /// Takes the old queue's entries without changing this queue's drain mode.
    fn take_entries_from(&mut self, old: &mut Self) {
        self.messages = std::mem::take(&mut old.messages);
        self.notes = std::mem::take(&mut old.notes);
        self.forced = std::mem::take(&mut old.forced);
    }

    /// Removes each message `remove` accepts and keeps the rest in order.
    fn retain(&mut self, mut remove: impl FnMut(&Message) -> bool) {
        let messages = std::mem::take(&mut self.messages);
        let notes = std::mem::take(&mut self.notes);
        let forced = std::mem::take(&mut self.forced);
        for ((message, note), flag) in messages.into_iter().zip(notes).zip(forced) {
            if !remove(&message) {
                self.messages.push(message);
                self.notes.push(note);
                self.forced.push(flag);
            }
        }
    }
}

/// The size of the queued steering and follow-up messages, counted without cloning them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuedStats {
    pub steering: usize,
    pub follow_up: usize,
    /// The text bytes of the queue: `estimate_bytes` less the images.
    pub bytes: u64,
    pub image_bytes: u64,
}

/// The model a reply is attributed to. A failure message carries all three.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRef {
    pub api: String,
    pub provider: String,
    pub id: String,
}

/// The transcript and the status of the run, as the events have reduced them.
#[derive(Default)]
pub(super) struct Transcript {
    /// While a run holds the history in its `Context` this is empty. All messages are back at
    /// `RunGuard::restore`, before the failure reply and `AgentEnd`, or on a dropped run.
    pub(super) messages: Vec<Message>,
    pub(super) error_message: Option<String>,
    /// True while a run holds the history in its `Context`.
    pub(super) held_by_run: bool,
    /// The estimated bytes of the run's finished messages, summed as they end, for
    /// `resident_bytes`.
    pub(super) run_finished_bytes: u64,
    /// How many of the run's finished messages are in its `Context`.
    pub(super) run_in_context: usize,
    /// The run's finished messages that are not in its `Context` (the pause notice), each with
    /// the number of context messages finished before it, so restore places it in event order.
    pub(super) run_tail: Vec<(usize, Message)>,
}

impl Transcript {
    /// Reduces one loop event into the state.
    fn apply(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::AgentStart | AgentEvent::TurnStart => {}
            AgentEvent::RetryScheduled { .. } | AgentEvent::RetryFinished { .. } => {}
            AgentEvent::CompactionStart
            | AgentEvent::Compaction { .. }
            | AgentEvent::FixedContextNote { .. } => {}
            AgentEvent::Call { .. }
            | AgentEvent::RequestEnvelope { .. }
            | AgentEvent::BriefAmended { .. } => {}
            AgentEvent::CachePrefix { .. } => {}
            AgentEvent::AgentEnd { .. } => {}
            AgentEvent::TurnEnd { message, .. } => {
                if let Some(error) = &message.error_message {
                    self.error_message = Some(error.clone());
                }
            }
            AgentEvent::MessageStart { .. } => {}
            AgentEvent::MessageUpdate { .. } => {}
            AgentEvent::MessageEnd { message } => {
                if self.held_by_run {
                    self.run_finished_bytes += message.estimate_bytes();
                    if matches!(
                        &message,
                        Message::Custom(custom) if custom.custom_type == PAUSE_NOTICE_TYPE
                    ) {
                        self.run_tail.push((self.run_in_context, message.clone()));
                    } else {
                        self.run_in_context += 1;
                    }
                } else {
                    self.messages.push(message.clone());
                }
            }
            AgentEvent::ToolExecutionStart { .. } => {}
            AgentEvent::ToolExecutionEnd { .. } => {}
            AgentEvent::ToolExecutionUpdate { .. } => {}
        }
    }
}

/// A snapshot of the agent. Reading it copies the transcript; the agent keeps its own. During a
/// run the history is in the run's context, so `messages` is empty until the run ends.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentState {
    pub system_prompt: Option<String>,
    pub model: ModelRef,
    pub messages: Vec<Message>,
    pub is_streaming: bool,
    pub error_message: Option<String>,
}

/// Construction options for [`Agent::new`].
pub struct AgentOptions {
    pub model: ModelRef,
    pub system_prompt: Option<String>,
    pub tools: Vec<Box<dyn AgentTool>>,
    pub tool_policy: ToolPolicy,
    /// The alias map the loop resolves a model's call names through.
    pub tool_alias: Option<crate::hooks::ToolAlias>,
    pub steering_mode: QueueMode,
    pub follow_up_mode: QueueMode,
    pub thinking_level: ThinkingLevel,
    /// The finished-job source, polled at each steering point and waited on when idle. `None`
    /// means no job source is attached, so no job messages are polled.
    pub background_jobs: Option<BackgroundJobs>,
    pub retry: RetryPolicy,
    /// How often a hold is re-announced as a retry, so a lane waiting one out is never silent for a
    /// whole stall window; `None` announces it once.
    pub hold_tick: Option<Duration>,
    /// The stream loop guard one reply runs with: its thresholds, and how far it watches this
    /// model's stream.
    pub loop_guard: LoopGuardConfig,
    /// The turn the loop sends to resume a reply a dropped stream cut short.
    pub continuation_prompt: String,
    /// The result text a call cancelled with its run carries.
    pub aborted: String,
    pub hooks: Hooks,
    /// The run's spending limits. `Budget::unlimited()` sets none.
    pub budget: Budget,
    /// Secret obfuscation over every message the loop keeps. `None` masks nothing.
    pub secrets: Option<Secrets>,
    pub stream_rules: Vec<StreamRule>,
}

/// One condition of a [`StreamRule`]: its pattern, the shortest text it can match, and its regex,
/// which is compiled through `safety_gate::shared_regex` on first use.
pub struct StreamCondition {
    pattern: String,
    min_len: usize,
    compiled: std::sync::OnceLock<Option<Arc<regex::Regex>>>,
}

impl StreamCondition {
    /// Parses `pattern`, so invalid syntax is named when the rule is built.
    pub fn new(pattern: &str) -> Result<Self, String> {
        let hir = regex_syntax::Parser::new()
            .parse(pattern)
            .map_err(|e| e.to_string())?;
        Ok(Self {
            pattern: pattern.to_string(),
            min_len: hir.properties().minimum_len().unwrap_or(0),
            compiled: std::sync::OnceLock::new(),
        })
    }

    pub(crate) fn pattern(&self) -> &str {
        &self.pattern
    }

    /// The fewest bytes a match of the pattern can have.
    pub(crate) fn min_len(&self) -> usize {
        self.min_len
    }

    /// The compiled regex, built on the first call. A pattern the regex engine rejects is named on
    /// stderr for `rule` and skipped.
    pub(crate) fn regex(&self, rule: &str) -> Option<Arc<regex::Regex>> {
        self.compiled
            .get_or_init(|| match crate::safety_gate::shared_regex(&self.pattern) {
                Ok(re) => Some(re),
                Err(error) => {
                    eprintln!("frank: rule {rule}: condition skipped: {error}");
                    None
                }
            })
            .clone()
    }
}

/// A rule that interrupts a run: a reply whose streamed text matches one of its `condition`s, or a
/// turn that makes a run of tool calls its `tool_run` names. The reply is cut and `reminder` follows.
pub struct StreamRule {
    pub name: String,
    pub conditions: Vec<StreamCondition>,
    pub reach: StreamReach,
    /// Fires only while the turn has made no tool call; the loop checks it (turn_has_tool_call in agent_loop.rs).
    pub no_tool_call_before: bool,
    pub tool_run: Option<crate::agent_loop::ToolRun>,
    /// The interrupt text with the rule's body. `{matched}` is replaced with the matched excerpt.
    pub reminder: String,
}

/// Which of a run's text a [`StreamRule`] watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamReach {
    /// The text of every response in the run.
    Text,
    /// Only the text the reply opens with: the run's first response that has any text. Text after a
    /// tool call in a reply that already opened is not watched.
    Opening,
}

/// The handle [`Agent::subscribe`] returns, for [`Agent::unsubscribe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionId(u64);

/// What a run starts from.
enum Start {
    Prompts(Vec<Message>),
    Continue,
}

/// Messages from background jobs that finished since the last poll. `Agent` asks for them at each
/// steering point, after the steering queue, so the model sees a finished job on its next turn.
pub type BackgroundMessages = Rc<dyn Fn() -> Vec<Message>>;

/// The peek that is true while mail marked urgent waits for the root, and a forced steer is queued until it is pointed.
pub type UrgentPeek = Rc<dyn Fn() -> bool>;

/// The context check the runtime installs for a run: true when the transcript is over the compaction threshold.
pub type ContextCheck = Rc<dyn Fn(&[Message]) -> bool>;

/// The wait the runtime installs before each model request (`AgentLoopConfig::request_hold`).
pub type RequestHold = Rc<dyn Fn() -> BoxFuture<'static, ()>>;

/// The output-budget check the runtime installs for a run: the budget a tool result is checked
/// against before it is appended, or `None` to withhold nothing.
pub type OutputBudgetCheck = Rc<dyn Fn(&[Message]) -> Option<OutputBudget>>;

/// A job source: the drain of finished jobs' messages, and the receiver that wakes each time a
/// job settles.
pub struct BackgroundJobs {
    pub messages: BackgroundMessages,
    /// The receiver that wakes the agent when a job settles. `None` for a source that only drains,
    /// such as a child agent: it gets its notices mid-run and never wakes while idle.
    pub settled: Option<watch::Receiver<u64>>,
    pub child_settled: Option<watch::Receiver<u64>>,
    /// Awaited before each drain inside a run, so a job that has ended and is not yet read is in
    /// it. It waits for no running job.
    pub landed: RequestHold,
    /// The urgent peek: `None` for a source with no urgent mail.
    pub urgent: Option<UrgentPeek>,
}

type Listener = Box<dyn Fn(&AgentEvent)>;

/// Stateful wrapper around the loop. `&self` throughout: the agent is single-owner async, so
/// `RefCell` guards the state, and the run's abort token lives in `run` where `abort` and
/// `wait_for_idle` can reach it while a run future is pending.
pub struct Agent {
    provider: RefCell<Rc<dyn StreamFn>>,
    model: RefCell<ModelRef>,
    system_prompt: RefCell<Option<String>>,
    tools: RefCell<Rc<Vec<Box<dyn AgentTool>>>>,
    /// The definitions the request offers in place of the held tools' own, set by a resume that keeps
    /// a stored tool list. `None` offers the held tools.
    offered: RefCell<Option<Vec<Tool>>>,
    /// `wire_units` of each held tool, in the order of `tools`. Written wherever `tools` is.
    held_units: RefCell<Vec<usize>>,
    /// The bytes the held definitions take in RAM. Written wherever `tools` is.
    held_bytes: Cell<u64>,
    /// The summed `wire_units` of the `offered` list, read only while it is `Some`.
    offered_units: Cell<usize>,
    tool_policy: ToolPolicy,
    tool_alias: Option<crate::hooks::ToolAlias>,
    hooks: Hooks,
    budget: Budget,
    retry: RefCell<RetryPolicy>,
    hold_tick: Option<Duration>,
    /// The guard of the model the agent is on. A model switch replaces it with the new row's.
    loop_guard: RefCell<LoopGuardConfig>,
    continuation_prompt: String,
    aborted: String,
    /// Where the events of nested calls go while a run streams. The run's loop drains `nested_rx`.
    nested_tx: UnboundedSender<AgentEvent>,
    nested_rx: RefCell<UnboundedReceiver<AgentEvent>>,
    thinking_level: Cell<ThinkingLevel>,
    /// A model and level set while a run streams. The run takes it at its next request boundary, and
    /// the run's end applies any it did not take. Empty while idle, where `set_next_request` applies at once.
    next_request: RefCell<Option<RequestSettings>>,
    /// Woken by `set_next_request` while a run streams, so a call waiting out a retry, hold or outage
    /// takes the model staged for it.
    staged: tokio::sync::Notify,
    pub(super) transcript: RefCell<Transcript>,
    /// The last request's cacheable prefix, compared against the next request's. Cleared by `reset`
    /// and `replace_messages`, since a replaced history starts a new prefix generation.
    cache_prefix: RefCell<Option<CachePrefix>>,
    steering: RefCell<PendingQueue>,
    follow_up: RefCell<PendingQueue>,
    /// Brief edits queued for the loop to apply before its next model request, in arrival order.
    brief_edits: RefCell<Vec<BriefEdit>>,
    /// Calls of the transcript's last reply that no result answers yet, set by a resume and taken by the
    /// next run on prompts, which runs them before its first model request.
    open_calls: RefCell<Vec<ToolCall>>,
    listeners: RefCell<Vec<(SubscriptionId, Listener)>>,
    next_subscription: Cell<u64>,
    /// The source of background job messages, from `AgentOptions::background_jobs`.
    background: Option<BackgroundJobs>,
    /// The active run's abort token. `Some` exactly while a run is in progress.
    run: watch::Sender<Option<CancellationToken>>,
    /// The byte estimate of the messages an active run took out of the transcript into its
    /// `Context`, set at run start and cleared at run end, so `resident_bytes` sees them.
    taken_bytes: Cell<u64>,
    /// The code of the active run's error when the run failed with a provider error, set before
    /// the failure reply is dispatched and cleared at the next run's start.
    failure: Cell<Option<FailureCode>>,
    /// The leading transcript messages whose signed thinking blocks may not be replayed, from the
    /// session the run continues (`SessionManager::thinking_floor`). The session owner sets it
    /// before each run; it stays 0 for an agent that no session owns.
    thinking_floor: Cell<usize>,
    /// The digest stamped onto each run's `Context`, set by the owner before each run.
    conversation_key: Cell<Option<u64>>,
    /// Set by the session owner when it drops the last assistant reply from the run; the loop
    /// then ends the run instead of sending a request over that reply.
    reply_omitted: Cell<bool>,
    /// The threshold check the loop asks before each request, set by the session owner for the run it
    /// starts. `None` checks nothing.
    context_due: RefCell<Option<ContextCheck>>,
    /// The wait the loop takes before each request, set by the session owner. `None` holds nothing.
    request_hold: RefCell<Option<RequestHold>>,
    /// The wait until the transcript is on disk, set by the session owner: awaited before each
    /// request, before tools run, and after each committed tool result. `None` waits for nothing.
    persisted: RefCell<Option<RequestHold>>,
    /// The output-budget check the loop asks before each batch of tool calls, set by the session
    /// owner for the run it starts. `None` withholds nothing.
    output_budget: RefCell<Option<OutputBudgetCheck>>,
    /// Where a call waits for its provider once the retries are spent on a dropped network. `None`
    /// waits nowhere: the call ends with its error.
    outage_wait: RefCell<Option<Rc<dyn OutageWait>>>,
    record_request_context: Cell<bool>,
    /// The bad-reply cap and nudge the runs that follow use, set by the session owner for each run.
    bad_reply: Cell<BadReplyPolicy>,
    /// Secret obfuscation, shared by every run of this agent so one placeholder keeps one meaning.
    secrets: Option<Secrets>,
    stream_rules: Vec<StreamRule>,
    /// Each stream rule's `Reach`, parallel to `stream_rules`, built on the first reply that needs it.
    stream_reaches: Vec<std::sync::OnceLock<Reach>>,
}

/// Each held definition's `wire_units`, and the bytes the definitions take in RAM.
fn tool_sizes(tools: &[Box<dyn AgentTool>]) -> (Vec<usize>, u64) {
    let units = tools.iter().map(|tool| wire_units(tool.offered_definition())).collect();
    let bytes = tools
        .iter()
        .map(|tool| {
            let definition = tool.definition();
            definition.name.len() as u64
                + definition.description.len() as u64
                + frank_types::estimate_value_bytes(&definition.parameters)
                + 48
        })
        .sum();
    (units, bytes)
}

impl Agent {
    pub fn new(provider: Box<dyn StreamFn>, options: AgentOptions) -> Self {
        let (run, _) = watch::channel(None);
        let (nested_tx, nested_rx) = unbounded_channel();
        let (held_units, held_bytes) = tool_sizes(&options.tools);
        Self {
            provider: RefCell::new(Rc::new(AbortedText(Rc::from(provider)))),
            model: RefCell::new(options.model),
            system_prompt: RefCell::new(options.system_prompt),
            tools: RefCell::new(Rc::new(options.tools)),
            offered: RefCell::new(None),
            held_units: RefCell::new(held_units),
            held_bytes: Cell::new(held_bytes),
            offered_units: Cell::new(0),
            tool_policy: options.tool_policy,
            tool_alias: options.tool_alias,
            hooks: options.hooks,
            budget: options.budget,
            retry: RefCell::new(options.retry),
            hold_tick: options.hold_tick,
            loop_guard: RefCell::new(options.loop_guard),
            continuation_prompt: options.continuation_prompt,
            aborted: options.aborted,
            nested_tx,
            nested_rx: RefCell::new(nested_rx),
            stream_reaches: reaches(&options.stream_rules),
            stream_rules: options.stream_rules,
            thinking_level: Cell::new(options.thinking_level),
            next_request: RefCell::default(),
            staged: tokio::sync::Notify::new(),
            transcript: RefCell::default(),
            cache_prefix: RefCell::default(),
            steering: RefCell::new(PendingQueue::new(options.steering_mode)),
            follow_up: RefCell::new(PendingQueue::new(options.follow_up_mode)),
            brief_edits: RefCell::default(),
            open_calls: RefCell::default(),
            listeners: RefCell::default(),
            next_subscription: Cell::new(0),
            taken_bytes: Cell::new(0),
            failure: Cell::new(None),
            reply_omitted: Cell::new(false),
            thinking_floor: Cell::new(0),
            conversation_key: Cell::new(None),
            context_due: RefCell::default(),
            request_hold: RefCell::default(),
            persisted: RefCell::default(),
            output_budget: RefCell::default(),
            outage_wait: RefCell::default(),
            record_request_context: Cell::new(false),
            bad_reply: Cell::new(BadReplyPolicy::default()),
            background: options.background_jobs,
            run,
            secrets: options.secrets,
        }
    }

    /// Registers `listener` for every event, after the transcript applies it, in order (/sync).
    /// It must not subscribe or unsubscribe while an event is being delivered.
    pub fn subscribe(&self, listener: impl Fn(&AgentEvent) + 'static) -> SubscriptionId {
        let id = SubscriptionId(self.next_subscription.get());
        self.next_subscription.set(id.0 + 1);
        self.listeners.borrow_mut().push((id, Box::new(listener)));
        id
    }

    pub fn unsubscribe(&self, id: SubscriptionId) {
        self.listeners
            .borrow_mut()
            .retain(|(listener_id, _)| *listener_id != id);
    }

    pub fn state(&self) -> AgentState {
        let transcript = self.transcript.borrow();
        AgentState {
            system_prompt: self.system_prompt.borrow().clone(),
            model: self.model.borrow().clone(),
            messages: transcript.messages.clone(),
            is_streaming: self.is_streaming(),
            error_message: transcript.error_message.clone(),
        }
    }

    /// `text` masked with the secret masking this agent's own events go through, so a record
    /// written ahead of the loop's append masks the same values it will.
    pub fn mask_text(&self, text: &str) -> String {
        match self.secrets.as_ref() {
            Some(secrets) => secrets.obfuscate(text),
            None => text.to_owned(),
        }
    }

    /// Lends the transcript's messages to `read` without copying (`state()` copies them). Call
    /// between runs: a run takes the transcript's messages while it runs.
    pub fn with_messages<R>(&self, read: impl FnOnce(&[Message]) -> R) -> R {
        read(&self.transcript.borrow().messages)
    }

    /// The code of the last run's provider error, `None` when that run did not fail with one.
    pub fn failure_code(&self) -> Option<FailureCode> {
        self.failure.get()
    }

    /// The session owner that drops the last assistant reply from the run sets this from its MessageEnd handler.
    pub fn set_reply_omitted(&self, omitted: bool) {
        self.reply_omitted.set(omitted);
    }

    /// Sets the check the loop asks before each request of the runs that follow. `None` removes it.
    pub fn set_context_due(&self, check: Option<ContextCheck>) {
        *self.context_due.borrow_mut() = check;
    }

    /// Sets the wait the loop takes before each request of the runs that follow. `None` removes it.
    pub fn set_request_hold(&self, hold: Option<RequestHold>) {
        *self.request_hold.borrow_mut() = hold;
    }

    /// Sets the wait for the transcript to be on disk for the runs that follow: awaited before each
    /// request, before tools run, and after each committed tool result. `None` removes it.
    pub fn set_persisted(&self, persisted: Option<RequestHold>) {
        *self.persisted.borrow_mut() = persisted;
    }

    /// Sets the budget check the loop asks before each batch of tool calls of the runs that follow.
    /// `None` withholds nothing.
    pub fn set_output_budget(&self, check: Option<OutputBudgetCheck>) {
        *self.output_budget.borrow_mut() = check;
    }

    /// Sets where the calls of the runs that follow wait for their provider after a dropped network. `None` removes it.
    pub fn set_outage_wait(&self, wait: Option<Rc<dyn OutageWait>>) {
        *self.outage_wait.borrow_mut() = wait;
    }

    /// Sets whether the requests that follow carry their full message list into the request event.
    pub fn set_record_request_context(&self, record: bool) {
        self.record_request_context.set(record);
    }

    /// Sets the bad-reply cap and nudge the runs that follow use.
    pub fn set_bad_reply(&self, policy: BadReplyPolicy) {
        self.bad_reply.set(policy);
    }

    /// The run's budget. The clone shares the counters the loop spends from.
    pub fn budget(&self) -> Budget {
        self.budget.clone()
    }

    /// Queues `message` for the loop to pick up before its next model call.
    pub fn steer(&self, message: Message) {
        self.steering.borrow_mut().push(message, false);
    }

    /// Queues `message` like [`Agent::steer`], and forces it: the running tool calls that a plain
    /// steer leaves alone (under `chat.interruptMode = wait`) are cancelled or backgrounded too,
    /// so the message reaches the next model call, behind any forced steer already queued. It queues
    /// ahead of the plain steers.
    pub fn steer_now(&self, message: Message) {
        self.steering.borrow_mut().push(message, true);
    }

    /// Queues `message` with hidden `notes` delivered just before it in the same drain, forced
    /// when `force` is set.
    pub fn steer_with_notes(&self, notes: Vec<Message>, message: Message, force: bool) {
        self.steering
            .borrow_mut()
            .push_with_notes(message, notes, force);
    }

    /// Queues `edit` for the loop to apply before its next model request, so a running child sees
    /// the corrected brief. It waits for a run when none is active.
    pub fn amend_brief(&self, edit: BriefEdit) {
        self.brief_edits.borrow_mut().push(edit);
    }

    /// Sets the open calls the next run on prompts runs under their own ids, before its first model
    /// request. The owner clears them once that run is over, since one that failed early takes none.
    pub fn set_open_calls(&self, calls: Vec<ToolCall>) {
        *self.open_calls.borrow_mut() = calls;
    }

    /// The newest brief edit queued and not yet applied, whose `after` is the brief text the next
    /// edit must start from.
    pub fn last_queued_brief_edit(&self) -> Option<BriefEdit> {
        self.brief_edits.borrow().last().cloned()
    }

    /// Queues `message` to start another run once the current one would end.
    pub fn follow_up(&self, message: Message) {
        self.follow_up.borrow_mut().push(message, false);
    }

    /// Queues `message` as a follow-up with hidden `notes` delivered just before it in the same drain.
    pub fn follow_up_with_notes(&self, notes: Vec<Message>, message: Message) {
        self.follow_up
            .borrow_mut()
            .push_with_notes(message, notes, false);
    }

    /// Moves the newest queued follow-up to the end of the steering queue, so the loop takes it
    /// before its next model call. `false` when no follow-up is queued.
    pub fn promote_follow_up(&self) -> bool {
        let Some((message, notes)) = self.follow_up.borrow_mut().pop_newest() else {
            return false;
        };
        self.steering
            .borrow_mut()
            .push_with_notes(message, notes, false);
        true
    }

    /// The messages waiting in the steering queue and in the follow-up queue, in the order the loop
    /// takes them: forced steers first, then the plain ones oldest first.
    pub fn queued(&self) -> (Vec<Message>, Vec<Message>) {
        (
            self.steering.borrow().messages.clone(),
            self.follow_up.borrow().messages.clone(),
        )
    }

    /// The counts and estimated bytes of the steering and follow-up queues, without cloning them.
    pub fn queued_stats(&self) -> QueuedStats {
        let steering = self.steering.borrow();
        let follow_up = self.follow_up.borrow();
        let (bytes, image_bytes) = steering
            .messages
            .iter()
            .chain(follow_up.messages.iter())
            .fold((0, 0), |(text, image), message| {
                let images = message.image_bytes();
                (text + message.estimate_bytes() - images, image + images)
            });
        QueuedStats {
            steering: steering.messages.len(),
            follow_up: follow_up.messages.len(),
            bytes,
            image_bytes,
        }
    }

    pub fn steering_mode(&self) -> QueueMode {
        self.steering.borrow().mode
    }

    /// Changes the steering drain mode. The drain reads the mode when it takes messages, so the change
    /// covers the messages already queued too.
    pub fn set_steering_mode(&self, mode: QueueMode) {
        self.steering.borrow_mut().mode = mode;
    }

    pub fn follow_up_mode(&self) -> QueueMode {
        self.follow_up.borrow().mode
    }

    /// Changes the follow-up drain mode, as `set_steering_mode` does for steering.
    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        self.follow_up.borrow_mut().mode = mode;
    }

    pub fn set_retry_enabled(&self, enabled: bool) {
        self.retry.borrow_mut().enabled = enabled;
    }

    pub fn clear_steering(&self) {
        self.steering.borrow_mut().clear();
    }

    /// Takes the steering messages the loop sends next.
    fn drain_steering(&self) -> Vec<Message> {
        self.steering.borrow_mut().drain()
    }

    /// Takes the queued steering and follow-up messages a run answers as its own messages, steering
    /// first, in the order the loop takes them.
    pub fn take_queued(&self) -> Vec<Message> {
        let mut messages = self.drain_steering();
        messages.extend(self.follow_up.borrow_mut().drain());
        messages
    }

    /// Carries queued steering and follow-ups to a fresh agent, keeping their order and force
    /// flags and using the fresh agent's drain modes.
    pub fn take_queued_from(&mut self, old: &mut Self) {
        self.steering
            .get_mut()
            .take_entries_from(old.steering.get_mut());
        self.follow_up
            .get_mut()
            .take_entries_from(old.follow_up.get_mut());
    }

    pub fn clear_follow_up(&self) {
        self.follow_up.borrow_mut().clear();
    }

    pub fn clear_all_queues(&self) {
        self.clear_steering();
        self.clear_follow_up();
    }

    /// Drops each queued steering message `steering` accepts and each queued follow-up `follow_up`
    /// accepts, and keeps the rest in order. Each predicate sees its queue's messages once, in queue
    /// order.
    pub fn drop_queued(
        &self,
        steering: &mut dyn FnMut(&Message) -> bool,
        follow_up: &mut dyn FnMut(&Message) -> bool,
    ) {
        self.steering
            .borrow_mut()
            .retain(|message| steering(message));
        self.follow_up
            .borrow_mut()
            .retain(|message| follow_up(message));
    }

    /// Cancels the active run, if any. The run ends with an aborted reply.
    pub fn abort(&self) {
        if let Some(cancel) = self.run.borrow().as_ref() {
            cancel.cancel();
        }
    }

    /// Resolves once no run is in progress. A run is over after its `AgentEnd` listeners return.
    pub async fn wait_for_idle(&self) {
        let mut running = self.run.subscribe();
        // The sender is owned by `self`, so the channel cannot close while we wait.
        let _ = running.wait_for(|cancel| cancel.is_none()).await;
    }

    /// Waits until the agent is idle, then returns the messages of the jobs that settled since the
    /// last drain, waiting for the next settle while there are none. `None` when no job source is
    /// attached.
    pub async fn next_completion(&self) -> Option<Vec<Message>> {
        let background = self.background.as_ref()?;
        let mut settled = background.settled.clone()?;
        let mut child_settled = background.child_settled.clone();
        loop {
            // Marks the current generation seen before draining, so a settle that lands after the
            // drain makes `changed` return at once.
            let _ = settled.borrow_and_update();
            if let Some(child) = &mut child_settled {
                let _ = child.borrow_and_update();
            }
            self.wait_for_idle().await;
            let messages = (background.messages)();
            if !messages.is_empty() {
                return Some(messages);
            }
            tokio::select! {
                changed = settled.changed() => if changed.is_err() { return None; },
                changed = async {
                    match &mut child_settled {
                        Some(child) => child.changed().await,
                        None => std::future::pending().await,
                    }
                } => if changed.is_err() { child_settled = None; },
            }
        }
    }

    /// Clears transcript and run status, and empties both queues. Fails while a run runs.
    pub fn reset(&self) -> Result<()> {
        self.ensure_idle()?;
        *self.transcript.borrow_mut() = Transcript::default();
        *self.cache_prefix.borrow_mut() = None;
        self.clear_all_queues();
        Ok(())
    }

    /// Replaces the transcript with `messages` (a session resume seeds it). Fails in a run.
    pub fn replace_messages(&self, messages: Vec<Message>) -> Result<()> {
        self.ensure_idle()?;
        self.transcript.borrow_mut().messages = messages;
        *self.cache_prefix.borrow_mut() = None;
        Ok(())
    }

    /// Swaps provider, attributed model, and that model's loop guard. Fails in a run.
    pub fn set_model(
        &self,
        provider: Rc<dyn StreamFn>,
        model: ModelRef,
        loop_guard: LoopGuardConfig,
    ) -> Result<()> {
        self.ensure_idle()?;
        *self.provider.borrow_mut() = Rc::new(AbortedText(provider));
        *self.model.borrow_mut() = model;
        *self.loop_guard.borrow_mut() = loop_guard;
        Ok(())
    }

    /// Replaces held tools a chat rebuilt for its model's window: same name in place, new name appended
    /// (so MCP tools not rebuilt keep their place). Clears any stored offer. Fails while a run is in
    /// progress, or while a `call_tool` is still running on the held tools.
    pub fn set_tools(&self, tools: Vec<Box<dyn AgentTool>>) -> Result<()> {
        self.ensure_idle()?;
        let mut held = self.tools.borrow_mut();
        let Some(held) = Rc::get_mut(&mut held) else {
            bail!("the agent's tools are in use; try again");
        };
        for tool in tools {
            let name = tool.definition().name.clone();
            match held
                .iter()
                .position(|existing| existing.definition().name == name)
            {
                Some(index) => held[index] = tool,
                None => held.push(tool),
            }
        }
        self.store_tool_sizes(held);
        *self.offered.borrow_mut() = None;
        *self.cache_prefix.borrow_mut() = None;
        Ok(())
    }

    /// Replaces the whole held tool set (a tool left out is gone, unlike `set_tools`). Clears any
    /// stored offer. Fails while a run is in progress, or while a `call_tool` runs on the held tools.
    pub fn replace_tools(&self, tools: Vec<Box<dyn AgentTool>>) -> Result<()> {
        self.ensure_idle()?;
        let mut held = self.tools.borrow_mut();
        let Some(held) = Rc::get_mut(&mut held) else {
            bail!("the agent's tools are in use; try again");
        };
        *held = tools;
        self.store_tool_sizes(held);
        *self.offered.borrow_mut() = None;
        *self.cache_prefix.borrow_mut() = None;
        Ok(())
    }

    /// Offers `offered` in place of held definitions, so a resumed chat sends its stored tool list
    /// (a held tool loaded since joins it; a held name with no tool answers `not found`). `None`
    /// offers held tools again. Fails while a run is in progress.
    pub fn set_offered(&self, offered: Option<Vec<Tool>>) -> Result<()> {
        self.ensure_idle()?;
        self.offered_units.set(offered.iter().flatten().map(wire_units).sum());
        *self.offered.borrow_mut() = offered;
        *self.cache_prefix.borrow_mut() = None;
        Ok(())
    }

    /// The tools the agent offers, which the HTML export lists.
    pub fn tool_list(&self) -> Vec<Tool> {
        self.tools
            .borrow()
            .iter()
            .map(|tool| tool.definition().clone())
            .collect()
    }

    /// The names of the held tools, in the order `tool_list` lists them.
    pub fn tool_names(&self) -> Vec<String> {
        self.tools.borrow().iter().map(|tool| tool.definition().name.clone()).collect()
    }

    /// The UTF-16 length of the fixed context: the system prompt plus `offered_list` serialised.
    pub fn fixed_units(&self) -> u64 {
        let prompt = self.system_prompt.borrow().as_deref().map_or(0, |prompt| prompt.encode_utf16().count());
        let offered = self.offered.borrow();
        let tools = offered_units(
            &self.tools.borrow(),
            &self.held_units.borrow(),
            offered.as_deref().map(|list| (list, self.offered_units.get())),
        );
        (prompt + tools) as u64
    }

    fn store_tool_sizes(&self, tools: &[Box<dyn AgentTool>]) {
        let (units, bytes) = tool_sizes(tools);
        *self.held_units.borrow_mut() = units;
        self.held_bytes.set(bytes);
    }

    /// The tool definitions the next request offers, as `offered_definitions` builds them.
    pub fn offered_list(&self) -> Vec<Tool> {
        crate::offered_definitions::offered_definitions(
            &self.tools.borrow(),
            self.offered.borrow().as_deref(),
        )
    }

    /// The prompt the agent runs with, which the HTML export carries.
    pub fn system_prompt(&self) -> Option<String> {
        self.system_prompt.borrow().clone()
    }

    /// The context the next turn request sends when nothing is added to the transcript, for a request
    /// that must read the prompt cache the chat's turns wrote. It is built as `run` and the loop build
    /// theirs, request hooks included, so its bytes repeat the last request's. `Err`, with the reason, when that cannot
    /// hold: a run is in progress, no request was sent with this model, system prompt, tool list and
    /// history, or the last reply holds a tool call with no result, which a user message may not follow.
    /// The stored prefix is compared, never moved.
    pub async fn next_request_context(&self, cancel: &CancellationToken) -> Result<Context, &'static str> {
        if self.is_streaming() || self.with_messages(last_call_unanswered) {
            return Err("a run is in progress or its last call is unanswered");
        }
        let sent = self
            .cache_prefix
            .borrow()
            .clone()
            .ok_or("no request was sent with this model, system prompt, tool list and history")?;
        let context = Context {
            system_prompt: self.system_prompt(),
            messages: self.with_messages(<[Message]>::to_vec),
            tools: Some(self.offered_list()),
            thinking_floor: self.thinking_floor.get(),
            conversation_key: self.conversation_key.get(),
        };
        let (_, changed) = {
            let model = self.model.borrow();
            let model = (
                model.api.as_str(),
                model.provider.as_str(),
                model.id.as_str(),
            );
            sent.advance(&context, model)
        };
        if changed.is_some() {
            return Err("the request context changed since the last request");
        }
        let shaped = shape_request(&self.hooks, &context, cancel).await;
        Ok(shaped.unwrap_or(context))
    }

    /// Bytes the agent holds in RAM: the system prompt, the messages (an active run's finished
    /// messages count as they end) and the tool definitions.
    pub fn resident_bytes(&self) -> u64 {
        let prompt = self.system_prompt.borrow().as_deref().map_or(0, str::len) as u64;
        let transcript = self.transcript.borrow();
        let messages: u64 = transcript
            .messages
            .iter()
            .map(Message::estimate_bytes)
            .sum();
        prompt
            + self.taken_bytes.get()
            + messages
            + transcript.run_finished_bytes
            + self.held_bytes.get()
    }

    /// Replaces the prompt the next request carries, for a change the caller built from the files
    /// on disk now: a model switch, whose row decides the tools the prompt names.
    pub fn set_system_prompt(&self, prompt: String) {
        *self.system_prompt.borrow_mut() = Some(prompt);
    }

    /// Sets how many leading transcript messages a request may not replay a signed thinking block
    /// from, because the prefix those blocks were minted under was rewritten. The session owner
    /// computes it from the branch before each run.
    pub fn set_thinking_floor(&self, floor: usize) {
        self.thinking_floor.set(floor);
    }

    /// Sets the conversation digest the next runs stamp onto their `Context`.
    pub fn set_conversation_key(&self, key: Option<u64>) {
        self.conversation_key.set(key);
    }

    /// Makes `settings` the model and level the next request takes. A streaming run takes them at its
    /// next request boundary, so the reply in flight keeps the model it started with; an idle agent
    /// takes them now. Never fails, so a setting a user sends during a reply is accepted at once.
    pub fn set_next_request(&self, settings: RequestSettings) {
        if self.is_streaming() {
            *self.next_request.borrow_mut() = Some(settings);
            self.staged.notify_one();
        } else {
            self.adopt(settings);
        }
    }

    fn adopt(&self, settings: RequestSettings) {
        *self.model.borrow_mut() = settings.model;
        self.thinking_level.set(settings.thinking_level);
        if let Some(on_apply) = &settings.on_apply {
            on_apply();
        }
    }

    /// Appends `messages` to the transcript and runs the loop on them, calling `emit` with
    /// every event as it is dispatched (before listeners see it). The borrow ends before
    /// listeners run, so `emit` may read the agent. Cancelling `cancel` aborts the run.
    /// `refresh` runs before each request boundary and wait tick takes a staged model, so a
    /// settings change it stages takes effect for the request that follows.
    pub async fn prompt(
        &self,
        messages: Vec<Message>,
        cancel: &CancellationToken,
        emit: &mut dyn FnMut(AgentEvent),
        refresh: &dyn Fn(),
    ) -> Result<()> {
        self.run(Start::Prompts(messages), false, cancel, emit, refresh)
            .await
    }

    /// Runs the loop on the messages `take_queued` took from the queues. The run skips its first
    /// steering poll, as `continue_from` does for a steering batch, so one-at-a-time mode does not
    /// send a second queued steer in the same model request.
    pub async fn prompt_queued(
        &self,
        messages: Vec<Message>,
        cancel: &CancellationToken,
        emit: &mut dyn FnMut(AgentEvent),
        refresh: &dyn Fn(),
    ) -> Result<()> {
        self.run(Start::Prompts(messages), true, cancel, emit, refresh)
            .await
    }

    /// Wraps `text` in a user message and runs the loop on it. See [`Agent::prompt`].
    pub async fn prompt_text(
        &self,
        text: impl Into<String>,
        cancel: &CancellationToken,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<()> {
        let message = Message::User(UserMessage {
            content: UserMessageContent::Text(text.into()),
            timestamp: now_ms(),
        });
        self.prompt(vec![message], cancel, emit, &|| {}).await
    }

    /// Runs the loop on the transcript as it stands. If the last message is an assistant reply,
    /// it first runs queued steering, then queued follow-ups; with neither, it fails.
    pub async fn continue_from(
        &self,
        cancel: &CancellationToken,
        emit: &mut dyn FnMut(AgentEvent),
        refresh: &dyn Fn(),
    ) -> Result<()> {
        self.ensure_idle()?;
        let last_is_assistant = {
            let transcript = self.transcript.borrow();
            if transcript
                .messages
                .iter()
                .all(|message| matches!(message, Message::System(_)))
            {
                bail!("No messages to continue from");
            }
            matches!(transcript.messages.last(), Some(Message::Assistant(_)))
        };
        if !last_is_assistant {
            return self.run(Start::Continue, false, cancel, emit, refresh).await;
        }
        let steering = self.drain_steering();
        if !steering.is_empty() {
            return self
                .run(Start::Prompts(steering), true, cancel, emit, refresh)
                .await;
        }
        let follow_up = self.follow_up.borrow_mut().drain();
        if !follow_up.is_empty() {
            return self
                .run(Start::Prompts(follow_up), false, cancel, emit, refresh)
                .await;
        }
        bail!("Cannot continue from message role: assistant")
    }

    /// Whether a call of a host batch may run beside the other calls of its batch. Runs nothing.
    pub fn is_concurrency_safe(&self, name: &str, arguments: JsonObject) -> bool {
        let tools = Rc::clone(&self.tools.borrow());
        concurrency_safe(&tools, self.tool_alias, self.secrets.as_ref(), name, arguments)
    }

    /// Runs one call outside a turn through prepare, PreToolUse, the tool and PostToolUse.
    /// `call.id` is already the nested id (Extension Wire Contract 2.5). A `card` call's events reach
    /// the run that is streaming, so its card shows live; any other call emits none.
    pub async fn call_tool(
        &self,
        call: ToolCall,
        parent: Option<&str>,
        cancel: &CancellationToken,
        card: bool,
    ) -> AgentToolResult {
        let tools = Rc::clone(&self.tools.borrow());
        let shown = (card && self.is_streaming()).then_some(&self.nested_tx);
        call_tool_once(
            &tools,
            &self.tool_policy,
            self.tool_alias,
            &self.hooks,
            call,
            parent,
            cancel,
            &self.aborted,
            self.secrets.as_ref(),
            shown,
        )
        .await
    }

    /// Whether a run is in progress. A change the owner makes while this holds reaches the next request.
    pub fn is_streaming(&self) -> bool {
        self.run.borrow().is_some()
    }

    fn ensure_idle(&self) -> Result<()> {
        if self.is_streaming() {
            bail!(
                "Agent is already processing. Use steer() or follow_up() to queue messages, or wait for completion."
            );
        }
        Ok(())
    }

    /// Starts a run parented to `caller`: cancelling the caller aborts the run, including a
    /// run that has not reached its first model call yet.
    fn begin_run(&self, caller: &CancellationToken) -> Result<CancellationToken> {
        self.ensure_idle()?;
        let cancel = caller.child_token();
        self.run.send_replace(Some(cancel.clone()));
        let mut transcript = self.transcript.borrow_mut();
        transcript.error_message = None;
        self.failure.set(None);
        self.reply_omitted.set(false);
        Ok(cancel)
    }

    pub(super) fn end_run(&self) {
        self.taken_bytes.set(0);
        self.run.send_replace(None);
        // A nested call still running past the loop's last poll sends events no run will show. They
        // are stale now, so they are dropped rather than delivered to the next run.
        let mut nested = self.nested_rx.borrow_mut();
        while nested.try_recv().is_ok() {}
    }

    /// Delivers one event: `sink` sees it first, then the transcript applies it, then every
    /// listener sees it. `sink` must not re-enter the agent; listeners may read it.
    fn dispatch(&self, event: AgentEvent, sink: &mut dyn FnMut(AgentEvent)) {
        sink(event.clone());
        self.transcript.borrow_mut().apply(&event);
        for (_, listener) in self.listeners.borrow().iter() {
            listener(&event);
        }
    }

    async fn run(
        &self,
        start: Start,
        skip_initial_steering: bool,
        caller: &CancellationToken,
        sink: &mut dyn FnMut(AgentEvent),
        refresh: &dyn Fn(),
    ) -> Result<()> {
        let cancel = self.begin_run(caller)?;
        let system_prompt = self.system_prompt.borrow().clone();
        let messages = {
            let mut transcript = self.transcript.borrow_mut();
            transcript.held_by_run = true;
            transcript.run_finished_bytes = 0;
            transcript.run_in_context = 0;
            transcript.run_tail.clear();
            std::mem::take(&mut transcript.messages)
        };
        let context = Context {
            system_prompt,
            messages,
            tools: None,
            thinking_floor: self.thinking_floor.get(),
            conversation_key: self.conversation_key.get(),
        };
        self.taken_bytes.set(
            context
                .messages
                .iter()
                .map(Message::estimate_bytes)
                .sum::<u64>(),
        );
        let run_start = context.messages.len();
        let mut run = RunGuard {
            agent: self,
            context: Some(context),
            run_start,
            cancel: cancel.clone(),
        };

        // The first steering poll is skipped when the run starts from steering already drained
        // by `continue_from`, so one-at-a-time mode does not take a second message in the same
        // turn. Background completions are a separate source and are never skipped.
        let mut skip = skip_initial_steering;
        let mut get_steering = || {
            let mut messages = if skip {
                skip = false;
                Vec::new()
            } else {
                self.drain_steering()
            };
            if let Some(background) = &self.background {
                messages.extend((background.messages)());
            }
            messages
        };
        let mut take_brief_edits = || std::mem::take(&mut *self.brief_edits.borrow_mut());
        let take_request_settings = || {
            refresh();
            let next = self.next_request.borrow_mut().take();
            if let Some(on_apply) = next
                .as_ref()
                .and_then(|settings| settings.on_apply.as_ref())
            {
                on_apply();
            }
            next
        };
        // A peek, never a drain: a message a running tool sees must still reach the next request.
        // Urgent mail counts as queued steering, so a running tool call is told at once, as a forced steer.
        let urgent_waiting = || {
            self.background
                .as_ref()
                .and_then(|background| background.urgent.as_ref())
                .is_some_and(|peek| peek())
        };
        let steering_queued = || !self.steering.borrow().messages.is_empty() || urgent_waiting();
        // Urgent mail is always forced: a steer that waits for the tool call to finish would not be urgent.
        let steering_forced = || self.steering.borrow().head_forced() || urgent_waiting();
        let context_due = self.context_due.borrow().clone();
        let outage_wait = self.outage_wait.borrow().clone();
        let request_hold = self.request_hold.borrow().clone();
        let persisted = self.persisted.borrow().clone();
        let never = |_: &[Message]| false;
        let context_due: &dyn Fn(&[Message]) -> bool = context_due.as_deref().unwrap_or(&never);
        let output_budget = self.output_budget.borrow().clone();
        let no_budget = |_: &[Message]| None;
        let output_budget: &dyn Fn(&[Message]) -> Option<OutputBudget> =
            output_budget.as_deref().unwrap_or(&no_budget);
        let provider = self.provider.borrow().clone();
        let tools = Rc::clone(&self.tools.borrow());
        let offered = self.offered.borrow().clone();
        let job_reads = self
            .background
            .as_ref()
            .map(|background| &*background.landed);
        let mut config = AgentLoopConfig {
            provider: provider.as_ref(),
            tools: &tools,
            offered: offered.as_deref(),
            tool_policy: &self.tool_policy,
            tool_alias: self.tool_alias,
            retry: self.retry.borrow().clone(),
            hold_tick: self.hold_tick,
            loop_guard: self.loop_guard.borrow().clone(),
            continuation_prompt: &self.continuation_prompt,
            aborted: &self.aborted,
            nested: &self.nested_rx,
            thinking_level: &self.thinking_level,
            get_steering_messages: &mut get_steering,
            steering_queued: &steering_queued,
            steering_forced: &steering_forced,
            take_brief_edits: &mut take_brief_edits,
            take_request_settings: &take_request_settings,
            staged: &self.staged,
            hooks: &self.hooks,
            cache_prefix: &self.cache_prefix,
            model: &self.model,
            budget: self.budget.clone(),
            secrets: self.secrets.as_ref(),
            stream_rules: &self.stream_rules,
            stream_reaches: &self.stream_reaches,
            reply_omitted: &self.reply_omitted,
            context_due,
            request_hold: request_hold.as_deref(),
            persisted: persisted.as_deref(),
            job_reads,
            output_budget,
            outage_wait: outage_wait.as_deref(),
            record_request_context: self.record_request_context.get(),
            bad_reply: self.bad_reply.get(),
        };

        // The loop emits its own `AgentEnd` even when it fails. It is held back here, so the run
        // ends with one `AgentEnd` that follows the failure message, if there is one.
        let this = self;
        let mut emit = |event: AgentEvent| {
            if !matches!(event, AgentEvent::AgentEnd { .. }) {
                this.dispatch(event, sink);
            }
        };
        let result = match start {
            Start::Prompts(messages) => {
                let open_calls = self.open_calls.take();
                agent_loop(open_calls, messages, run.context(), &mut config, &cancel, &mut emit).await
            }
            Start::Continue => {
                agent_loop_continue(run.context(), &mut config, &cancel, &mut emit).await
            }
        };
        // A setting staged after the last request boundary applies now, so the next run's first
        // request takes it.
        if let Some(settings) = self.next_request.take() {
            self.adopt(settings);
        }

        let mut messages = run.restore();
        if let Err(error) = result {
            self.failure
                .set(error.downcast_ref::<ProviderError>().map(|p| p.code));
            let mut reply = failure_reply(&error, cancel.is_cancelled(), &self.model.borrow());
            // The error text can echo a secret the request carried; this reply bypasses the loop's events.
            if let (Some(secrets), Some(text)) = (self.secrets.as_ref(), reply.error_message.as_mut())
            {
                *text = secrets.obfuscate(text);
            }
            let message = Message::Assistant(reply.clone());
            self.dispatch(
                AgentEvent::MessageStart {
                    message: message.clone(),
                },
                sink,
            );
            self.dispatch(
                AgentEvent::MessageEnd {
                    message: message.clone(),
                },
                sink,
            );
            self.dispatch(
                AgentEvent::TurnEnd {
                    message: reply,
                    tool_results: Vec::new(),
                },
                sink,
            );
            messages.push(message);
        }
        // A run that pushed past a power-of-two capacity leaves slack in the transcript, which an
        // idle agent would otherwise hold for its whole life. The failure reply above is pushed into
        // the transcript too, so this comes after it.
        self.transcript.borrow_mut().messages.shrink_to_fit();
        self.dispatch(AgentEvent::AgentEnd { messages }, sink);
        Ok(())
    }
}

/// Whether the last reply of `messages` holds a tool call that no result after it answers.
fn last_call_unanswered(messages: &[Message]) -> bool {
    let mut answered = Vec::new();
    for message in messages.iter().rev() {
        match message {
            Message::ToolResult(result) => answered.push(result.tool_call_id.as_str()),
            Message::Assistant(reply) => {
                return reply.content.iter().any(|block| {
                    matches!(block, AssistantContent::ToolCall(call) if !answered.contains(&call.id.as_str()))
                });
            }
            Message::System(_) | Message::User(_) | Message::Custom(_) => {}
        }
    }
    false
}

const ABORTED_TEXT: &str = "Request aborted";

/// Wraps a stream so an aborted reply carries the error text `Request aborted`. A cancel that
/// reaches the provider after its credential lookup saves the same message as one that reaches it
/// before.
struct AbortedText(Rc<dyn StreamFn>);

impl StreamFn for AbortedText {
    fn stream<'a>(
        &'a self,
        context: &'a Context,
        level: ThinkingLevel,
        cancel: &'a CancellationToken,
        ledger: &'a mut Ledger<'_>,
        on_event: &'a mut dyn FnMut(AssistantMessageEvent),
    ) -> BoxFuture<'a, Result<AssistantMessage>> {
        Box::pin(async move {
            let mut reply = self
                .0
                .stream(context, level, cancel, ledger, on_event)
                .await?;
            if matches!(reply.stop_reason, StopReason::Aborted) {
                reply.error_message = Some(ABORTED_TEXT.to_string());
            }
            Ok(reply)
        })
    }

    fn advance(&self, failure: &ProviderError, retries_spent: bool) -> bool {
        self.0.advance(failure, retries_spent)
    }

    fn begin_call(&self) {
        self.0.begin_call();
    }

    fn send_hold(&self) -> Option<Duration> {
        self.0.send_hold()
    }
}

/// The reply that records a failed run. A cancelled run gets the aborted message: no content,
/// stop reason `Aborted`, error text `Request aborted`, whichever of
/// the provider's cancel path or the loop's own end the cancel reached first. Any other
/// failure is `Error` with the error's text.
fn failure_reply(error: &anyhow::Error, aborted: bool, model: &ModelRef) -> AssistantMessage {
    let (content, stop_reason, error_message) = if aborted {
        (Vec::new(), StopReason::Aborted, ABORTED_TEXT.to_string())
    } else {
        (
            vec![AssistantContent::Text(TextContent {
                text: String::new(),
            })],
            StopReason::Error,
            format!("{error:#}"),
        )
    };
    AssistantMessage {
        content,
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        response_model: None,
        response_id: None,
        usage: Usage::default(),
        stop_reason,
        error_message: Some(error_message),
        timestamp: now_ms(),
        duration_ms: None,
        thinking_level: None,
        web_sources: Vec::new(),
        paused_blocks: Vec::new(),
        replay_key: None,
    }
}
