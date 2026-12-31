//! The daemon-driven ask loop for registered root chats: the user's roots from `frank roots`.
//!
//! A typed message runs at once. Only work it leaves open needs another round. On each idle tick
//! and when a turn ends, the newest open user ask gets first turn. It waits for background work
//! unless the todo list has something free to do. A question waiting on the user yields to the plan.
//!
//! The plan has one ask for the whole todo list. It takes free items while other work runs, rests
//! after a round that did nothing until something changes, and names stalled work once. It ends
//! when every item is done, waiting on the user or waiting on a time its blocker names. Typing stop
//! or pause suspends plan rounds until the user says go.
//!
//! A message with the words of a live ask counts as a repeat when it is recorded. One that asks for it in
//! other words is found later, by the task that labels the message, and the idle tick applies it: the
//! earlier ask moves up to just below that message and its count goes up, nothing else.
//!
//! Each change writes only the ask it changed, as one `asks` entry (`Chat::record_ask`); the live list
//! folds the newest entry per ask and drops the closed ones.

use std::collections::HashSet;
use std::rc::Rc;

use frank_lanes::inbox::shared;
use frank_runtime::ask::{
    ASK_FAILED_LIMIT, ASK_IDLE_ROUNDS, AskOutcome, TypedTurn, ask_id, finish_ask_round,
    finish_plan_round, finish_steer_turn, finish_typed_turn, holds_text, new_ask, new_plan_ask, one_line,
    repeat_target, replace_plan_handoff, round_line, same_text, start_ask_round, start_plan_round,
};
use frank_runtime::goal::parse_handoff;
use frank_runtime::plan::{PLAN_STALL_MS, PlanState, PlanWork, round_block};
use frank_runtime::runtime::Chat;
use frank_session::session::entries::{AskPhase, AskRecord, GoalPhase, SessionOrigin};
use frank_types::inbox::{InboxKind, NewItem, Source};
use frank_types::now_ms;

use super::run::Input;
use super::{Registry, SessionEntry};

/// How long a question an ask raised stays in the inbox before it defaults. A week: the user answers
/// it when they are back, and the question stays open until then.
const QUESTION_DECIDE_BY_SECS: u64 = 7 * 24 * 3600;

/// How long an ask rests after a round that failed at the provider (no reply and no tool work), so
/// an outage neither spends its rounds nor retries on every tick.
const FAILED_ROUND_REST_MS: i64 = 60_000;

const PLAN_STOPPED: &str = "stopped: plan rounds end until the user says go";

fn next_ask_id(asks: &[AskRecord], now: i64) -> String {
    let mut seq = asks.len() as u32;
    let mut id = ask_id(now, seq);
    while asks.iter().any(|ask| ask.id == id) {
        seq += 1;
        id = ask_id(now, seq);
    }
    id
}

/// What one turn left for the asks it settles, read from the turn's own artifacts.
pub(super) struct TurnFacts {
    /// The turn's last assistant text.
    pub reply: Option<String>,
    /// A tool ran in the turn.
    pub worked: bool,
    /// A tool that can change something ran in the turn: what a plan round leaves for the next.
    pub plan_worked: bool,
    /// Todo items the turn created that are still open when it ended.
    pub new_todos: Vec<String>,
    /// Child agents or background jobs of the turn still run when it ended.
    pub work_running: bool,
    /// The user cancelled the turn.
    pub cancelled: bool,
    /// Something other than the user cancelled the turn, so it settles nothing.
    pub cut: bool,
    /// The asks the turn's own prompt belongs to. The user's stop ends these and leaves the asks of
    /// messages that landed later in the turn open.
    pub prompt_asks: Vec<String>,
    /// The turn ended at a provider error or refusal with no tool work.
    pub failed: bool,
    /// The provider refused the turn. The same history is refused again, so it is not retried on a timer.
    pub refused: bool,
    /// A short line saying why the turn failed, for the notice.
    pub failure: Option<String>,
}

/// Sends a waiting or paused ask back to `Open`: the phase, the goal round and the question, whose
/// inbox key is given back so the caller can dismiss it. The ask's text stays as it was.
fn reopen(ask: &mut AskRecord) -> Option<String> {
    if !matches!(ask.phase, AskPhase::Waiting | AskPhase::Paused) {
        return None;
    }
    ask.phase = AskPhase::Open;
    ask.question = None;
    ask.note = None;
    ask.rest_until_ms = None;
    ask.failures = 0;
    ask.goal.phase = GoalPhase::Active;
    ask.goal.idle_rounds = 0;
    ask.question_key.take()
}

impl Registry {
    /// Whether `entry` is a root `frank roots` registers: its session id is a root's session id, or its
    /// `/name` is a root's label. This mirrors `registered_root` in `frank_runtime`. A print-origin session is never one.
    pub fn is_registered_root(&self, entry: &SessionEntry) -> bool {
        let Some(chat) = entry.chat() else {
            return false;
        };
        if matches!(chat.session_header().origin, Some(SessionOrigin::Print)) {
            return false;
        }
        let name = chat.session_name();
        self.roots().specs().iter().any(|spec| {
            spec.session_id.as_deref() == Some(entry.id()) || name.as_deref() == Some(spec.label.as_str())
        })
    }

    /// Writes one ask's state as one `asks` entry, logging a failure.
    fn save_ask(&self, entry: &SessionEntry, chat: &Chat, ask: &AskRecord) {
        if let Err(error) = chat.record_ask(ask) {
            eprintln!("frank-daemon: session {} ask not recorded: {error:#}", entry.id());
        }
    }

    /// Apply the user's stop or wake to the plan even when the text repeats an earlier ask.
    /// The second return value says the text was a control for the chat's live plan: the loop
    /// filters plan asks in Open or Paused, so the flag is true only when a live finish plan exists.
    fn update_plan_pause(
        &self,
        entry: &SessionEntry,
        chat: &Chat,
        asks: &mut [AskRecord],
        text: &str,
        now: i64,
    ) -> (bool, bool) {
        let word = text.trim().trim_end_matches(['.', '!', '?']).to_lowercase();
        let stop = matches!(word.as_str(), "stop" | "pause");
        let go = word == "go";
        let mut control = false;
        for ask in asks.iter_mut().filter(|ask| {
            ask.plan.is_some() && matches!(ask.phase, AskPhase::Open | AskPhase::Paused)
        }) {
            if stop {
                ask.phase = AskPhase::Paused;
                ask.note = Some(PLAN_STOPPED.into());
                ask.rest_until_ms = None;
                if let Some(p) = ask.plan.as_mut() {
                    p.stalled = false;
                    p.spawned = false;
                    p.open_round = None;
                }
                control = true;
            } else if go && ask.phase == AskPhase::Paused {
                ask.phase = AskPhase::Open;
                ask.failures = 0;
                ask.goal.idle_rounds = 0;
                ask.rest_until_ms = None;
                ask.note = None;
                if let Some(p) = ask.plan.as_mut() {
                    p.round_mark = None;
                    p.last_worked = false;
                    p.stalled = false;
                    p.spawned = false;
                }
                control = true;
            } else if go {
                control = true;
                continue;
            } else {
                continue;
            }
            ask.updated_ms = now;
            self.save_ask(entry, chat, ask);
        }
        (stop, control)
    }

