//! The todo reminder. When a run stops, or an agent hands in with `yield`, while its job still owes its
//! todo list something ([`owed`]), the model is held: a stop gets one reminder as its next message and the
//! run goes on, and a hand-in is refused with what is owed named. Only a hand-in the `yield` tool accepted
//! is judged: the refusal replaces that accepted result, so the payload it holds passed every check of the
//! tool. Stop reminders and refused hand-ins count together against `todo.remindersMax` per prompt. A
//! prompt starts at its opening user or ask-round message; a mid-run steer, a harness reminder or the
//! advisor's note is not a new prompt, and a queued follow-up starts its own run and prompt. Once that
//! cap is spent, a stop ends the run and a hand-in is accepted, and the lane then settles `failed` with
//! what is owed named.
//!
//! A job owes its pending and in-progress items. A lane also owes the items it dropped or blocked, until
//! someone else has checked the work ([`SkipCheck`]). A lane whose brief names a playbook and that has no todo
//! list at all owes that list; once it has one, only the items count. A rebuilt agent reads the brief back
//! from the session journal.
//!
//! Source: packages/coding-agent/src/session/todo-tracker.ts lines 233-326 (`checkCompletion`, its
//! gates and the reminder text) at reference repository 1c291b87e4. The gates and the text are lifted; the
//! closing-question check is in `awaiting`, and the children and jobs checks call the owners
//! `frank_children` and `tools::jobs`. The hand-in refusal is new code.

