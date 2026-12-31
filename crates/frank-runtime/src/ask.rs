//! Ask mode: one message the user typed in a registered root chat, worked on until it is done,
//! shown, or needs the user. A daemon round reuses the goal round machinery: the round prompt, the
//! typed handoff read from the reply, and the `goal.doneCheck` command before a `done` is taken.
//!
//! The typed turn itself settles the ask when it can: a reply that leaves nothing open starts no
//! round. What is left open is read from the turn's own artifacts only: the goal handoff block at
//! the end of the reply, the todo items the turn created and left open, and child agents or jobs
//! that still run when the turn ends. No second model and no word list read the reply.
//!
//! A message that asks again is matched to its live ask here too: the same words by `repeat_target`,
//! other words by `reworded_repeat`.

use std::path::Path;
use std::time::Duration;

use frank_archive::session_archive;
use frank_judge::Judge;
use frank_panel_wire::AskRowView;
use frank_session::session::ask::PlanRecord;
use frank_session::session::entries::{AskList, AskPhase, AskRecord};
use frank_settings::decision::DecisionSettings;
use frank_settings::goal::GoalSettings;

use crate::goal::{Goal, GoalHandoff, GoalPhase, HandoffError, goal_of, parse_handoff, record_checked};
use crate::plan::PLAN_OBJECTIVE;

/// Rounds in a row that change nothing before an ask is marked blocked.
pub const ASK_IDLE_ROUNDS: u32 = 3;

/// Provider failures in a row before an ask pauses until the allowance is back or the user writes.
pub const ASK_FAILED_LIMIT: u32 = 3;

/// The round bound an ask runs under: none, so only the idle cap or a `done` or a question ends it.
pub const ASK_MAX_ROUNDS: u32 = u32::MAX;

/// The id of an ask started at `now_ms`, with `seq` telling two asks started in one millisecond apart.
pub fn ask_id(now_ms: i64, seq: u32) -> String {
    format!("ask-{now_ms}-{seq}")
}

/// A new open ask for `text`, its round turns bounded by `max_turns`. Its typed turn is running: the
/// end of that turn settles it.
pub fn new_ask(text: &str, id: String, max_turns: u32, now_ms: i64) -> AskRecord {
    AskRecord {
        id,
        goal: Goal::start(text, ASK_MAX_ROUNDS, max_turns, 0)
            .with_idle_cap(ASK_IDLE_ROUNDS)
            .entry_record(None),
        phase: AskPhase::Open,
        updates: Vec::new(),
        times_asked: 1,
        failures: 0,
        unplaced: false,
        pending_turn: true,
        plan: None,
        question: None,
        question_key: None,
        note: None,
        rest_until_ms: None,
        created_ms: now_ms,
        updated_ms: now_ms,
    }
}

/// A plan starts without a typed turn. Its todo list decides when it rests.
pub fn new_plan_ask(id: String, max_turns: u32, now_ms: i64) -> AskRecord {
    let mut ask = new_ask(PLAN_OBJECTIVE, id, max_turns, now_ms);
    ask.pending_turn = false;
    ask.times_asked = 0;
    ask.plan = Some(PlanRecord::default());
    ask.phase = AskPhase::Open;
    ask
}

/// Whether two messages are the same text: case, runs of whitespace and the ends do not count.
pub fn same_text(left: &str, right: &str) -> bool {
    let norm = |text: &str| {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    norm(left) == norm(right)
}

/// The live non-plan ask a repeated message `text` asks for again. An ask whose own objective is
/// that text wins; only when none does does one of its later messages match, since a message that
/// stayed its own ask is also kept as a later message of the front ask, and repeating it must raise
/// and count that ask, not the one it was attached to. `exclude_paused` skips paused user asks when
/// the message is a stop for the plan.
pub fn repeat_target<'a>(
    asks: &'a [AskRecord],
    text: &str,
    exclude_paused: bool,
) -> Option<&'a AskRecord> {
    let eligible = |ask: &AskRecord| {
        ask.plan.is_none() && !(exclude_paused && ask.phase == AskPhase::Paused)
    };
    asks.iter()
        .find(|ask| eligible(ask) && same_text(&ask.goal.objective, text))
        .or_else(|| {
            asks.iter().find(|ask| {
                eligible(ask) && ask.updates.iter().any(|update| same_text(update, text))
            })
        })
}