    /// After a typed message was queued on the chat while an ask round was running, let it go
    /// first: the round is cut (not a user stop, so its ask stays open) and the turn is told to
    /// answer the queued message before it ends, before any round resumes.
    pub fn defer_for_typed(&self, entry: &Rc<SessionEntry>) {
        if self.is_stopping() || !entry.turn_active() || !entry.is_ask_round() {
            return;
        }
        entry.set_continue_after_round();
        if let Some(token) = entry.cancel_token() {
            token.cancel();
        }
    }

    /// Records a typed message of the user, `text`, in the root chat `entry` once its turn carries it.
    ///
    /// A text that repeats a live ask (its objective or a later message of it) is that ask: raised to
    /// the front, counted, its failures and pauses cleared, and settled by this turn. Anything else is
    /// a new ask whose typed turn settles it; if that turn ends with nothing left, the ask folds
    /// itself into the live ask that was at the front when the message came, as a later message of
    /// that ask. A paused user ask wakes when the user writes.
    pub fn record_user_ask(&self, entry: &Rc<SessionEntry>, text: &str) {
        if !self.is_registered_root(entry) {
            return;
        }
        let Some(chat) = entry.chat() else {
            return;
        };
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let now = now_ms() as i64;
        let mut list = chat.asks();
        let (stop, control) = self.update_plan_pause(entry, &chat, &mut list.asks, text, now);
        if control {
            return;
        }
        let repeat = repeat_target(&list.asks, text, stop).map(|ask| ask.id.clone());
        if let Some(ask) = repeat.and_then(|id| list.asks.iter_mut().find(|ask| ask.id == id)) {
            ask.times_asked += 1;
            ask.created_ms = now;
            ask.updated_ms = now;
            ask.failures = 0;
            ask.rest_until_ms = None;
            ask.pending_turn = true;
            ask.goal.phase = GoalPhase::Active;
            ask.goal.idle_rounds = 0;
            let dismiss = reopen(ask).into_iter().collect::<Vec<_>>();
            self.save_ask(entry, &chat, ask);
            self.dismiss_keyed(dismiss);
            return;
        }
        // The user's message wakes a paused ask: it resumes on the next tick, after this message's turn.
        for paused in list.asks.iter_mut().filter(|ask| {
            !stop && ask.plan.is_none() && ask.phase == AskPhase::Paused
        }) {
            paused.phase = AskPhase::Open;
            paused.failures = 0;
            paused.rest_until_ms = None;
            paused.note = None;
            paused.updated_ms = now;
            self.save_ask(entry, &chat, paused);
        }
        let id = next_ask_id(&list.asks, now);
        let mut ask = new_ask(text, id, chat.goal_settings().max_turns_per_round, now);
        ask.unplaced = true;
        list.asks.push(ask.clone());
        self.save_ask(entry, &chat, &ask);
    }

    /// Records the inbox answer `answer` to the waiting ask `ask_id` of the root chat `entry`. The
    /// answer joins the ask's later messages and reopens it; `own_turn` says the answer starts a
    /// turn of its own, which settles the ask when it ends (a held answer delivered as the next
    /// turn's prompt does; an answer steered into a running turn leaves the ask open for a round).
    pub fn answer_ask(&self, entry: &Rc<SessionEntry>, ask_id: &str, answer: &str, own_turn: bool) {
        if !self.is_registered_root(entry) {
            return;
        }
        let Some(chat) = entry.chat() else {
            return;
        };
        let now = now_ms() as i64;
        let mut list = chat.asks();
        let Some(ask) = list.asks.iter_mut().find(|ask| ask.id == ask_id) else {
            return;
        };
        if !matches!(ask.phase, AskPhase::Waiting | AskPhase::Open | AskPhase::Paused) {
            return;
        }
        let answer = answer.trim();
        if !answer.is_empty() {
            ask.updates.push(answer.to_owned());
        }
        ask.created_ms = now;
        ask.updated_ms = now;
        ask.failures = 0;
        ask.rest_until_ms = None;
        ask.unplaced = false;
        ask.goal.phase = GoalPhase::Active;
        ask.goal.idle_rounds = 0;
        let dismiss = reopen(ask).into_iter().collect::<Vec<_>>();
        ask.pending_turn = own_turn;
        self.save_ask(entry, &chat, ask);
        self.dismiss_keyed(dismiss);
    }

    /// Places a typed message `text` that landed in the running ask round of `ask_id`. A correction,
    /// an addition or a repeat of a live ask is a later message of that ask. A text that repeats a
    /// live ask (its objective or a later message of it) is also counted, raised to the front, and
    /// its pauses cleared, as the idle intake does for a typed line. Any other message gets an ask of
    /// its own. During a typed ask's round that ask stays open and gets its own round, because the
    /// running round's handoff, question and work are the other ask's; during a plan round the plan's
    /// settlement settles it.
    pub async fn attach_ask_update(
        &self,
        entry: &Rc<SessionEntry>,
        ask_id: &str,
        text: &str,
    ) {
        let Some(chat) = entry.chat() else {
            return;
        };
        let now = now_ms() as i64;
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let mut list = chat.asks();
        let (_, control) = self.update_plan_pause(entry, &chat, &mut list.asks, text, now);
        if control {
            return;
        }
        let repeat = repeat_target(&list.asks, text, false).map(|ask| ask.id.clone());
        if let Some(ask) = repeat.and_then(|id| list.asks.iter_mut().find(|ask| ask.id == id)) {
            // A repeat raises the ask and counts it. A waiting ask keeps waiting for its inbox answer:
            // the repeat is not that answer, so its question stays open.
            let waiting = ask.phase == AskPhase::Waiting;
            ask.times_asked += 1;
            ask.created_ms = now;
            ask.updated_ms = now;
            ask.failures = 0;
            ask.rest_until_ms = None;
            ask.unplaced = false;
            ask.goal.phase = GoalPhase::Active;
            ask.goal.idle_rounds = 0;
            let dismiss = if waiting {
                Vec::new()
            } else {
                reopen(ask).into_iter().collect::<Vec<_>>()
            };
            self.save_ask(entry, &chat, ask);
            self.dismiss_keyed(dismiss);
            return;
        }
        let plan_round = list.asks.iter().any(|ask| ask.id == ask_id && ask.plan.is_some());
        if !plan_round
            && let Some(id) = self.related_ask(&chat, text, None).await
            && let Some(key) = self.supersede_ask(&chat, &id, "replaced by a newer message", now)
        {
            self.dismiss_keyed(vec![key]);
        }
        let id = next_ask_id(&chat.asks().asks, now);
        let mut ask = new_ask(text, id, chat.goal_settings().max_turns_per_round, now);
        // The running round already received this message. A plan round's settlement places and
        // settles it from the reply.
        ask.unplaced = plan_round;
        ask.pending_turn = plan_round;
        self.save_ask(entry, &chat, &ask);
    }