pub(crate) mod awaiting;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use frank_agent::agent::Agent;
use frank_agent::hooks::{
    AfterVerdict, CallHooks, HookVerdict, Hooks, StopHooks, StopVerdict, StopView,
};
use frank_archive::claim_check::{landing_sha, parse_ready_line};
use frank_lanes::children::{ChildRegistry, NO_TODO_LIST, open_todos_error};
use frank_loader::brief::says_no_review;
use frank_loader::playbook_header::{Gate, SeatGates};
use frank_loader::workflow_check::declared_playbook;
use frank_config::text::{AskText, fill};
use frank_tool_trait::types::{AgentToolResult, BoxFuture};
use frank_types::{
    AgentEvent, CustomMessage, Message, StopReason, TextContent, ToolCall, UserContent,
    UserMessageContent, now_ms,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::prompt::{PromptTexts, Text};
use crate::runtime::setup::Setup;
use frank_session::session::store::{SessionManager, user_message_text};
use frank_session::session::todo::{TodoList, is_open};
use frank_settings::land::trunk_ref;
use frank_settings::lanes::LanesSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::todo::TodoSettings;
use frank_tool_api::todo::{TodoItem, TodoPhase, TodoStatus};
use frank_tools::jobs::Jobs;
use frank_tools_lanes::tools::ask::{answered_question, open_ask_details, open_questions_in};
use frank_tools_lanes::tools::task::land::{ReviewRule, named_commits, playbook_gates, review_hold};
use frank_tools_lanes::tools::yield_tool::{
    self, brief_is_research_lane, brief_is_shared_checkout, contained_in_trunk, opening_line, yield_is_blocked,
    yield_report_text,
};

/// The `custom_type` of a reminder message; the cap counts these with the refused hand-ins.
const REMINDER_TYPE: &str = "todo-reminder";

/// The `details.yield.case` of a refused hand-in. The payload the `yield` tool accepted, its result's
/// `details.data`, sits under `details.yield.` [`HELD_KEY`]. The daemon reads both to keep the payload
/// as the lane's report without counting it as delivered while the run goes on.
pub const HAND_IN_CASE: &str = "todo-open";
/// The key, beside `status` and `case`, under which a refused hand-in carries its payload.
pub const HELD_KEY: &str = "held";

/// What a job still owes its todo list.
pub(crate) enum Owed {
    /// Its unfinished items, under their phases.
    Items {
        phases: Vec<TodoPhase>,
        /// The sentence that says why the dropped and blocked ones are owed too; empty when none is.
        why: String,
    },
    /// The list itself, which its brief asks for and it never wrote.
    List,
}

impl Owed {
    /// The error a lane that ends owing this settles with.
    pub(crate) fn error(&self) -> String {
        match self {
            Self::Items { phases, .. } => {
                let items: Vec<String> = phases.iter().flat_map(|phase| &phase.tasks).map(named).collect();
                open_todos_error(&items)
            }
            Self::List => NO_TODO_LIST.to_owned(),
        }
    }
}

/// What a job that ends on `report` still owes `list`, `None` when nothing. The hand-in refusal, the stop
/// reminder and the daemon's settle and nudge (`Chat::owed_todos`) all ask this. `report` is a hand-in's payload,
/// or the last text of a run that only stopped. Only a lane has a `brief` and hands in a report, so only a lane
/// can owe the list or an item it dropped or blocked, and only a lane's `BLOCKED` report owes nothing: a chat
/// outside a lane owes its open items whatever it replies. `check` runs only when a lane skipped an item.
pub(crate) async fn owed(
    list: &TodoList,
    brief: Option<&str>,
    report: &Value,
    check: &SkipCheck,
    hand_in: bool,
) -> Option<Owed> {
    if list.is_lane() && yield_is_blocked(report) {
        return None;
    }
    let phases = list.phases();
    let skips = list.is_lane()
        && phases.iter().flat_map(|phase| &phase.tasks).any(|task| is_skipped(task.status));
    let why = if skips { check.unchecked(brief, report).await } else { None };
    let open = phases.iter().flat_map(|phase| &phase.tasks).any(|task| is_open(task.status));
    // A READY hand-in that its own reviewer and verifier both passed is finished: its open items are done, as its report says.
    let passed = list.is_lane() && open && check.passed(brief, report).await;
    let no_list = phases.iter().all(|phase| phase.tasks.is_empty());
    // At a hand-in the report step is the hand-in itself: it is finished by the accepted result, not owed.
    let owes = |task: &TodoItem| {
        (is_open(task.status) && !passed && !(hand_in && is_hand_in_step(&task.content)))
            || (why.is_some() && is_skipped(task.status) && !(hand_in && is_hand_in_step(&task.content)))
    };
    let unfinished: Vec<TodoPhase> = phases
        .into_iter()
        .map(|phase| TodoPhase {
            name: phase.name,
            tasks: phase.tasks.into_iter().filter(|task| owes(task)).collect(),
        })
        .filter(|phase| !phase.tasks.is_empty())
        .collect();
    if !unfinished.is_empty() {
        return Some(Owed::Items {
            phases: unfinished,
            why: why.unwrap_or_default(),
        });
    }
    (list.is_lane() && no_list && brief.is_some_and(names_playbook)).then_some(Owed::List)
}

/// Whether `message` opens a prompt while a run is in its opening window: a user message or an ask
/// round before the run's first `TurnEnd`. A user message later in the run is a steer or a harness
/// reminder, and the advisor's follow-up note is not a prompt.
pub(crate) fn opens_prompt(opening: bool, message: &Message) -> bool {
    opening && (matches!(message, Message::User(_)) || message.is_ask_round())
}

/// Whether `brief` names a playbook, whose steps the job keeps in its todo list.
fn names_playbook(brief: &str) -> bool {
    declared_playbook(brief).is_some()
}

/// Whether an item is the hand-in itself: it opens with a report verb (`Yield`, `Report`, `Write`, `Open`, `Hand in`,
/// `Submit`, `Finish`, `Return`, after an optional `Step N:`), names `yield`, `report` or `hand in`, and says no work
/// word (a verb of running, checking, committing or reading, or `after` and `before`). A work word right after `per` or
/// `exact` is a noun of the report (`per build`, `exact-diff`), not work. Its words after the verb
/// describe the report's contents: `Yield report with verdict first, evidence, fix plan` and `Write report to vault and
/// yield` are the hand-in; `Yield report after verify`, `Run verification and yield` and `Commit change and yield` carry
/// other work and stay owed.
fn is_hand_in_step(content: &str) -> bool {
    const LEAD_WORDS: [&str; 8] = ["yield", "report", "write", "open", "hand", "submit", "finish", "return"];
    const WORK_WORDS: [&str; 25] = [
        "run", "running", "verify", "verified", "check", "checked", "test", "commit", "push", "queue", "land",
        "measure", "trace", "search", "start", "diff", "build", "prebuild", "after", "before", "wait",
        "confirm", "locate", "patch", "review",
    ];
    let lower = content.to_lowercase();
    let mut words = lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).peekable();
    if words.peek() == Some(&"step") {
        words.next();
        while words.peek().is_some_and(|w| w.chars().all(|c| c.is_ascii_digit())) {
            words.next();
        }
    }
    let words: Vec<&str> = words.collect();
    let names_step = words.iter().any(|w| matches!(*w, "yield" | "report")) || words.windows(2).any(|p| p == ["hand", "in"]);
    names_step
        && words.first().is_some_and(|w| LEAD_WORDS.contains(w))
        && !words.iter().enumerate().any(|(i, w)| {
            WORK_WORDS.contains(w) && !(i > 0 && matches!(words[i - 1], "per" | "exact"))
        })
}