/// Whether `text` is the objective of `ask` or one of its later messages.
pub fn holds_text(ask: &AskRecord, text: &str) -> bool {
    same_text(&ask.goal.objective, text) || ask.updates.iter().any(|update| same_text(update, text))
}

/// A typed message that asks for a live ask again in other words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reword {
    /// What the user typed.
    pub typed: String,
    /// When the message was sent (unix ms).
    pub typed_ms: i64,
    /// The live ask the message repeats.
    pub ask_id: String,
}

/// The live ask of `asks` that the message `entry_id` of `session_file`, already labelled in
/// `archive`, asks for again in other words. `asks` is the live list as it stood when the message was
/// saved, before its turn ended.
///
/// Only asks the archive points at are offered to the decision model: those that hold a message
/// sharing an ask row with this one. With none, no judge is opened. A message the exact-text path
/// counts is never a reword: one the archive has under the same text, or whose text an offered ask
/// already holds. A pick given less probability than `decision.repeat_raise_at` is no reword.
#[allow(clippy::too_many_arguments)]
pub fn reworded_repeat(
    archive: &Path,
    busy_timeout_ms: u64,
    decision: &DecisionSettings,
    state_limit: usize,
    open_judge: &dyn Fn() -> anyhow::Result<Box<dyn Judge>>,
    session_file: &str,
    entry_id: &str,
    asks: &[AskRecord],
) -> anyhow::Result<Option<Reword>> {
    if !decision.enabled || decision.ask_per_pass == 0 {
        return Ok(None);
    }
    let conn = session_archive::open_read_only_at(
        archive,
        u32::try_from(busy_timeout_ms).unwrap_or(u32::MAX),
    )?;
    let Some((typed, typed_ms, siblings)) =
        session_archive::repeat_siblings(&conn, session_file, entry_id)?
    else {
        return Ok(None);
    };
    if siblings.iter().any(|sibling| same_text(sibling, &typed)) {
        return Ok(None);
    }
    let short = |text: &str, chars: usize| -> String {
        let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
        collapsed.chars().take(chars).collect()
    };
    let hits: Vec<(&str, String)> = siblings
        .iter()
        .filter_map(|sibling| {
            let ask = repeat_target(asks, sibling, false)?;
            (ask.phase.is_live() && !holds_text(ask, &typed))
                .then(|| (ask.id.as_str(), short(sibling, decision.ask_text_chars)))
        })
        .collect();
    if hits.is_empty() {
        return Ok(None);
    }
    let candidates: Vec<&str> = hits.iter().map(|(_, text)| text.as_str()).collect();
    let judge = open_judge()?;
    let picked = frank_decision::tasks::repeat_scored(
        judge.as_ref(),
        &decision.repeat_instructions,
        &short(&typed, state_limit),
        &candidates,
    )?;
    Ok(picked
        .filter(|&(_, probability)| probability >= decision.repeat_raise_at)
        .map(|(index, _)| Reword {
            typed,
            typed_ms,
            ask_id: hits[index].0.to_owned(),
        }))
}

/// The later messages of the user the round prompt carries, after the ask's own text.
fn updates_text(ask: &AskRecord) -> String {
    if ask.updates.is_empty() {
        return String::new();
    }
    let mut text = String::from("Later messages from the user about this ask:");
    for update in &ask.updates {
        text.push_str("\n- ");
        text.push_str(&one_line(update));
    }
    text
}

/// The words of an ask its round line quotes.
const ROUND_LINE_WORDS: usize = 10;

/// The one line the chat shows for the round of `ask` that was just opened.
pub fn round_line(ask: &AskRecord) -> String {
    // `goal.round` counts finished rounds; the line names the one running, as its text does.
    let round = ask.goal.round + 1;
    if ask.plan.is_some() {
        return format!("Frank is going on with the finish plan (round {round})");
    }
    let mut words = ask.goal.objective.split_whitespace();
    let mut first = words.by_ref().take(ROUND_LINE_WORDS).collect::<Vec<_>>().join(" ");
    if words.next().is_some() {
        first.push('…');
    }
    format!("Frank is going on with: {first} (round {round})")
}

/// Opens the next round of `ask` and returns its prompt, filled from `template`.
pub fn start_ask_round(ask: &mut AskRecord, template: &str, now_ms: i64) -> String {
    start_round(ask, template, "", now_ms)
}