    /// Raises and counts each live ask a typed message asked for again in other words, from what the
    /// message labels found since the last tick. Only a message recorded as the user's own counts: an
    /// ask round's prompt is a user message in the archive too, but never one of the user's asks. The
    /// raise stops just below the message itself, and the ask keeps its phase, question and round state.
    fn raise_rewords(&self, entry: &SessionEntry, chat: &Chat, now: i64) {
        for reword in chat.take_rewords() {
            if !chat.has_asked(&reword.typed) {
                continue;
            }
            let mut list = chat.asks();
            // A verbatim repeat was already counted on the ask that holds these words.
            if list.asks.iter().any(|ask| {
                ask.id != reword.ask_id && ask.times_asked > 1 && holds_text(ask, &reword.typed)
            }) {
                continue;
            }
            let ceiling = list
                .asks
                .iter()
                .find(|ask| ask.plan.is_none() && same_text(&ask.goal.objective, &reword.typed))
                .map_or(reword.typed_ms, |ask| ask.created_ms);
            let Some(ask) = list.asks.iter_mut().find(|ask| {
                ask.id == reword.ask_id
                    && ask.plan.is_none()
                    && !same_text(&ask.goal.objective, &reword.typed)
            }) else {
                continue;
            };
            ask.times_asked += 1;
            ask.created_ms = ask.created_ms.max(ceiling - 1);
            ask.updated_ms = now;
            self.save_ask(entry, chat, ask);
        }
    }

    /// Clears the typed-turn wait on every pending ask of the chat. A turn that never started (the
    /// daemon refused it at admission) leaves its ask open for the next tick instead of waiting on
    /// a turn that will not run.
    pub fn release_pending_turns(&self, entry: &Rc<SessionEntry>) {
        let Some(chat) = entry.chat() else {
            return;
        };
        let mut list = chat.asks();
        for ask in list.asks.iter_mut().filter(|ask| ask.pending_turn) {
            ask.pending_turn = false;
            ask.updated_ms = now_ms() as i64;
            self.save_ask(entry, &chat, ask);
        }
    }

    /// The ids of the asks whose typed message waits for the running turn to end.
    pub(super) fn pending_turn_asks(chat: &Chat) -> Vec<String> {
        chat.asks()
            .asks
            .into_iter()
            .filter(|ask| ask.pending_turn)
            .map(|ask| ask.id)
            .collect()
    }

    /// Rolls back the plan-round latch of `ask_id` when admission refuses its turn before it runs:
    /// the round never ran, so its open round is cleared with it and the next tick starts it again.
    pub(super) fn refuse_round(&self, entry: &Rc<SessionEntry>, ask_id: &str) {
        self.rollback_round(entry, ask_id, true);
    }

    /// Rolls back the plan-round latch of `ask_id` when a typed message cuts its turn short, leaving
    /// the round open and uncounted: the rest of that turn settles it.
    fn cut_round(&self, entry: &Rc<SessionEntry>, ask_id: &str) {
        self.rollback_round(entry, ask_id, false);
    }

    fn rollback_round(&self, entry: &Rc<SessionEntry>, ask_id: &str, close: bool) {
        let Some(chat) = entry.chat() else {
            return;
        };
        let mut list = chat.asks();
        let Some(ask) = list.asks.iter_mut().find(|ask| ask.id == ask_id) else {
            return;
        };
        let Some(p) = ask.plan.as_mut() else {
            return;
        };
        p.round_mark = None;
        p.last_worked = false;
        p.stalled = false;
        p.spawned = false;
        if close {
            p.open_round = None;
        }
        self.save_ask(entry, &chat, ask);
    }

    /// The live plan ask whose round prompt was issued and not yet settled: the round a turn the
    /// handover cut was running.
    pub(super) fn open_plan_round_ask(chat: &Chat) -> Option<String> {
        chat.asks()
            .asks
            .into_iter()
            .find(|ask| {
                ask.phase == AskPhase::Open
                    && ask
                        .plan
                        .as_ref()
                        .and_then(|p| p.open_round)
                        .is_some_and(|round| round > ask.goal.round)
            })
            .map(|ask| ask.id)
    }

    /// The live asks of every loaded registered root chat, oldest first, each labelled with its
    /// root's label (or the chat's own name). The panel document's `asks` section reads this, so an
    /// ask of one root chat stays in sight while another chat is the one in use.
    pub fn live_root_asks(&self) -> Vec<frank_panel_wire::AskRowView> {
        let roots_guard = self.roots();
        let specs = roots_guard.specs();
        let mut rows = Vec::new();
        for entry in self.sessions.borrow().values() {
            if !entry.loaded() || !self.is_registered_root(entry) {
                continue;
            }
            let Some(chat) = entry.chat() else {
                continue;
            };
            let name = chat.session_name();
            let label = specs
                .iter()
                .find(|spec| {
                    spec.session_id.as_deref() == Some(entry.id())
                        || name.as_deref() == Some(spec.label.as_str())
                })
                .map(|spec| spec.label.clone())
                .or(name)
                .or_else(|| entry.descriptor().title.clone())
                .unwrap_or_else(|| entry.id().to_owned());
            rows.extend(frank_runtime::ask::ask_rows(&chat.asks(), Some(&label)));
        }
        rows.sort_by_key(|row| row.created_ms);
        rows
    }