/// Whether an item was given up unfinished: dropped (a lane's `rm` drops too) or blocked.
fn is_skipped(status: TodoStatus) -> bool {
    matches!(status, TodoStatus::Abandoned | TodoStatus::Blocked)
}

/// How every reason a skipped item is still owed opens.
const SKIPPING: &str = "Dropping or blocking an item doesn't finish it";

/// The line of `assets/texts/lane_tree_worker.md` that tells a lane its parent checks its branch.
const PARENT_CHECKS: &str = "Your parent lane merges your branch and checks it";

/// What decides whether the items a lane dropped or blocked may stay unfinished: they may only when someone
/// else has checked the work.
pub(crate) struct SkipCheck {
    setup: Arc<Setup>,
    /// The session file, beside which the child ledger names the reviewer and verifier the lane ran.
    transcript: Option<PathBuf>,
}

impl SkipCheck {
    pub(crate) fn of(setup: &Arc<Setup>, session: &SessionManager) -> Self {
        Self {
            setup: Arc::clone(setup),
            transcript: session.path().map(Path::to_path_buf),
        }
    }

    /// Whether `report` opens `READY <sha>` and the lane's own reviewer and verifier both passed that commit, by the
    /// hold landing applies with the archive veto landing reads. `false` for any other report, and for a brief that says
    /// no review runs. Runs git, on a blocking thread.
    async fn passed(&self, brief: Option<&str>, report: &Value) -> bool {
        let brief = brief.unwrap_or_default().to_owned();
        if says_no_review(&brief) {
            return false;
        }
        let text = yield_report_text(report).unwrap_or_default();
        let Some(head) = landing_sha(opening_line(&text).unwrap_or_default()) else {
            return false;
        };
        let (setup, transcript) = (Arc::clone(&self.setup), self.transcript.clone());
        tokio::task::spawn_blocking(move || {
            // The READY sha must be the lane's own HEAD: a commit made after it is unreviewed and owes its items.
            let at_head = std::process::Command::new("git")
                .arg("-C")
                .arg(&setup.cwd)
                .args(["rev-parse", "HEAD"])
                .output()
                .is_ok_and(|out| {
                    out.status.success() && String::from_utf8_lossy(&out.stdout).trim().eq_ignore_ascii_case(&head)
                });
            if !at_head {
                return false;
            }
            let settings = &setup.loaded.settings;
            let gates = SeatGates {
                reviewer: Gate::Required,
                verifier: Gate::Required,
                ..playbook_gates(&brief, &setup.selected_profile())
            };
            let search = settings.get::<SessionSearchSettings>();
            let rule = ReviewRule::of(settings.get::<LanesSettings>()).with_archive_result(
                frank_archive::session_archive::archive_path(&setup.agent_dir, search.archive_path.as_deref())
                    .map_err(|error| error.to_string()),
            );
            review_hold(transcript.as_deref(), &setup.cwd, &head, &rule, gates, &trunk_ref(settings), true).is_ok()
        })
        .await
        .unwrap_or(false)
    }