/// Opens a round with the current finish plan in the prompt.
pub fn start_plan_round(ask: &mut AskRecord, template: &str, block: &str, now_ms: i64) -> String {
    start_round(ask, template, block, now_ms)
}

fn start_round(ask: &mut AskRecord, template: &str, block: &str, now_ms: i64) -> String {
    let mut goal = goal_of(&ask.goal, 0, ASK_IDLE_ROUNDS);
    goal.begin_round(false);
    ask.goal = goal.entry_record(None);
    ask.updated_ms = now_ms;
    ask.rest_until_ms = None;
    ask.note = None;
    // Only template slots are replaced: a literal {plan} in a message stays in the message.
    let updates = updates_text(ask);
    template
        .split("{plan}")
        .map(|part| goal.round_prompt(part).replace("{updates}", &updates))
        .collect::<Vec<_>>()
        .join(block)
}

/// Where an ask stands after a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskOutcome {
    /// The ask goes on with another round.
    Open,
    /// The ask is achieved; `note` says how.
    Done { note: String },
    /// The ask needs the user's answer to `question`.
    Waiting { question: String },
    /// The ask stopped without a change; `note` says why.
    Blocked { note: String },
}

/// The outcome `goal` reaches after a round that took a handoff.
fn outcome_of(goal: &mut Goal, ask: &mut AskRecord, now_ms: i64) -> AskOutcome {
    let outcome = match goal.phase {
        GoalPhase::Active => {
            ask.phase = AskPhase::Open;
            ask.note = None;
            ask.question = None;
            ask.question_key = None;
            AskOutcome::Open
        }
        GoalPhase::Done => {
            let handoff = goal.handoff.as_ref();
            let summary = handoff.map_or("", |handoff| handoff.summary.as_str());
            let evidence = handoff
                .and_then(|handoff| handoff.evidence.as_deref())
                .unwrap_or("no evidence line");
            let note = one_line(&format!("done: {summary} ({evidence})"));
            ask.phase = AskPhase::Done;
            ask.note = Some(note.clone());
            ask.question = None;
            ask.question_key = None;
            AskOutcome::Done { note }
        }
        GoalPhase::Blocked => {
            let question = goal
                .handoff
                .as_ref()
                .and_then(|handoff| handoff.blocked.clone())
                .filter(|question| !question.trim().is_empty())
                .unwrap_or_else(|| "the model retired for input from the user".to_owned());
            ask.phase = AskPhase::Waiting;
            ask.question = Some(question.clone());
            ask.question_key = None;
            AskOutcome::Waiting { question }
        }
        _ => {
            let summary = goal
                .handoff
                .as_ref()
                .map_or("nothing changed", |handoff| handoff.summary.as_str());
            let note = one_line(&format!(
                "stuck after {ASK_IDLE_ROUNDS} turns without a change: {summary}"
            ));
            ask.phase = AskPhase::Blocked;
            ask.note = Some(note.clone());
            ask.question = None;
            ask.question_key = None;
            AskOutcome::Blocked { note }
        }
    };
    ask.goal = goal.entry_record(None);
    ask.updated_ms = now_ms;
    outcome
}

/// Takes the reply of a finished daemon round into `ask`. `worked` says the round changed something.
/// A `done` runs the done check from `cwd` under `settings`; a reply with no valid handoff counts as
/// a round that ended without one.
pub async fn finish_ask_round(
    ask: &mut AskRecord,
    reply: Option<&str>,
    worked: bool,
    settings: &GoalSettings,
    cwd: &Path,
    now_ms: i64,
) -> AskOutcome {
    let mut goal = goal_of(&ask.goal, 0, ASK_IDLE_ROUNDS);
    goal.begin_round(false);
    if worked {
        goal.note_work();
    }
    match parse_handoff(reply.unwrap_or("")) {
        Ok(handoff) => {
            let checked = record_checked(
                &mut goal,
                handoff.clone(),
                &settings.done_check,
                Duration::from_secs(settings.done_check_timeout_secs),
                cwd,
            )
            .await;
            if let Err(error) = checked {
                goal.refuse_done(handoff, format!("the done check could not run: {error}"));
            }
        }
        Err(error) => goal.record(missing_handoff(error)),
    }
    ask.failures = 0;
    outcome_of(&mut goal, ask, now_ms)
}