    /// Whether a loaded registered root has an ask paused on a recorded allowance reset: the idle
    /// tick resumes it when the allowance is back, so the daemon must not idle-exit while it waits.
    pub fn asks_awaiting_resume(&self) -> bool {
        self.sessions.borrow().values().any(|entry| {
            entry.loaded()
                && self.is_registered_root(entry)
                && entry.chat().is_some_and(|chat| {
                    chat.asks()
                        .asks
                        .iter()
                        .any(|ask| ask.phase == AskPhase::Paused && ask.rest_until_ms.is_some())
                })
        })
    }

    /// Saves the first observation of an auto-promoted item and the work already beside it.
    /// Those jobs must not claim the item as newly arrived work on the first idle tick.
    pub(super) fn remember_first_promotion(&self, entry: &SessionEntry, chat: &Chat, item: String) {
        let mut work_keys: Vec<_> = chat.running_plan_work().into_iter().map(|w| w.key).collect();
        if work_keys.is_empty() {
            return;
        }
        let list = chat.asks();
        if list.asks.iter().any(|ask| ask.plan.is_some()) {
            return;
        }
        work_keys.sort();
        let now = now_ms() as i64;
        let id = next_ask_id(&list.asks, now);
        let mut ask = new_plan_ask(id, chat.goal_settings().max_turns_per_round, now);
        let Some(p) = ask.plan.as_mut() else {
            eprintln!("frank-daemon: session {} first promotion not recorded: ask {} has no plan", entry.id(), ask.id);
            return;
        };
        p.in_progress = Some(item);
        p.work_keys = work_keys;
        self.save_ask(entry, chat, &ask);
    }

    /// Whether a loaded registered root has an open or waiting ask, or a plan needing a tick.
    /// The idle tick reads this to keep its short period and not idle-exit.
    pub fn asks_due(&self) -> bool {
        self.sessions.borrow().values().any(|entry| {
            entry.loaded()
                && self.is_registered_root(entry)
                && entry.chat().is_some_and(|chat| {
                    let list = chat.asks();
                    if list.asks.iter().any(|ask| {
                        matches!(ask.phase, AskPhase::Open | AskPhase::Waiting)
                    }) {
                        return true;
                    }
                    // A plan that cannot be read still needs its tick, and `tick_asks` logs why.
                    let Ok(plan) = PlanState::of(&chat.todo_phases()) else {
                        return true;
                    };
                    plan.has_items()
                        && !plan.exit_met()
                        && !list.asks.iter().any(|ask| {
                            ask.plan.is_some() && ask.phase == AskPhase::Paused
                        })
                })
        })
    }

    /// The accounts whose allowance the chat's ask model spends.
    fn ask_accounts(&self, chat: &Chat) -> Vec<String> {
        let (model, provider) = chat.ask_model();
        crate::lanes::runtime::spend::model_accounts(
            &model,
            provider.as_deref(),
            self.lanes.generation(),
        )
    }

    /// When the chat's ask model has allowance again, `None` when an account of it has allowance now.
    fn ask_allowance_rest(&self, chat: &Chat, now: i64) -> Option<i64> {
        let accounts = self.ask_accounts(chat);
        self.lanes.allowance_rest_until_ms(&accounts, now)
    }