    /// Why the items a lane dropped or blocked are still owed when it ends on `report`: the sentence its
    /// refusal carries, `None` when they are not. They are not when `brief` says the parent checks the work or
    /// that no review runs, when the report opens `READY <sha>` and the lane's own reviewer and verifier passed
    /// that commit, and when it opens `ROUTINE` or `ALREADY-FIXED` and names a commit the trunk already holds.
    /// A `deliverable: research` brief ships no commit, so nothing it dropped hides unshipped code: not owed.
    /// The last two run git, on a blocking thread.
    async fn unchecked(&self, brief: Option<&str>, report: &Value) -> Option<String> {
        if brief.is_some_and(|text| {
            text.contains(PARENT_CHECKS)
                || brief_is_shared_checkout(Some(text))
                || says_no_review(text)
                || brief_is_research_lane(text)
        }) {
            return None;
        }
        let text = yield_report_text(report).unwrap_or_default();
        let opener = opening_line(&text).unwrap_or_default();
        let head = landing_sha(opener);
        let says_done = parse_ready_line(opener).is_some_and(|(word, _)| {
            word.eq_ignore_ascii_case("ROUTINE") || word.eq_ignore_ascii_case("ALREADY-FIXED")
        });
        if head.is_none() && !says_done {
            return Some(format!("{SKIPPING} in a report nobody else has checked."));
        }
        let (setup, transcript) = (Arc::clone(&self.setup), self.transcript.clone());
        let brief = brief.unwrap_or_default().to_owned();
        let checked = tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let (asked, why) = match &head {
                Some(sha) => ("the reviews of its READY commit", unreviewed(&setup, transcript.as_deref(), &brief, sha)),
                None => ("the commits its report names", none_on_trunk(&setup, &text)),
            };
            eprintln!(
                "frank: skipped todo items in {}: checked {asked} in {} ms, {}",
                setup.cwd.display(),
                started.elapsed().as_millis(),
                if why.is_some() { "still owed" } else { "accepted" },
            );
            why
        })
        .await;
        checked.unwrap_or_else(|error| Some(format!("{SKIPPING}, and the check of the work did not finish: {error}")))
    }
}

/// Why the commit `sha` a lane hands in is unchecked, by the hold landing applies (`review_hold`) with a
/// verifier required whatever the playbook says. `None` when its reviewer and verifier passed it. Runs git.
fn unreviewed(setup: &Setup, transcript: Option<&Path>, brief: &str, sha: &str) -> Option<String> {
    let settings = &setup.loaded.settings;
    let gates = SeatGates {
        verifier: Gate::Required,
        ..playbook_gates(brief, &setup.selected_profile())
    };
    let rule = ReviewRule::of(settings.get::<LanesSettings>());
    review_hold(transcript, &setup.cwd, sha, &rule, gates, &trunk_ref(settings), false)
        .err()
        .map(|error| format!("{SKIPPING} while the commit you hand in is unchecked: {error}"))
}

/// Why a `ROUTINE` or `ALREADY-FIXED` report does not show the work is done: it names no commit the trunk
/// holds. `None` when it names one. Runs git.
fn none_on_trunk(setup: &Setup, report: &str) -> Option<String> {
    let trunk = trunk_ref(&setup.loaded.settings);
    let held = named_commits(&setup.cwd, report)
        .iter()
        .any(|sha| contained_in_trunk(&setup.cwd, sha, &trunk));
    (!held).then(|| format!("{SKIPPING} in a report that names no commit on {trunk} that already does the work."))
}

/// The reminder of one agent. Its stop hook and its call hook are the same object, so a stop and a
/// hand-in count against one cap.
pub struct TodoReminder {
    list: TodoList,
    max: usize,
    children: Arc<ChildRegistry>,
    jobs: Arc<Jobs>,
    ask: AskText,
    template: String,
    no_list_text: String,
    check: SkipCheck,
    cycle: Mutex<Cycle>,
}