fn missing_handoff(error: HandoffError) -> GoalHandoff {
    GoalHandoff {
        done: false,
        summary: format!("the round ended without a valid handoff ({error})"),
        next_steps: vec![
            "End the reply with the one fenced json handoff block the round prompt asks for."
                .to_owned(),
        ],
        evidence: None,
        blocked: None,
    }
}

/// Remember the report for the next round, without letting it close the plan or undo a pause.
pub fn finish_plan_round(ask: &mut AskRecord, reply: Option<&str>, worked: bool, now_ms: i64) {
    // Count every round until the daemon sees the list or running work change.
    let mut goal = goal_of(&ask.goal, 0, ASK_IDLE_ROUNDS);
    goal.begin_round(false);
    goal.record(parse_handoff(reply.unwrap_or("")).unwrap_or_else(missing_handoff));
    goal.phase = GoalPhase::Active;
    ask.goal = goal.entry_record(None);
    if let Some(plan) = &mut ask.plan {
        plan.last_worked = worked;
        if std::mem::take(&mut plan.stalled) {
            plan.named = true;
        }
    }
    ask.failures = 0;
    if ask.phase != AskPhase::Paused {
        ask.note = None;
    }
    ask.updated_ms = now_ms;
}

/// Replaces the hand-off of the plan round whose prompt is still the newest with the valid block
/// a later turn wrote, without counting the round again: the newest valid block among the turns
/// after a plan round's prompt is that round's hand-off. No block, or no valid block, changes nothing.
pub fn replace_plan_handoff(ask: &mut AskRecord, reply: &str, now_ms: i64) {
    let Ok(handoff) = parse_handoff(reply) else {
        return;
    };
    let mut goal = goal_of(&ask.goal, 0, ASK_IDLE_ROUNDS);
    goal.handoff = Some(handoff);
    ask.goal = goal.entry_record(None);
    ask.updated_ms = now_ms;
}

/// What the turn of a typed message left behind, read from its own artifacts.
pub struct TypedTurn<'a> {
    /// The turn's last assistant text.
    pub reply: Option<&'a str>,
    /// A tool ran in the turn.
    pub worked: bool,
    /// Todo items the turn created that are still open when it ended.
    pub new_todos: Vec<String>,
    /// Child agents or background jobs of the turn still run when it ended.
    pub work_running: bool,
}

/// The last paragraph of `reply`, one line: what the user has to answer when the turn closed on a
/// question.
fn closing_text(reply: &str) -> String {
    let paragraph = reply
        .trim()
        .rsplit("\n\n")
        .next()
        .unwrap_or("")
        .trim()
        .to_owned();
    one_line(&paragraph)
}

/// Whether the reply ends by asking the user something: its last paragraph closes on a question
/// mark, with any Markdown emphasis around it (`**Should I proceed?**`) not counting. Structural,
/// not a phrase list: a sign-off like "let me know if anything else comes up." is not a question,
/// and a reply that really asks one ends with `?`. A trailing inline code span (`ready?`) is code,
/// and a question mark inside it is not the reply asking anything.
fn ends_with_question(reply: &str) -> bool {
    let last = reply
        .trim()
        .rsplit("\n\n")
        .next()
        .unwrap_or("")
        .trim();
    let stripped = last
        .trim_end_matches(|c: char| matches!(c, '*' | '_' | '~'))
        .trim_end();
    if stripped.ends_with('`') {
        return false;
    }
    stripped.ends_with('?') || stripped.ends_with("?)")
}

/// Takes the typed turn that carried this ask's message into `ask`. A reply ending in a valid goal
/// handoff settles the ask as a round does (the done check runs on a `done`). Without one, the turn
/// decides from what it left open: todo items it created and left open, or child agents and jobs
/// still running, mean the ask goes on with rounds; a closing question with items left open makes
/// the ask wait on the user with that question; a reply with no block that leaves nothing open keeps
/// the ask open for its next round, which must end with a block to close it.
pub async fn finish_typed_turn(
    ask: &mut AskRecord,
    turn: TypedTurn<'_>,
    settings: &GoalSettings,
    cwd: &Path,
    now_ms: i64,
) -> AskOutcome {
    finish_turn(ask, turn, true, settings, cwd, now_ms).await
}