    /// On each idle tick and turn end, start at most one round per root, user ask before plan.
    pub fn tick_asks(self: &Rc<Self>) {
        if self.is_stopping() || frank_rpc::daemon::paused(&self.daemon_dir) {
            return;
        }
        // Held texts whose compaction ended while admission was full go out as the next turn on
        // the next tick that can admit one, so an accepted hold is never lost in memory.
        if self.admission().would_refuse().is_none() {
            let held: Vec<Rc<SessionEntry>> = self
                .sessions
                .borrow()
                .values()
                .filter(|entry| {
                    entry.loaded()
                        && !entry.running()
                        && !entry.queued()
                        && !entry.compacting()
                        && entry.chat().is_some()
                        && !entry.held_steers_empty()
                })
                .cloned()
                .collect();
            for entry in held {
                crate::steer::deliver_held(self, &entry);
            }
        }
        let now = now_ms() as i64;
        let loaded: Vec<Rc<SessionEntry>> = self
            .sessions
            .borrow()
            .values()
            .filter(|entry| entry.loaded() && !entry.running() && !entry.queued())
            .cloned()
            .collect();
        for entry in loaded {
            if !self.is_registered_root(&entry) {
                continue;
            }
            let Some(chat) = entry.chat() else {
                continue;
            };
            self.raise_rewords(&entry, &chat, now);
            let phases = chat.todo_phases();
            let mut plan = match PlanState::of(&phases) {
                Ok(plan) => plan,
                Err(error) => {
                    eprintln!("frank-daemon: session {} plan not read: {error:#}", entry.id());
                    continue;
                }
            };
            let work = chat.running_plan_work();
            plan.hold_timed(now, &work);
            let running_work = work.len();
            let mut list = chat.asks();
            let allowance_rest = self.ask_allowance_rest(&chat, now);
            let live = list.asks.iter().position(|ask| {
                ask.plan.is_some() && matches!(ask.phase, AskPhase::Open | AskPhase::Paused)
            });
            // Observe the plan before deciding which ask can run. A typed ask held for live
            // work must yield to the plan, including when a claim expires or the work stalls.
            let active = (!plan.exit_met()).then(|| {
                let index = live.unwrap_or_else(|| {
                    let id = next_ask_id(&list.asks, now);
                    let turns = chat.goal_settings().max_turns_per_round;
                    list.asks.push(new_plan_ask(id, turns, now));
                    list.asks.len() - 1
                });
                let ask = &mut list.asks[index];
                if !(ask.phase == AskPhase::Paused && ask.note.as_deref() == Some(PLAN_STOPPED))
                    && refresh_plan(ask, &plan, &work, now)
                {
                    self.save_ask(&entry, &chat, ask);
                }
                index
            });
            // After the claims: they follow the list's own in-progress mark.
            plan.hold_named(&work);
            let plan_claimed = active.and_then(|index| {
                list.asks[index].plan.as_ref().and_then(|p| p.claimed.clone())
            });
            // A typed ask waits for every child or job the chat started: only a plan round may start
            // for a free plan item while other work runs.
            let held_for_work = chat.goal_work_running() > 0;
            let user = list.asks.iter_mut().filter(|ask| {
                !held_for_work && ask.plan.is_none() && !ask.pending_turn && match ask.phase {
                    AskPhase::Open => true,
                    AskPhase::Paused => ask.rest_until_ms.is_some_and(|until| until <= now) && allowance_rest.is_none(),
                    _ => false,
                }
            }).max_by_key(|ask| ask.created_ms);
            let Some(ask) = user else {
                let Some(index) = active else {
                    if let Some(index) = live {
                        let ask = &mut list.asks[index];
                        if ask.phase == AskPhase::Paused && ask.note.as_deref() == Some(PLAN_STOPPED) {
                            // The user's explicit stop stays in force when the list empties; a new
                            // free item waits for `go` instead of starting a fresh plan.
                            continue;
                        }
                        let note = "plan: every item is done or waits on the user";
                        ask.phase = AskPhase::Done;
                        ask.note = Some(note.into());
                        ask.question = None;
                        ask.question_key = None;
                        ask.updated_ms = now;
                        self.save_ask(&entry, &chat, ask);
                        if let Err(error) = chat.append_notice("ask", note) {
                            eprintln!("frank-daemon: session {} ask notice not recorded: {error:#}", entry.id());
                        }
                    }
                    continue;
                };
                let ask = &mut list.asks[index];
                if ask.phase == AskPhase::Paused {
                    if ask.note.as_deref() == Some(PLAN_STOPPED) {
                        continue;
                    }
                    if ask.rest_until_ms.is_none()
                        || ask.rest_until_ms.is_some_and(|until| until > now)
                        || allowance_rest.is_some()
                    {
                        continue;
                    }
                } else {
                    if ask.rest_until_ms.is_some_and(|until| until > now) {
                        continue;
                    }
                    if allowance_rest.is_some_and(|until| until > now) {
                        continue;
                    }
                }
                if ask.phase == AskPhase::Paused {
                    ask.phase = AskPhase::Open;
                    ask.failures = 0;
                    ask.goal.idle_rounds = 0;
                    ask.note = None;
                    ask.rest_until_ms = None;
                }
                let Some(p) = ask.plan.as_ref() else {
                    eprintln!("frank-daemon: session {} plan round not decided: ask {} has no plan", entry.id(), ask.id);
                    continue;
                };
                let unchanged = p.round_mark.as_deref() == Some(p.mark.as_str())
                    && (!p.last_worked || ask.goal.idle_rounds >= ASK_IDLE_ROUNDS);
                let stale = now - p.since_ms >= PLAN_STALL_MS && !p.named;
                let has_stuck = !work.is_empty()
                    || !plan.running.is_empty()
                    || !plan.held.is_empty()
                    || !plan.blocked_other.is_empty();
                let starts = plan.starts_round(running_work, &plan_claimed);
                let wait = chat.plan_wait();
                let waits = wait.as_ref().is_some_and(|wait| wait.until_ms > now && wait.mark == p.mark);
                // A named time that has come starts a round even when no row is free: the row to
                // check on may be the one its own job holds. A row waiting on a time wakes the plan
                // itself when that time comes, so the timer a reply named does not start a round
                // before it.
                let woke = wait.is_some_and(|wait| wait.until_ms <= now) && plan.timed.is_empty();
                let should_work = woke || (starts && !waits && !unchanged);
                let should_stall = stale && has_stuck;
                if !should_work && !should_stall {
                    let note = if waits {
                        "resting: waiting for running work, a message or the time the last round named"
                    } else if !plan.timed.is_empty() {
                        "resting: waiting for the time a row names"
                    } else if unchanged && p.last_worked {
                        "resting: nothing changed in 3 rounds; waiting for a change"
                    } else if unchanged {
                        "resting: nothing changed since the last round"
                    } else if p.named && has_stuck {
                        "resting: the stalled work was named; waiting for a change"
                    } else {
                        "resting: every open item is running or waits on the user"
                    };
                    if ask.note.as_deref() != Some(note) {
                        ask.note = Some(note.into());
                        ask.updated_ms = now;
                        self.save_ask(&entry, &chat, ask);
                    }
                    continue;
                }
                if self.admission().would_refuse().is_some() {
                    continue;
                }
                let template = match chat.ask_prompt() {
                    Ok(template) => template,
                    Err(error) => {
                        eprintln!("frank-daemon: session {} ask prompt not read: {error:#}", entry.id());
                        continue;
                    }
                };
                let shown = chat.plan_shown();
                let block = round_block(&plan, &work, should_stall, &plan_claimed, shown.as_ref());
                let text = start_plan_round(ask, &template, &block.text, now);
                let line = round_line(ask);
                let open_round = ask.goal.round + 1;
                let Some(p) = ask.plan.as_mut() else {
                    eprintln!("frank-daemon: session {} plan round not started: ask {} has no plan", entry.id(), ask.id);
                    continue;
                };
                p.stalled = should_stall;
                p.round_mark = Some(p.mark.clone());
                p.last_worked = false;
                p.open_round = Some(open_round);
                ask.phase = AskPhase::Open;
                let ask_id = ask.id.clone();
                self.save_ask(&entry, &chat, ask);
                chat.end_plan_wait();
                self.start(&entry, Input::Ask { ask_id, line, text, plan: Some(block) });
                continue;
            };
            // A round that failed at the provider rests before the next try. A paused ask starts
            // again only when the allowance that paused it is back (an allowance rest was recorded
            // and no window holds the model now) or when the user writes; it has no timed retry.
            if ask.phase == AskPhase::Open
                && (ask.rest_until_ms.is_some_and(|until| until > now)
                    || allowance_rest.is_some_and(|until| until > now))
            {
                continue;
            }
            // A paused ask whose account is back starts again with a fresh count.
            if ask.phase == AskPhase::Paused {
                ask.phase = AskPhase::Open;
                ask.failures = 0;
                ask.goal.idle_rounds = 0;
                ask.note = None;
                ask.rest_until_ms = None;
            }
            let template = match chat.ask_prompt() {
                Ok(template) => template,
                Err(error) => {
                    eprintln!("frank-daemon: session {} ask prompt not read: {error:#}", entry.id());
                    continue;
                }
            };
            let text = start_ask_round(ask, &template, now);
            let line = round_line(ask);
            let ask_id = ask.id.clone();
            self.save_ask(&entry, &chat, ask);
            self.start(&entry, Input::Ask { ask_id, line, text, plan: None });
        }
    }

