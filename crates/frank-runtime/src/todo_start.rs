//! The mid-run todo reminders. An empty list can get a start reminder once per prompt. An open
//! list can get a progress reminder after 12 successful work results without a list change, and
//! re-arms after each delivered reminder, up to `todo.remindersMax` per prompt. Both are hidden
//! and ride the steering poll after a continuing tool batch. A rebuild recovers the current
//! prompt's reminder state from the session journal.
//!
//! Source: none (new code)

use std::collections::HashSet;
use std::ops::{Deref, DerefMut};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use frank_agent::agent::{Agent, BackgroundJobs};
use frank_agent::hooks::{AfterVerdict, CallHooks, HookVerdict, Hooks};
use frank_config::text::fill;
use frank_extensions::hooks::merge;
use frank_tool_trait::types::{AgentToolResult, BoxFuture};
use frank_types::{
    AgentEvent, AssistantContent, CustomMessage, Message, StopReason, ToolCall, ToolResultMessage,
    UserMessageContent, now_ms,
};
use tokio_util::sync::CancellationToken;

use crate::prompt::Text;
use crate::runtime::setup::Setup;
use frank_session::session::store::{SessionManager, SessionReader};
use frank_session::session::todo::{TodoList, is_open};
use frank_settings::todo::TodoSettings;
use frank_tool_api::todo::{TodoPhase, phases_in};
use frank_tools_lanes::tools::ask::{answered_question, open_ask_details};

const START_TYPE: &str = "todo-start";
const PROGRESS_TYPE: &str = "todo-progress";
const PROGRESS_AFTER: usize = 12;

enum Due {
    Start,
    Progress,
}

fn actionable(phases: &[TodoPhase]) -> bool {
    phases
        .iter()
        .flat_map(|phase| &phase.tasks)
        .any(|task| is_open(task.status))
}

fn successful_work(result: &ToolResultMessage) -> bool {
    !result.is_error && result.tool_name != frank_tools::todo::NAME.as_str()
}

fn todo_snapshot(result: &ToolResultMessage) -> Option<Vec<TodoPhase>> {
    let details = result.details.as_ref()?;
    if result.tool_name != frank_tools::todo::NAME.as_str()
        || result.is_error
        || details.get("op").and_then(serde_json::Value::as_str) == Some("view")
    {
        return None;
    }
    phases_in(Some(details))
}

fn open_ask(result: &ToolResultMessage) -> bool {
    open_ask_details(result.details.as_ref(), &result.tool_call_id).is_some()
}

#[derive(Default)]
struct JournalBatch {
    results: usize,
    work: usize,
    snapshots: Vec<Vec<TodoPhase>>,
}

enum JournalStep {
    Batch { batch: JournalBatch, complete: bool },
    Delivered(Option<Vec<TodoPhase>>),
}

#[derive(Default)]
struct Progress {
    /// Calls finished since the newest prompt.
    calls: usize,
    /// This prompt's one decision is made.
    asked: bool,
    /// Progress nudges delivered since the newest prompt.
    nudges: usize,
    /// The run has not had a reply yet, so a user message now is its prompt.
    opening: bool,
    /// A call of the current batch ends the run.
    ending: bool,
    /// The message waits for the next poll.
    due: Option<Due>,
    /// Successful work results since the last list change or delivered nudge.
    cadence: usize,
    phases: Vec<TodoPhase>,
    open_asks: HashSet<String>,
    cancel: Option<CancellationToken>,
}