/// What the cap and the open asks read, kept from the agent's own messages.
#[derive(Default)]
struct Cycle {
    /// Stop reminders and refused hand-ins sent since the newest prompt.
    sent: usize,
    /// The run is in its opening window: true from `AgentStart` until the first `TurnEnd`.
    opening: bool,
    /// The asks the run sent that no answer has closed yet.
    open_asks: HashSet<String>,
    /// The brief, `None` until the job has it. Kept across prompts: a later prompt is no brief.
    brief: Option<String>,
}

/// The reminder of one agent, empty when it is off.
pub(crate) struct Mounted(Option<Arc<TodoReminder>>);

/// The reminder for one agent. The brief is read back from `session`, because a resumed lane's new prompt
/// has no `playbook:` line. With reminders off or no todo tool offered, it is empty and no journal is read.
pub(crate) fn mount(
    setup: &Arc<Setup>,
    todo_offered: bool,
    list: TodoList,
    children: Arc<ChildRegistry>,
    jobs: Arc<Jobs>,
    texts: &PromptTexts,
    session: &SessionManager,
) -> anyhow::Result<Mounted> {
    let settings = setup.loaded.settings.get::<TodoSettings>();
    if !settings.reminders || !todo_offered {
        return Ok(Mounted(None));
    }
    let cycle = Cycle {
        brief: session.original_brief()?,
        ..Cycle::default()
    };
    Ok(Mounted(Some(Arc::new(TodoReminder {
        list,
        max: settings.reminders_max,
        children,
        jobs,
        ask: setup.app.text_table.tools.ask.clone(),
        template: texts.get(Text::TodoStopReminder).to_owned(),
        no_list_text: texts.get(Text::TodoMissingReminder).to_owned(),
        check: SkipCheck::of(setup, session),
        cycle: Mutex::new(cycle),
    }))))
}

impl Mounted {
    /// The reminder's call hook and stop hook: the same object in both lists. Empty when it is off.
    pub(crate) fn hooks(&self) -> Hooks {
        let Some(reminder) = &self.0 else {
            return Hooks::default();
        };
        Hooks {
            call: Arc::from([Arc::clone(reminder) as Arc<dyn CallHooks>]),
            stop: Arc::from([Arc::clone(reminder) as Arc<dyn StopHooks>]),
            ..Hooks::default()
        }
    }

    /// Feeds `agent`'s messages to the reminder, which restarts its cap at each prompt and tracks its asks.
    pub(crate) fn watch(&self, agent: &Agent) {
        if let Some(reminder) = &self.0 {
            let this = Arc::clone(reminder);
            agent.subscribe(move |event| this.observe(event));
        }
    }
}

impl TodoReminder {
    fn cycle(&self) -> MutexGuard<'_, Cycle> {
        self.cycle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records the messages the cap, the open asks and the brief are read from. A user or ask-round
    /// message in the run's opening window starts a new prompt; a later user message is a steer or a
    /// harness reminder, and the advisor's note is not a prompt.
    fn observe(&self, event: &AgentEvent) {
        match event {
            AgentEvent::AgentStart => {
                self.cycle().opening = true;
                return;
            }
            AgentEvent::TurnEnd { .. } => {
                self.cycle().opening = false;
                return;
            }
            _ => {}
        }
        let message = match event {
            AgentEvent::MessageEnd { message } => message,
            // The journal's brief takes the same edit, and `Chat::owed_todos` reads that one.
            AgentEvent::BriefAmended {
                edit,
                applied: true,
                ..
            } => {
                self.cycle().brief = Some(edit.after.clone());
                return;
            }
            _ => return,
        };
        let mut cycle = self.cycle();
        if opens_prompt(cycle.opening, message) {
            cycle.sent = 0;
        }
        match message {
            Message::User(user) => {
                if cycle.brief.is_none() {
                    cycle.brief = Some(user_message_text(&user.content));
                }
                if let UserMessageContent::Text(text) = &user.content
                    && let Some(id) = answered_question(text)
                {
                    cycle.open_asks.remove(id);
                }
            }
            Message::ToolResult(result)
                if open_ask_details(result.details.as_ref(), &result.tool_call_id).is_some() =>
            {
                cycle.open_asks.insert(result.tool_call_id.clone());
            }
            _ => {}
        }
    }