    /// Settles the daemon round of `ask_id` that the turn on `entry` just ran, from `facts`. A
    /// cancelled round or a failed one has its own end; otherwise the round's handoff decides:
    /// `done` with evidence (and the done check passing) ends the ask, `blocked` makes it wait on the
    /// user with the question in the inbox, and anything else leaves it open for the next round, up
    /// to three rounds in a row that change nothing.
    pub(super) async fn settle_round(
        &self,
        entry: &Rc<SessionEntry>,
        ask_id: &str,
        facts: &TurnFacts,
    ) {
        // A typed message cuts a plan round after its reply is complete. A cut plan reply that already
        // ends with a valid block finished the round, so it is recorded below like an uncut one.
        let cut_plan_done = facts.cut
            && parse_handoff(facts.reply.as_deref().unwrap_or("")).is_ok()
            && entry.chat().is_some_and(|chat| {
                chat.asks()
                    .asks
                    .iter()
                    .any(|ask| ask.id == ask_id && ask.plan.is_some())
            });
        if facts.cut && !cut_plan_done {
            // The round was cut for a typed message before it wrote a valid block: its ask stays
            // open and the rest of the turn settles the round, which the window keeps open.
            self.cut_round(entry, ask_id);
            self.settle_typed_turns(entry, facts, true).await;
            return;
        }
        let Some(chat) = entry.chat() else {
            return;
        };
        let session_id = entry.id().to_owned();
        let cwd = entry.descriptor().cwd.clone();
        let now = now_ms() as i64;
        let list = chat.asks();
        let Some(index) = list.asks.iter().position(|ask| ask.id == ask_id) else {
            return;
        };
        let mut ask = list.asks[index].clone();
        let was_plan = ask.plan.is_some();
        let mut dismiss = Vec::new();
        let mut notice = None;
        ask.pending_turn = false;
        if ask.plan.is_some() {
            if facts.cancelled {
                ask.phase = AskPhase::Paused;
                ask.note = Some(PLAN_STOPPED.into());
                ask.rest_until_ms = None;
                ask.goal.phase = GoalPhase::Stopped;
                if let Some(p) = ask.plan.as_mut() {
                    p.stalled = false;
                    p.spawned = false;
                    p.open_round = None;
                }
                notice = ask.note.clone();
            } else if facts.failed {
                if ask.phase == AskPhase::Paused && ask.note.as_deref() == Some(PLAN_STOPPED) {
                    ask.rest_until_ms = None;
                } else {
                    notice = self.record_failure(&chat, &mut ask, facts, now);
                }
                if let Some(p) = ask.plan.as_mut() {
                    p.round_mark = None;
                    p.stalled = false;
                    p.spawned = false;
                    p.open_round = None;
                }
                ask.goal.idle_rounds = 0;
            } else {
                finish_plan_round(&mut ask, facts.reply.as_deref(), facts.plan_worked, now);
                if ask.phase != AskPhase::Paused {
                    ask.phase = AskPhase::Open;
                }
                if let Some(p) = ask.plan.as_mut() {
                    p.spawned = facts.work_running;
                }
                chat.set_plan_wait(facts.reply.as_deref(), now);
            }
            ask.question = None;
            dismiss.extend(ask.question_key.take());
        } else if facts.cancelled {
            let (key, text) = stop_ask(&mut ask);
            dismiss.extend(key);
            notice = Some(text);
        } else if facts.failed {
            notice = self.record_failure(&chat, &mut ask, facts, now);
        } else {
            ask.rest_until_ms = None;
            ask.unplaced = false;
            let settings = chat.goal_settings();
            match finish_ask_round(&mut ask, facts.reply.as_deref(), facts.worked, &settings, &cwd, now).await {
                AskOutcome::Open => {
                    ask.question = None;
                    ask.question_key = None;
                }
                AskOutcome::Waiting { question } => {
                    let outcome = self
                        .post_question(&session_id, &cwd, &mut ask, &question)
                        .await;
                    notice = outcome.or(Some(format!("waiting on you: {}", one_line(&question))));
                }
                AskOutcome::Done { note } | AskOutcome::Blocked { note } => notice = Some(note),
            }
        }
        ask.updated_ms = now;
        self.save_ask(entry, &chat, &ask);
        if let Some(text) = notice
            && let Err(error) = chat.append_notice("ask", &text)
        {
            eprintln!("frank-daemon: session {session_id} ask notice not recorded: {error:#}");
        }
        self.dismiss_keyed(dismiss);
        if was_plan {
            // A typed steer the plan round already received: its reply settles that message's own ask.
            self.settle_typed_turns(entry, facts, true).await;
        }
    }

    /// Settles the plan round whose prompt a turn on `entry` followed, when the turn was not the
    /// round's own `Ask` turn: a typed message turn, a notice turn, or the typed continuation of a
    /// round cut for a typed message. The newest valid block among the turns after a plan round's
    /// prompt is that round's hand-off: a round already counted has its hand-off replaced without
    /// being counted again, and a round a cut left uncounted is counted once here, without a valid
    /// block ending as one that ended without a valid hand-off.
    pub(super) fn settle_plan_followup(&self, entry: &Rc<SessionEntry>, facts: &TurnFacts) {
        if !self.is_registered_root(entry) || facts.cancelled || facts.failed {
            return;
        }
        let Some(chat) = entry.chat() else {
            return;
        };
        let now = now_ms() as i64;
        let list = chat.asks();
        let Some(index) = list.asks.iter().position(|ask| {
            ask.phase == AskPhase::Open
                && ask.plan.as_ref().and_then(|p| p.open_round).is_some()
        }) else {
            return;
        };
        let mut ask = list.asks[index].clone();
        let Some(open) = ask.plan.as_ref().and_then(|p| p.open_round) else {
            return;
        };
        if ask.goal.round >= open {
            let Some(reply) = facts.reply.as_deref() else {
                return;
            };
            if parse_handoff(reply).is_err() {
                return;
            }
            replace_plan_handoff(&mut ask, reply, now);
        } else {
            finish_plan_round(&mut ask, facts.reply.as_deref(), facts.plan_worked, now);
            ask.phase = AskPhase::Open;
        }
        chat.set_plan_wait(facts.reply.as_deref(), now);
        self.save_ask(entry, &chat, &ask);
    }