/// Takes the typed turn that a running finish-plan round received as a steer into `ask`. The
/// round's handoff block belongs to the plan, so only what the reply itself leaves open decides
/// the message: a closing question waits on the user, todo items left open or work still running
/// keep the ask open, and a reply with no block that leaves nothing open keeps it open too.
pub async fn finish_steer_turn(
    ask: &mut AskRecord,
    turn: TypedTurn<'_>,
    settings: &GoalSettings,
    cwd: &Path,
    now_ms: i64,
) -> AskOutcome {
    finish_turn(ask, turn, false, settings, cwd, now_ms).await
}

async fn finish_turn(
    ask: &mut AskRecord,
    turn: TypedTurn<'_>,
    honor_handoff: bool,
    settings: &GoalSettings,
    cwd: &Path,
    now_ms: i64,
) -> AskOutcome {
    let mut goal = goal_of(&ask.goal, 0, ASK_IDLE_ROUNDS);
    goal.begin_round(false);
    if turn.worked || turn.work_running {
        goal.note_work();
    }
    let cleaned;
    let text: &str = if honor_handoff {
        turn.reply.unwrap_or("")
    } else {
        cleaned = crate::goal::reply_without_handoff(turn.reply.unwrap_or(""));
        &cleaned
    };
    let parsed = if honor_handoff {
        parse_handoff(text).ok()
    } else {
        None
    };
    match parsed {
        Some(handoff) => {
            let checked = record_checked(
                &mut goal,
                handoff.clone(),
                &settings.done_check,
                Duration::from_secs(settings.done_check_timeout_secs),
                cwd,
            )
            .await;
            if let Err(error) = checked {
                goal.refuse_done(handoff, format!("the done check could not run: {error}"));
            }
        }
        None if ends_with_question(text) => {
            // The reply handed control back with a question: the ask waits on the user's answer.
            let question = closing_text(text);
            let summary = if turn.new_todos.is_empty() {
                "the reply asks the user a question".to_owned()
            } else {
                format!(
                    "the reply left {} todo item(s) open and asked the user a question",
                    turn.new_todos.len()
                )
            };
            goal.record(GoalHandoff {
                done: false,
                summary,
                next_steps: turn.new_todos,
                evidence: None,
                blocked: (!question.is_empty()).then_some(question),
            });
        }
        None if !turn.new_todos.is_empty() => {
            let summary = format!(
                "the reply left {} todo item(s) open",
                turn.new_todos.len()
            );
            goal.record(GoalHandoff {
                done: false,
                summary,
                next_steps: turn.new_todos,
                evidence: None,
                blocked: None,
            });
        }
        None if turn.work_running => {
            goal.record(GoalHandoff {
                done: false,
                summary: "the reply started work that is still running".to_owned(),
                next_steps: vec![
                    "Check what the running work produced and continue the ask.".to_owned(),
                ],
                evidence: None,
                blocked: None,
            });
        }
        None => {
            // No hand-off block: an open ask never closes on a reply that carries none, whether it
            // answers a typed message, a completion notice or an advisory. It stays open and gets its
            // next round, which must end with a block to close it.
            goal.record(missing_handoff(HandoffError::Missing));
        }
    }
    ask.failures = 0;
    outcome_of(&mut goal, ask, now_ms)
}

/// The live asks of `list` as the panel document carries them, oldest first, labelled with `chat`:
/// the root chat they belong to. A closed ask (done or blocked) is left out. The Work tab and the
/// portal draw these rows: the count and which asks are open, so asks that rest while agents run
/// stay in sight.
pub fn ask_rows(list: &AskList, chat: Option<&str>) -> Vec<AskRowView> {
    list.asks
        .iter()
        .filter(|ask| ask.phase.is_live())
        .map(|ask| AskRowView {
            id: ask.id.clone(),
            text: one_line(&ask.goal.objective),
            phase: ask.phase.name().to_owned(),
            times_asked: ask.times_asked,
            created_ms: ask.created_ms,
            updated_ms: ask.updated_ms,
            note: ask.note.clone(),
            chat: chat.map(str::to_owned),
        })
        .collect()
}

/// Longest text `one_line` returns, in characters, ellipsis included.
const ONE_LINE_MAX_CHARS: usize = 240;

/// `text` on one line: whitespace runs, newlines included, collapse to one space and the ends are
/// trimmed. Text longer than 240 characters is cut to 239 and ends in an ellipsis.
pub fn one_line(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= ONE_LINE_MAX_CHARS {
        return collapsed;
    }
    let mut cut: String = collapsed.chars().take(ONE_LINE_MAX_CHARS - 1).collect();
    cut.push('…');
    cut
}