    /// Whether the run waits on its own children or background jobs, which wake it themselves.
    fn waiting(&self) -> bool {
        self.children.running_count() > 0
            || self.children.pending_completions() > 0
            || self.jobs.summaries().iter().any(|job| job.running)
    }

    /// What the job still owes its todo list when it ends on `report`.
    async fn owed(&self, report: &Value, hand_in: bool) -> Option<Owed> {
        let brief = self.cycle().brief.clone();
        owed(&self.list, brief.as_deref(), report, &self.check, hand_in).await
    }

    /// The text that asks for what is `owed`, as reminder `attempt` of the prompt.
    fn text(&self, owed: &Owed, attempt: usize) -> String {
        let (template, (count, list), why) = match owed {
            Owed::Items { phases, why } => (&self.template, listing(phases), why.as_str()),
            Owed::List => (&self.no_list_text, (0, String::new()), ""),
        };
        fill(
            template.trim_end(),
            &[
                ("count", &count.to_string()),
                ("list", &list),
                ("why", why),
                ("attempt", &attempt.to_string()),
                ("max", &self.max.to_string()),
            ],
        )
    }

    /// The refusal of a hand-in whose job still owes its todo list something.
    /// `payload` is what the `yield` tool accepted: an object, or the last reply's text for a bare call.
    /// `None` when the accepted result stands: nothing is owed, the run waits on children or jobs, a question
    /// is open, or the cap is spent. The refusal is the yield call's own tool result, so the run's history
    /// stays valid.
    async fn hand_in_refusal(&self, payload: &Value) -> Option<AgentToolResult> {
        if self.waiting() {
            return None;
        }
        {
            let cycle = self.cycle();
            if !cycle.open_asks.is_empty() || cycle.sent >= self.max {
                return None;
            }
        }
        // Read last: a skipped item's check may run git.
        let owed = self.owed(payload, true).await?;
        let attempt = {
            let mut cycle = self.cycle();
            cycle.sent += 1;
            cycle.sent
        };
        let mut yielded = json!({ "status": "retry", "case": HAND_IN_CASE });
        yielded[HELD_KEY] = payload.clone();
        let text = self.text(&owed, attempt);
        Some(AgentToolResult {
            content: vec![UserContent::Text(TextContent { text })],
            details: Some(json!({ "yield": yielded })),
            is_error: true,
            terminate: false,
        })
    }

    /// The gates of a stop, in order; each returns `Stop` when it fails, and the reminder otherwise.
    async fn verdict(&self, end: &StopView<'_>) -> StopVerdict {
        // G1: only the normal stop. An error, an abort, a refusal or a tool-use stop gets no reminder.
        if end.reason != StopReason::Stop {
            return StopVerdict::Stop;
        }
        // G2: the cap, counted since the newest prompt.
        let sent = self.cycle().sent;
        // G3: the cap.
        if sent >= self.max {
            return StopVerdict::Stop;
        }
        // G4: a reply that hands control back to the user, or an ask still waiting on the user.
        let last_reply = end
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::Assistant(reply) => Some(awaiting::assistant_text(reply)),
                _ => None,
            })
            .unwrap_or_default();
        if awaiting::closing_question(&last_reply) {
            return StopVerdict::Stop;
        }
        if !open_questions_in(end.messages, &self.ask).is_empty() {
            return StopVerdict::Stop;
        }
        // G5: async work still in flight will wake the run itself.
        if self.waiting() {
            return StopVerdict::Stop;
        }
        // G6: what the job still owes, its last reply being its report. The reminder text and its card both
        // read it. Read last: a skipped item's check may run git.
        let Some(owed) = self.owed(&Value::from(last_reply), false).await else {
            return StopVerdict::Stop;
        };
        self.cycle().sent += 1;
        StopVerdict::Continue(vec![Message::Custom(CustomMessage {
            custom_type: REMINDER_TYPE.to_owned(),
            content: UserMessageContent::Text(self.text(&owed, sent + 1)),
            display: true,
            // The shape the `todo` tool writes, holding only the items the text names.
            details: Some(match &owed {
                Owed::Items { phases, .. } => json!({ "origin": "frank-harness", "phases": phases }),
                Owed::List => json!({ "origin": "frank-harness" }),
            }),
            timestamp: now_ms(),
        })])
    }
}