    /// Settles every ask whose typed message waits for the turn on `entry` that just ended, from
    /// `facts`. The turn's artifacts decide whether anything is left open.
    /// A new message that corrects, adds to or repeats a live ask joins that ask; any other one is its
    /// own ask, which leaves the live list when nothing is left open.
    pub(super) async fn settle_typed_turns(
        &self,
        entry: &Rc<SessionEntry>,
        facts: &TurnFacts,
        steer_of_plan: bool,
    ) {
        if !self.is_registered_root(entry) {
            return;
        }
        let Some(chat) = entry.chat() else {
            return;
        };
        let now = now_ms() as i64;
        let list = chat.asks();
        let pending: Vec<AskRecord> = list
            .asks
            .iter()
            .filter(|ask| ask.pending_turn)
            .cloned()
            .collect();
        if pending.is_empty() {
            return;
        }
        let session_id = entry.id().to_owned();
        let cwd = entry.descriptor().cwd.clone();
        // Asks this settlement closed as superseded: their snapshots taken above are stale and
        // must not be saved back over the close.
        let mut superseded: Vec<String> = Vec::new();
        for original in pending {
            if superseded.contains(&original.id) {
                continue;
            }
            let mut ask = original.clone();
            ask.pending_turn = false;
            let unplaced = std::mem::take(&mut ask.unplaced);
            let mut dismiss = Vec::new();
            let mut notice = None;
            if facts.cancelled && facts.prompt_asks.contains(&ask.id) {
                let (key, text) = stop_ask(&mut ask);
                dismiss.extend(key);
                notice = Some(text);
            } else if facts.cancelled || facts.cut {
                // The turn never finished with this message: its ask stays open for a round.
                ask.updated_ms = now;
            } else if facts.failed {
                notice = self.record_failure(&chat, &mut ask, facts, now);
            } else {
                ask.rest_until_ms = None;
                let reply = facts.reply.as_deref();
                let turn = TypedTurn {
                    reply,
                    worked: facts.worked,
                    new_todos: facts.new_todos.clone(),
                    work_running: facts.work_running,
                };
                let settings = chat.goal_settings();
                let outcome = if steer_of_plan {
                    finish_steer_turn(&mut ask, turn, &settings, &cwd, now).await
                } else {
                    finish_typed_turn(&mut ask, turn, &settings, &cwd, now).await
                };
                ask.updated_ms = now;
                let left = !matches!(outcome, AskOutcome::Done { .. });
                if unplaced
                    && let Some(id) =
                        self.related_ask(&chat, &ask.goal.objective, Some(&ask.id)).await
                {
                    let note = if left {
                        "replaced by a newer message"
                    } else {
                        "answered by a newer message"
                    };
                    if let Some(key) = self.supersede_ask(&chat, &id, note, now) {
                        dismiss.push(key);
                    }
                    superseded.push(id);
                }
                match outcome {
                    AskOutcome::Open | AskOutcome::Done { .. } => {}
                    AskOutcome::Waiting { question } => {
                        notice = self
                            .post_question(&session_id, &cwd, &mut ask, &question)
                            .await
                            .or(Some(format!("waiting on you: {}", one_line(&question))));
                    }
                    AskOutcome::Blocked { note } => {
                        notice = Some(note);
                        let key = ask.question_key.take();
                        dismiss.extend(key);
                    }
                }
            }
            self.save_ask(entry, &chat, &ask);
            if let Some(text) = notice
                && let Err(error) = chat.append_notice("ask", &text)
            {
                eprintln!("frank-daemon: session {session_id} ask notice not recorded: {error:#}");
            }
            self.dismiss_keyed(dismiss);
        }
    }

    /// The open or paused typed ask, other than `own`, that the message `text` corrects, adds to or
    /// repeats. `None` when it is about none of them, and when the relation is unknown because the
    /// decision model is off or did not answer.
    async fn related_ask(&self, chat: &Chat, text: &str, own: Option<&str>) -> Option<String> {
        let (ids, asks): (Vec<String>, Vec<String>) = chat
            .asks()
            .asks
            .iter()
            .filter(|ask| {
                ask.plan.is_none()
                    && !ask.unplaced
                    && matches!(ask.phase, AskPhase::Open | AskPhase::Paused)
                    && own != Some(ask.id.as_str())
            })
            .map(|ask| {
                let mut said = one_line(&ask.goal.objective);
                for update in &ask.updates {
                    said.push_str("; later: ");
                    said.push_str(&one_line(update));
                }
                (ask.id.clone(), said)
            })
            .unzip();
        match chat.related_ask(text.to_owned(), asks).await {
            Ok(index) => index.and_then(|index| ids.into_iter().nth(index)),
            Err(error) => {
                eprintln!("frank-daemon: ask relation unknown: {error:#}");
                None
            }
        }
    }

    /// Closes the open or paused typed ask `id` that a later message answered or replaced, so its
    /// old text is never started again. Returns its inbox question key to dismiss.
    fn supersede_ask(&self, chat: &Chat, id: &str, note: &str, now: i64) -> Option<String> {
        let mut list = chat.asks();
        let ask = list.asks.iter_mut().find(|ask| {
            ask.id == id
                && ask.plan.is_none()
                && matches!(ask.phase, AskPhase::Open | AskPhase::Paused)
        })?;
        ask.phase = AskPhase::Done;
        ask.goal.phase = GoalPhase::Done;
        ask.note = Some(note.to_owned());
        ask.question = None;
        ask.pending_turn = false;
        ask.unplaced = false;
        ask.rest_until_ms = None;
        ask.updated_ms = now;
        let key = ask.question_key.take();
        if let Err(error) = chat.record_ask(ask) {
            eprintln!("frank-daemon: superseded ask not recorded: {error:#}");
        }
        key
    }