impl Progress {
    /// Rebuild the current prompt's counters from its tool batches. A user message after a tool
    /// result or a reply with calls is a steer or harness reminder, not a new prompt. Older
    /// messages can supply the list at the prompt boundary and asks still waiting for an answer.
    fn from_journal(session: &SessionReader, phases: Vec<TodoPhase>) -> anyhow::Result<Self> {
        let mut progress = Self {
            phases,
            ..Self::default()
        };
        let mut current_prompt = true;
        let mut user_seen = false;
        let mut answered = HashSet::new();
        let mut batch = JournalBatch::default();
        let mut steps = Vec::new();
        let mut recorded = None;
        for message in session.branch_messages_newest_first() {
            match message? {
                Message::User(user) => {
                    user_seen = true;
                    if let UserMessageContent::Text(text) = &user.content
                        && let Some(id) = answered_question(text)
                    {
                        answered.insert(id.to_owned());
                    }
                }
                Message::ToolResult(result) => {
                    if !answered.contains(&result.tool_call_id) && open_ask(&result) {
                        progress.open_asks.insert(result.tool_call_id.clone());
                    }
                    if current_prompt {
                        progress.calls += 1;
                        user_seen = false;
                        batch.results += 1;
                        batch.work += usize::from(successful_work(&result));
                        batch.snapshots.extend(todo_snapshot(&result));
                    } else if recorded.is_none() {
                        recorded = todo_snapshot(&result);
                    }
                }
                Message::Assistant(reply) if current_prompt => {
                    let calls = reply
                        .content
                        .iter()
                        .filter(|content| matches!(content, AssistantContent::ToolCall(_)))
                        .count();
                    let ends_turn = calls == 0
                        || matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted);
                    if !ends_turn {
                        user_seen = false;
                    } else if user_seen {
                        current_prompt = false;
                    }
                    if calls != 0 || batch.results != 0 {
                        steps.push(JournalStep::Batch {
                            complete: batch.results == calls && !ends_turn,
                            batch: std::mem::take(&mut batch),
                        });
                    }
                }
                round if round.is_ask_round() => user_seen = true,
                Message::Custom(custom) if current_prompt => match custom.custom_type.as_str() {
                    START_TYPE => progress.asked = true,
                    PROGRESS_TYPE => {
                        steps.push(JournalStep::Delivered(phases_in(custom.details.as_ref())))
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        if batch.results != 0 {
            steps.push(JournalStep::Batch {
                batch,
                complete: false,
            });
        }
        for step in steps.into_iter().rev() {
            match step {
                JournalStep::Batch { batch, complete } => {
                    let mut changed = false;
                    for phases in batch.snapshots.into_iter().rev() {
                        changed |= recorded.as_ref() != Some(&phases);
                        recorded = Some(phases);
                    }
                    if changed || !complete {
                        // A list change resets the count, and a partial batch's work lands with
                        // its turn end rather than here.
                        progress.cadence = 0;
                    } else if recorded.as_deref().is_some_and(actionable) {
                        progress.cadence += batch.work;
                    }
                }
                JournalStep::Delivered(phases) => {
                    recorded = phases.or(recorded);
                    progress.nudges += 1;
                    // A delivered nudge re-arms the count so only work after it counts again.
                    progress.cadence = 0;
                }
            }
        }
        // A list not backed by these results may have changed outside the journal. Do not
        // credit work from before that change.
        if recorded
            .as_ref()
            .is_some_and(|recorded| recorded != &progress.phases)
        {
            progress.cadence = 0;
        }
        Ok(progress)
    }

    fn sync_phases(&mut self, phases: Vec<TodoPhase>) -> bool {
        if self.phases == phases {
            return false;
        }
        self.phases = phases;
        self.cadence = 0;
        true
    }
}

/// The call hook, event listener and message source that send the reminder.
struct TodoStart {
    after: usize,
    /// The same cap as the stop reminders: most progress nudges one prompt gets.
    max: usize,
    list: TodoList,
    /// Read at send time, so a changed texts file reaches an agent that is already running.
    setup: Arc<Setup>,
    progress: Mutex<Seed>,
}

/// The progress, with the journal it is read from until something first reads it. The journal of
/// the snapshot is read on the first event or call, not at mount, so an open pays nothing for a
/// reminder the run has not reached yet; the snapshot is the session as mount saw it, so the
/// progress is the one mount would have built.
struct Seed {
    progress: Progress,
    journal: Option<SessionReader>,
    journal_phases: Option<Vec<TodoPhase>>,
}

impl Deref for Seed {
    type Target = Progress;

    fn deref(&self) -> &Progress {
        &self.progress
    }
}

impl DerefMut for Seed {
    fn deref_mut(&mut self) -> &mut Progress {
        &mut self.progress
    }
}

/// The reminder of one agent, empty when it is off.
pub(crate) struct Mounted(Option<Arc<TodoStart>>);

/// The reminders for one agent, with the progress `session` records. With reminders off or
/// no todo tool offered, neither is mounted and no journal is read.
pub(crate) fn mount(
    settings: &TodoSettings,
    todo_offered: bool,
    list: TodoList,
    setup: &Arc<Setup>,
    session: &SessionManager,
) -> anyhow::Result<Mounted> {
    if !settings.reminders || !todo_offered {
        return Ok(Mounted(None));
    }
    let phases = list.phases();
    let reader = session.reader()?;
    Ok(Mounted(Some(Arc::new(TodoStart {
        after: settings.start_after_calls,
        max: settings.reminders_max,
        list,
        setup: Arc::clone(setup),
        progress: Mutex::new(Seed {
            progress: Progress::default(),
            journal: Some(reader),
            journal_phases: Some(phases),
        }),
    }))))
}

impl Mounted {
    /// `hooks` with the reminder's call hook, and `background` with the due reminder after its own
    /// messages.
    pub(crate) fn wire(
        &self,
        hooks: Hooks,
        background: Option<BackgroundJobs>,
    ) -> (Hooks, Option<BackgroundJobs>) {
        let Some(todo_start) = &self.0 else {
            return (hooks, background);
        };
        let call = Hooks {
            call: Arc::from([Arc::clone(todo_start) as Arc<dyn CallHooks>]),
            ..Hooks::default()
        };
        let background = background.map(|source| {
            let this = Arc::clone(todo_start);
            let inner = source.messages;
            BackgroundJobs {
                messages: Rc::new(move || {
                    let mut messages = inner();
                    messages.extend(this.take());
                    messages
                }),
                ..source
            }
        });
        (merge(hooks, call), background)
    }

    /// Feeds `agent`'s events to the reminder.
    pub(crate) fn watch(&self, agent: &Agent) {
        if let Some(todo_start) = &self.0 {
            let this = Arc::clone(todo_start);
            agent.subscribe(move |event| this.observe(event));
        }
    }
}

impl TodoStart {
    fn progress(&self) -> MutexGuard<'_, Seed> {
        let mut seed = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        if let (Some(reader), Some(phases)) = (seed.journal.take(), seed.journal_phases.take()) {
            seed.progress = match Progress::from_journal(&reader, phases) {
                Ok(progress) => progress,
                Err(error) => {
                    eprintln!(
                        "frank: warning: could not read the journal for the todo progress: {error:#}"
                    );
                    Progress::default()
                }
            };
        }
        seed
    }

    fn observe(&self, event: &AgentEvent) {
        match event {
            AgentEvent::AgentStart => {
                let mut progress = self.progress();
                progress.opening = true;
                progress.due = None;
                progress.cancel = None;
            }
            AgentEvent::TurnStart => self.progress().ending = false,
            // A user message later in the run is a steer or a harness reminder, not a new prompt.
            // A wake-up run has no user message, so the count and the decision carry over. A round
            // Frank starts for an ask is a new prompt.
            AgentEvent::MessageEnd {
                message: message @ (Message::User(_) | Message::Custom(_)),
            } if matches!(message, Message::User(_)) || message.is_ask_round() => {
                let mut progress = self.progress();
                if crate::todo_reminder::opens_prompt(progress.opening, message) {
                    progress.calls = 0;
                    progress.asked = false;
                    progress.nudges = 0;
                    progress.cadence = 0;
                    progress.phases = self.list.phases();
                }
                if let Message::User(user) = message
                    && let UserMessageContent::Text(text) = &user.content
                    && let Some(id) = answered_question(text)
                {
                    progress.open_asks.remove(id);
                }
            }
            AgentEvent::MessageEnd {
                message: Message::ToolResult(result),
            } if open_ask(result) => {
                self.progress()
                    .open_asks
                    .insert(result.tool_call_id.clone());
            }
            AgentEvent::TurnEnd { tool_results, .. } => {
                let mut progress = self.progress();
                progress.opening = false;
                progress.calls += tool_results.len();
                // A batch can change the list and then restore it. Count none of that work.
                let changed = progress.sync_phases(self.list.phases())
                    || tool_results
                        .iter()
                        .filter_map(todo_snapshot)
                        .any(|phases| phases != progress.phases);
                if changed {
                    progress.cadence = 0;
                } else if actionable(&progress.phases) {
                    progress.cadence += tool_results
                        .iter()
                        .filter(|result| successful_work(result))
                        .count();
                }
                if !tool_results.is_empty() && !progress.ending {
                    if self.after > 0 && !progress.asked && progress.calls >= self.after {
                        progress.asked = true;
                        // A finished list counts as a list.
                        if progress.phases.iter().all(|phase| phase.tasks.is_empty()) {
                            progress.due = Some(Due::Start);
                        }
                    }
                    if progress.cadence >= PROGRESS_AFTER
                        && progress.nudges < self.max
                        && progress.open_asks.is_empty()
                    {
                        progress.due = Some(Due::Progress);
                    }
                }
            }
            AgentEvent::AgentEnd { .. } => self.progress().due = None,
            _ => {}
        }
    }

    fn take(&self) -> Option<Message> {
        let mut progress = self.progress();
        let (custom_type, text, details) = match progress.due.take()? {
            Due::Start => (
                START_TYPE,
                fill(
                    // A texts load that fails after mount sends no reminder this time.
                    self.setup
                        .prompt_texts()
                        .ok()?
                        .get(Text::TodoStartReminder)
                        .trim_end(),
                    &[("count", &progress.calls.to_string())],
                ),
                None,
            ),
            Due::Progress => {
                if progress.sync_phases(self.list.phases())
                    || !progress.open_asks.is_empty()
                    || !progress
                        .cancel
                        .as_ref()
                        .is_some_and(|cancel| !cancel.is_cancelled())
                {
                    return None;
                }
                let texts = self.setup.prompt_texts().ok()?;
                let text = crate::todo_reminder::compaction_note(
                    &self.list,
                    texts.get(Text::TodoCompactionNote),
                )?;
                if progress.sync_phases(self.list.phases()) {
                    return None;
                }
                progress.cadence = 0;
                progress.nudges += 1;
                // The snapshot ties the sent reminder to this stretch even for a list loaded
                // from a sidecar rather than a todo result on this branch.
                (
                    PROGRESS_TYPE,
                    text,
                    Some(
                        serde_json::json!({ "phases": &progress.phases, "origin": "frank-harness" }),
                    ),
                )
            }
        };
        Some(Message::Custom(CustomMessage {
            custom_type: custom_type.to_owned(),
            content: UserMessageContent::Text(text),
            display: false,
            details,
            timestamp: now_ms(),
        }))
    }
}

impl CallHooks for TodoStart {
    fn before<'a>(
        &'a self,
        _call: &'a ToolCall,
        _parent: Option<&'a str>,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, HookVerdict> {
        Box::pin(async { HookVerdict::Pass })
    }

    fn after<'a>(
        &'a self,
        _call: &'a ToolCall,
        parent: Option<&'a str>,
        result: &'a AgentToolResult,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, AfterVerdict> {
        Box::pin(async move {
            if parent.is_none() {
                let mut progress = self.progress();
                progress.ending |= result.terminate;
                progress.cancel.get_or_insert_with(|| cancel.clone());
            }
            AfterVerdict::Pass
        })
    }
}