/// `phases` cut to the items whose status `keep` accepts; a phase with none is left out.
fn phases_with(phases: Vec<TodoPhase>, keep: impl Fn(TodoStatus) -> bool) -> Vec<TodoPhase> {
    phases
        .into_iter()
        .map(|phase| TodoPhase {
            name: phase.name,
            tasks: phase.tasks.into_iter().filter(|task| keep(task.status)).collect(),
        })
        .filter(|phase| !phase.tasks.is_empty())
        .collect()
}

/// An item as the reminder and the settle error name it: a dropped or blocked one with its state and reason.
fn named(task: &TodoItem) -> String {
    let state = match task.status {
        TodoStatus::Abandoned => "dropped",
        TodoStatus::Blocked => "blocked",
        TodoStatus::Pending | TodoStatus::InProgress | TodoStatus::Completed => return task.content.clone(),
    };
    match &task.blocker {
        Some(reason) => format!("{} ({state}: {reason})", task.content),
        None => format!("{} ({state}, no reason given)", task.content),
    }
}

/// The number of items in `phases`, and the lines that name them under their phases.
fn listing(phases: &[TodoPhase]) -> (usize, String) {
    let count = phases.iter().map(|phase| phase.tasks.len()).sum();
    let lines = phases
        .iter()
        .map(|phase| {
            let items = phase
                .tasks
                .iter()
                .map(|task| format!("  - {}", named(task)))
                .collect::<Vec<_>>()
                .join("\n");
            format!("- {}\n{items}", phase.name)
        })
        .collect::<Vec<_>>()
        .join("\n");
    (count, lines)
}

/// How many of the oldest open items a compaction or progress note names.
const COMPACTION_OPEN_LIMIT: usize = 5;

/// The note that restates the oldest open items, with the true count of all open items, or `None`
/// when none is open.
pub(crate) fn compaction_note(list: &TodoList, template: &str) -> Option<String> {
    let open = phases_with(list.phases(), is_open);
    let count: usize = open.iter().map(|phase| phase.tasks.len()).sum();
    let mut left = COMPACTION_OPEN_LIMIT;
    let oldest = open
        .into_iter()
        .map(|phase| {
            let tasks: Vec<_> = phase.tasks.into_iter().take(left).collect();
            left = left.saturating_sub(tasks.len());
            TodoPhase { name: phase.name, tasks }
        })
        .filter(|phase| !phase.tasks.is_empty())
        .collect::<Vec<_>>();
    let (_, lines) = listing(&oldest);
    (count > 0).then(|| {
        fill(
            template.trim_end(),
            &[("count", &count.to_string()), ("list", &lines)],
        )
    })
}

impl CallHooks for TodoReminder {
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
        call: &'a ToolCall,
        _parent: Option<&'a str>,
        result: &'a AgentToolResult,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, AfterVerdict> {
        Box::pin(async move {
            // A result that is an error, or that does not end the run, is no accepted hand-in.
            if call.name.as_str() != yield_tool::NAME.as_str() || result.is_error || !result.terminate {
                return AfterVerdict::Pass;
            }
            let payload = result.details.as_ref().and_then(|details| details.get("data"));
            let Some(payload) = payload else {
                return AfterVerdict::Pass;
            };
            match self.hand_in_refusal(payload).await {
                Some(refusal) => AfterVerdict::Replace(refusal),
                None => AfterVerdict::Pass,
            }
        })
    }
}

impl StopHooks for TodoReminder {
    fn turn_stopping<'a>(
        &'a self,
        end: &'a StopView<'a>,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, StopVerdict> {
        Box::pin(self.verdict(end))
    }
}