    /// Ends an ask the user stopped: blocked with one line, its open question dismissed.
    fn record_failure(
        &self,
        chat: &Chat,
        ask: &mut AskRecord,
        facts: &TurnFacts,
        now: i64,
    ) -> Option<String> {
        ask.failures += 1;
        ask.pending_turn = false;
        let reason = facts
            .failure
            .as_deref()
            .map(one_line)
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| "the provider refused the turn".to_owned());
        if facts.refused {
            // A refusal is not an outage: the same history is refused again on a timer. The ask waits for the user to write.
            ask.phase = AskPhase::Paused;
            ask.rest_until_ms = None;
            let note = format!("paused: the provider refused the turn: {reason}. It starts again when the user writes.");
            ask.note = Some(note.clone());
            return Some(format!("ask {note}"));
        }
        if ask.failures < ASK_FAILED_LIMIT {
            ask.rest_until_ms = Some(now + FAILED_ROUND_REST_MS);
            return None;
        }
        ask.phase = AskPhase::Paused;
        // Rests until the allowance that paused it is back (the reset time `frank usage` knows),
        // or the user writes. With no window holding the model there is no recovery time to rest
        // to, so only the user writing wakes it.
        ask.rest_until_ms = self.ask_allowance_rest(chat, now).filter(|until| *until > now);
        let note = format!(
            "paused after {} failed rounds in a row: {reason}. It starts again when the allowance is back or the user writes.",
            ask.failures
        );
        ask.note = Some(note.clone());
        Some(format!("ask {note}"))
    }

    /// Posts the question a waiting ask raised to the inbox, under its own folded call
    /// `{ask_id}.{round}`, and records the item's key on the ask. Returns the notice to show when
    /// the post itself failed, so the user still hears the question.
    async fn post_question(
        &self,
        session_id: &str,
        cwd: &std::path::Path,
        ask: &mut AskRecord,
        question: &str,
    ) -> Option<String> {
        // Each question is its own folded call (`{ask_id}.{round}`), so an earlier question of the
        // same ask, answered or dismissed, is never read as a sibling of this one.
        let call_id = format!("{}.{}", ask.id, ask.goal.round);
        let key = format!("ask:{session_id}:{call_id}");
        let new = NewItem {
            key: Some(key.clone()),
            kind: InboxKind::Question,
            from: Source::Session(session_id.to_owned()),
            project: cwd.display().to_string(),
            title: one_line(question),
            body: format!("Ask: {}", ask.goal.objective),
            options: Vec::new(),
            default_option: None,
            question_id: Some(call_id),
            multi: false,
            urgent: false,
            decide_by_secs: Some(QUESTION_DECIDE_BY_SECS),
            attachments: Vec::new(),
        };
        let posted = tokio::task::spawn_blocking(move || shared().post(new, now_ms())).await;
        match posted {
            Ok(Ok(_)) => {
                ask.question_key = Some(key);
                None
            }
            Ok(Err(why)) => {
                eprintln!("frank-daemon: session {session_id} ask question not posted: {why}");
                Some(format!("waiting on you: {} (the inbox did not take it: {why})", one_line(question)))
            }
            Err(error) => {
                eprintln!(
                    "frank-daemon: session {session_id} ask question not posted: inbox task did not finish: {error}"
                );
                Some(format!("waiting on you: {}", one_line(question)))
            }
        }
    }

    /// Dismisses the open inbox items keyed by one of `keys`, on a blocking thread, as its own task.
    fn dismiss_keyed(&self, keys: Vec<String>) {
        if keys.is_empty() {
            return;
        }
        let task = crate::slow_step::spawn_named("ask_dismiss", async move {
            let now = now_ms();
            let dismissed = tokio::task::spawn_blocking(move || {
                let service = shared();
                for item in service.list(false) {
                    if item.key.as_ref().is_some_and(|key| keys.contains(key))
                        && let Err(why) = service.dismiss(&item.id, now)
                    {
                        eprintln!("frank-daemon: inbox: ask question {} not dismissed: {why}", item.id);
                    }
                }
            })
            .await;
            if let Err(error) = dismissed {
                eprintln!("frank-daemon: inbox: ask questions not dismissed: {error}");
            }
        });
        self.track(task);
    }
}

/// Ends an ask the user stopped: blocked with one line, its open question key given back so the
/// caller can dismiss it. Returns the keys and the notice.
fn stop_ask(ask: &mut AskRecord) -> (Vec<String>, String) {
    ask.phase = AskPhase::Blocked;
    ask.note = Some(one_line("stopped"));
    ask.question = None;
    ask.pending_turn = false;
    ask.unplaced = false;
    ask.rest_until_ms = None;
    ask.goal.phase = GoalPhase::Stopped;
    let keys = ask.question_key.take().into_iter().collect();
    (keys, format!("stopped: {}", one_line(&ask.goal.objective)))
}

/// Updates claims and the standstill clock from the live list and work, without starting a round.
fn refresh_plan(ask: &mut AskRecord, plan: &PlanState, work: &[PlanWork], now: i64) -> bool {
    let Some(p) = ask.plan.as_mut() else {
        eprintln!("frank-daemon: plan not refreshed: ask {} has no plan", ask.id);
        return false;
    };
    let mark = plan.mark_with(work);
    let changed = p.mark != mark || p.since_ms == 0;
    if changed {
        p.mark = mark;
        p.since_ms = now;
        p.named = false;
        ask.goal.idle_rounds = 0;
    }
    let mut work_keys: Vec<_> = work.iter().map(|w| w.key.clone()).collect();
    work_keys.sort();
    let new_keys: Vec<_> = work_keys.iter().filter(|k| !p.work_keys.contains(k)).cloned().collect();
    let keys_changed = p.work_keys != work_keys;
    p.work_keys = work_keys;
    let seen = plan.running.first();
    // Only the work that claimed the item can keep it held. New work for the same item
    // may claim it below even when the previous owner exited.
    let released = p.claimed.as_ref().is_some_and(|item| {
        !plan.running.contains(item) || !p.claimed_by.iter().any(|k| p.work_keys.contains(k))
    });
    if released {
        p.claimed = None;
        p.claimed_by.clear();
    }
    let claimed = p.claimed.is_none() && !new_keys.is_empty() && seen.is_some()
        && (p.in_progress.as_ref() == seen || p.in_progress.is_none() || p.spawned);
    if claimed {
        // New work claims the previous in-progress item, or the item a plan round started.
        p.claimed = seen.cloned();
        // Work the row names owns it alone: unrelated work started beside it must not keep the
        // claim once that owner exits.
        let named: Vec<String> = work
            .iter()
            .filter(|w| new_keys.contains(&w.key) && seen.is_some_and(|item| w.named_in(item)))
            .map(|w| w.key.clone())
            .collect();
        p.claimed_by = if named.is_empty() { new_keys } else { named };
    }
    let seen_changed = p.in_progress.as_ref() != seen;
    if seen_changed {
        p.in_progress = seen.cloned();
    }
    let spawned_was = std::mem::take(&mut p.spawned);
    let dirty = changed || keys_changed || claimed || released || seen_changed || spawned_was;
    if dirty {
        ask.updated_ms = now;
    }
    dirty
}

/// The set of todo items open before a turn, for the turn's end to tell the items it created.
pub(super) fn todo_set(items: Vec<String>) -> HashSet<String> {
    items.into_iter().collect()
}
