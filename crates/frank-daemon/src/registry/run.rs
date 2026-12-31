//! One admitted turn: wait for a slot, tell every attached client it started, forward the run's
//! events, and tell them how it ended.
//!
//! A turn belongs to the session, not to the connection that asked for it, so its events go to
//! every client attached to that session and its end is reported even when the asking client is
//! gone. The chat is cloned out of the entry before the run, so the entry's own borrow is never
//! held across an await.
//!
//! Source: old Frank `crates/frank_daemon/src/registry/run.rs` at b134a9536 for the admit, start,
//! broadcast and settle order. Reshaped: the run body calls the chat's send methods on one
//! `Chat` rather than a `frank_agent` loop, and the descriptor update writes the chat's own id,
//! file, model and title instead of a run engine's facts.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use frank_agent::agent::RequestHold;
use frank_rpc::protocol::ServerMsg;
use frank_runtime::goal::{parse_handoff, round_reply_text};
use frank_runtime::plan::RoundBlock;
use frank_runtime::runtime::Chat;
use frank_runtime::templates::judged_command_name;
use frank_tool_api::todo::{TodoPhase, TodoStatus, phases_in};
use frank_types::{AgentEvent, Message, StopReason, ToolCall, UserContent, UserMessageContent, now_ms};
use tokio_util::sync::CancellationToken;

use super::{Registry, SessionEntry};

/// What one admitted turn runs: a prompt the user sent, or the notices of background jobs that
/// settled while the session sat idle with a client attached.
pub(super) enum Input {
    /// A prompt a client sent, with the id it minted for the submission. The turn's first user
    /// message is this prompt's message, so it is echoed under that id.
    Prompt {
        text: String,
        client_id: Option<String>,
        images: Vec<frank_types::ImageContent>,
        source: frank_types::hook::PromptSource,
        /// How many held steers this prompt delivers. The session drops them once the turn has
        /// sent its message.
        held: usize,
        /// The prompt came from a print client, so its run takes no tool-use interrupt.
        print: bool,
    },
    Wake(Vec<Message>),
    /// The typed messages the chat queued while an ask round ran, answered as the rest of that
    /// turn once the round is cut, so a typed message goes first before any round resumes. An empty
    /// list means the turn takes what the chat queued once it is admitted to run them, so the
    /// messages stay withdrawable until then.
    Queued(Vec<Message>),
    /// What continues a turn a handover cut. `messages` are each cut `bash` call answered from the job
    /// its session's journal holds, an aborted result when none is held, then the continuation. `waits`
    /// are the cut wait calls, which the turn runs again before its first model request. Their
    /// events reach attached clients as ordinary messages, so no wake notice precedes them. `ask` is
    /// the plan ask whose uncounted round the cut turn was running, when it was one.
    Resume { messages: Vec<Message>, waits: Vec<ToolCall>, ask: Option<String> },
    /// One goal round of an ask on a registered root chat: `text` is the round's prompt, `line` what
    /// the chat shows for it and `ask_id` the ask it belongs to. Its end is settled by
    /// `settle_round`, not by a client.
    Ask { ask_id: String, line: String, text: String, plan: Option<RoundBlock> },
}

impl Input {
    /// The ask whose round this turn runs: an `Ask` turn, or the `Resume` of one a handover cut.
    fn asking(&self) -> Option<&str> {
        match self {
            Input::Ask { ask_id, .. } => Some(ask_id),
            Input::Resume { ask: Some(ask_id), .. } => Some(ask_id),
            _ => None,
        }
    }
}

/// Marks the entry's turn parked for as long as it lives, so a hold that ends or is dropped with
/// its turn leaves no parked mark behind.
struct Parked(Rc<SessionEntry>);

impl Parked {
    fn new(entry: Rc<SessionEntry>) -> Self {
        entry.set_parked(true);
        Self(entry)
    }
}

impl Drop for Parked {
    fn drop(&mut self) {
        self.0.set_parked(false);
    }
}

/// Clears the session's running flag when the turn that set it ends by any path: the normal return
/// already calls `end_turn`, so this only acts when a panic unwinds the turn or an abort drops it.
/// A client following the turn returns only on `TurnEnded`, so that message goes out before the
/// flags clear. The normal path already sent it, and `running` is false by then, so this does not
/// send a second one.
pub(super) struct ClearRunning<'a>(&'a SessionEntry);

impl Drop for ClearRunning<'_> {
    fn drop(&mut self) {
        if self.0.running() {
            let turn = self.0.status().turn.unwrap_or_default();
            self.0.broadcast(ServerMsg::TurnEnded {
                turn,
                error: Some("the turn ended before it finished".to_owned()),
            });
            self.0.end_turn();
        }
    }
}

impl Registry {
    /// Start a turn on `entry`: mark it queued with a fresh token, then run it as its own local
    /// task so the connection that asked stays free to read a cancel or a steer. A prompt that
    /// cancelled an idle compaction also sends the steers held during it, ahead of its own text.
    pub fn prompt(
        self: &Rc<Self>,
        entry: &Rc<SessionEntry>,
        text: String,
        images: Vec<frank_types::ImageContent>,
        client_id: Option<String>,
        source: frank_types::hook::PromptSource,
        print: bool,
    ) -> Result<(), String> {
        // A command line stays first in its text, so the chat still reads it as one.
        let held = if entry.idle_yielded() && judged_command_name(&text).is_none() {
            entry.held_steers_stats().0
        } else {
            0
        };
        let text = if held > 0 {
            format!("{}\n{text}", entry.held_steers_text())
        } else {
            text
        };
        let input = Input::Prompt {
            text,
            client_id,
            images,
            source,
            held,
            print,
        };
        self.start_prompt(entry, input)?;
        // Cleared only once the turn is queued: a refused prompt leaves them to the next one.
        if held > 0 {
            entry.take_idle_yield();
            // Inbox answers held across the compaction reopen their asks now that this turn carries
            // them as its prompt; the turn that just started settles each ask when it ends.
            for (ask_id, answer) in entry.take_held_answers() {
                self.answer_ask(entry, &ask_id, &answer, true);
            }
        }
        Ok(())
    }

    /// Start a turn on `entry` whose message is `text`, the held steers a compaction end sends: the
    /// `held` of them are dropped from the session once the turn has sent its message.
    pub fn prompt_held(
        self: &Rc<Self>,
        entry: &Rc<SessionEntry>,
        text: String,
        held: usize,
    ) -> Result<(), String> {
        let input = Input::Prompt {
            text,
            client_id: None,
            images: Vec::new(),
            source: frank_types::hook::PromptSource::Interactive,
            held,
            print: false,
        };
        self.start_prompt(entry, input)
    }

    /// The checks a prompt passes before its turn is queued, shared by `prompt` and `prompt_held`.
    fn start_prompt(self: &Rc<Self>, entry: &Rc<SessionEntry>, input: Input) -> Result<(), String> {
        if self.is_stopping() {
            return Err("the daemon is draining and refuses new turns".to_owned());
        }
        if entry.running() || entry.queued() {
            return Err("session is busy: a turn is already running".to_owned());
        }
        let Some(chat) = entry.chat() else {
            // A command that took the chat out (a compaction, a reload) holds it: busy, not unloaded.
            let refusal = if entry.chat_out() {
                "session is busy: a command holds its chat"
            } else {
                "the session is not loaded"
            };
            return Err(refusal.to_owned());
        };
        // A `/name` that names no template or skill of the chat's generation is refused here, as
        // print mode's own prompt refuses it, so it never reaches the model.
        if let Input::Prompt { text, .. } = &input
            && let Some(line) = chat.unknown_command(text)
        {
            return Err(line);
        }
        self.start(entry, input);
        Ok(())
    }

    /// Queue a turn on `entry` for `input` with a fresh token, then run it as its own local task
    /// so the connection that asked stays free to read a cancel or a steer.
    pub(super) fn start(self: &Rc<Self>, entry: &Rc<SessionEntry>, input: Input) {
        let token = CancellationToken::new();
        entry.set_ask_round(input.asking().is_some());
        entry.begin_queueing(token.clone());
        let registry = Rc::clone(self);
        let task_entry = Rc::clone(entry);
        self.track(crate::slow_step::spawn_named("run_turn", async move {
            Box::pin(registry.turn(task_entry, input, token)).await;
        }));
    }

    /// The wait `entry`'s chat takes before each model request: none, unless a reload's drain is
    /// on. It holds the entry weakly, since the entry owns the chat that owns the hold.
    fn request_hold(&self, entry: &Rc<SessionEntry>) -> RequestHold {
        let entry = Rc::downgrade(entry);
        let drain = self.reload_drain.subscribe();
        Rc::new(move || {
            let entry = entry.upgrade();
            let mut drain = drain.clone();
            let hold: Pin<Box<dyn Future<Output = ()>>> = Box::pin(async move {
                if !*drain.borrow() {
                    return;
                }
                let _parked = entry.map(Parked::new);
                // An error is a registry that is gone, which releases the turn as well.
                let _ = drain.wait_for(|held| !held).await;
            });
            hold
        })
    }

    /// Admit and run one turn on `entry`. The caller has already marked the entry queued with
    /// this token, so a `Cancel` reaches the wait as well as the run.
    async fn turn(
        self: &Rc<Self>,
        entry: Rc<SessionEntry>,
        input: Input,
        token: CancellationToken,
    ) {
        let mut input = input;
        let mut token = token;
        // The admission permit, kept across a continuation that runs in the same turn.
        let mut held_permit = None;
        // Whether `TurnStarted` went out for this turn, which belongs to the whole turn rather than
        // one run inside it, and the guard that clears its running flag when the turn unwinds.
        let mut started = false;
        let mut clear: Option<ClearRunning<'_>> = None;
        loop {
        let held = match &input {
            Input::Prompt { held, .. } => *held,
            _ => 0,
        };
        let print = matches!(input, Input::Prompt { print: true, .. });
        // A wake claimed its children's results before this turn, so one that never runs loses them.
        let wake = matches!(input, Input::Wake(_));
        let drop_wake = || {
            if wake {
                crate::inbox::wake_lost(entry.id(), entry.chat().as_deref());
            }
        };
        if held_permit.is_none() {
            held_permit = Some(tokio::select! {
                admitted = self.admission().admit() => match admitted {
                    Ok(permit) => permit,
                    Err(refused) => {
                        log_kept(&entry, held, &refused.to_string());
                        drop_wake();
                        end_refused(&entry, Some(refused.to_string()));
                        // A typed prompt the daemon refused before any model call leaves its ask open for
                        // the next tick, not waiting on a turn that will never run.
                        if matches!(input, Input::Prompt { .. } | Input::Queued(_)) {
                            self.release_pending_turns(&entry);
                        }
                        if let Input::Ask { ask_id, .. } = &input {
                            self.refuse_round(&entry, ask_id);
                        }
                        return;
                    }
                },
                _ = token.cancelled() => {
                    log_kept(&entry, held, "the turn was cancelled before it started");
                    // A resume cancelled before it is admitted leaves the transcript looking like a turn
                    // still owed, so the next start would run the turn the user cancelled. The abort entry
                    // is the record that ends it, the same one an escape mid-reply writes.
                    // A cancel while the daemon drains is the drain's, not the user's: the ask stays open for the next daemon.
                    if !self.is_stopping() {
                        let user_stopped = entry.user_stopped();
                        let facts = super::asks::TurnFacts {
                            reply: None,
                            worked: false,
                            plan_worked: false,
                            new_todos: Vec::new(),
                            work_running: false,
                            cancelled: user_stopped,
                            cut: !user_stopped,
                            prompt_asks: entry
                                .chat()
                                .map(|chat| Self::pending_turn_asks(&chat))
                                .unwrap_or_default(),
                            failed: false,
                            refused: false,
                            failure: None,
                        };
                        if let Some(ask_id) = input.asking() {
                            self.settle_round(&entry, ask_id, &facts).await;
                        } else if matches!(input, Input::Prompt { .. } | Input::Wake(_) | Input::Resume { .. } | Input::Queued(_)) {
                            self.settle_typed_turns(&entry, &facts, false).await;
                        }
                    }
                    if matches!(input, Input::Resume { .. })
                        && let Some(chat) = entry.chat()
                        && let Err(error) = chat.append_cancelled()
                    {
                        eprintln!(
                            "frank-daemon: session {} cancel not recorded: {error:#}",
                            entry.id()
                        );
                    }
                    drop_wake();
                    // A round cut for a typed message queued on the chat leaves this turn to answer
                    // that message rather than ending here. The messages stay in the chat queue
                    // until the continuation is admitted, so a clear can still withdraw them.
                    if input.asking().is_some() && entry.continue_after_round() {
                        let _ = entry.take_continue_after_round();
                        token = CancellationToken::new();
                        entry.renew_cancel(token.clone());
                        entry.set_ask_round(false);
                        input = Input::Queued(Vec::new());
                        continue;
                    }
                    end_refused(&entry, None);
                    return;
                }
            });
        }
        let Some(chat) = entry.chat() else {
            log_kept(&entry, held, "the session is not loaded");
            drop_wake();
            end_refused(&entry, Some("the session is not loaded".to_owned()));
            return;
        };
        // The continuation takes the typed messages off the chat queue now that it is admitted to
        // answer them, and records their asks before they run as a typed prompt's ask is recorded.
        if let Input::Queued(messages) = &mut input
            && messages.is_empty()
        {
            let taken = chat.take_queued_messages();
            if taken.is_empty() {
                // A message withdrawn before its answer began leaves nothing to answer: the turn
                // ends here and the round resumes on the next tick.
                let turn = entry.status().turn.unwrap_or_default();
                entry.broadcast(ServerMsg::TurnEnded { turn, error: None });
                entry.count_turn();
                entry.end_turn();
                let home = self.adopt_identity(&entry);
                self.watch_wakes(&home);
                self.tick_asks();
                return;
            }
            // Only messages noted as typed asks become asks: a shell's notice or a print client's
            // prompt stays out, as it does when the model sees it in a running turn.
            for text in chat.queued_message_texts(&taken) {
                for typed in entry.take_unlanded(&text) {
                    self.record_user_ask(&entry, &typed);
                }
            }
            *messages = taken;
        }
        // Every chat turn passes here, a resumed one too; a lane's chat does not, so it is never held.
        chat.set_request_hold(Some(self.request_hold(&entry)));
        // Agent messages and follow-ups arrive Interactive too, with no client id; the chat sends one
        // with every typed prompt, so only that marks the session.
        if let Input::Prompt {
            source: frank_types::hook::PromptSource::Interactive,
            client_id: Some(_),
            print: false,
            ..
        } = &input
            && let Err(error) = mark_chat_prompt(&chat)
        {
            eprintln!(
                "frank-daemon: session {} chat prompt not recorded: {error:#}",
                entry.id()
            );
        }
        let landed = Cell::new(false);
        // Set while the last reply is a provider error or a refusal: the run still returns `Ok`.
        let reply_failed = Cell::new(false);
        // Set while the last reply is a refusal, so its ask is not retried on a timer.
        let refused = Cell::new(false);
        // The error of the turn's last assistant reply when it stopped on an error or an abort,
        // read the way the in-process print run reads it.
        let reply_error = Cell::new(None);
        // The ask round this turn runs, for an ask `Input::Ask` starts; the typed turn's artifacts settle
        // the asks its typed messages belong to.
        let asking_id = input.asking().map(str::to_owned);
        // Whether the next user message is the turn's own prompt rather than a typed message that
        // reached the model from the queue (a steer or a follow-up).
        // An ask round is not a user message, so the first one of its turn was typed.
        let prompt_message = Cell::new(matches!(input, Input::Prompt { .. }));
        // Set at the prompt's own MessageStart and cleared at its MessageEnd, so a `--no-wait` ack
        // wakes on that line and not on a queued steer the turn drains.
        let own_user_line = Cell::new(false);
        let worked = Cell::new(false);
        // Whether the turn ran a tool that can change something: what a plan round leaves for the
        // next plan round.
        let plan_worked = Cell::new(false);
        let ask_reply = RefCell::new(match &input {
            Input::Resume { .. } => entry.take_cut_reply(),
            _ => None,
        });
        if let Some(kept) = ask_reply.borrow().as_deref() {
            entry.set_round_reply(kept);
        }
        // Typed messages the model saw in this turn from the queue (a steer or a follow-up), recorded
        // and settled once the turn has ended.
        let landed_texts: RefCell<Vec<String>> = RefCell::new(Vec::new());
        // The todo items open before the turn, to tell the ones it creates and leaves open, and the
        // agents or jobs already running, to tell the ones this turn started.
        let before_todos = super::asks::todo_set(chat.open_todos());
        let before_work = chat.goal_work_running();
        // With no live plan, the first tick cannot tell an unchanged item from a promotion.
        // Follow the todo results of this turn to capture that transition before the tick.
        let mut first_plan = (self.is_registered_root(&entry)
            && !chat.asks().asks.iter().any(|ask| ask.plan.is_some()))
            .then(|| (in_progress(&chat.todo_phases()), false));
        if let Input::Wake(messages) = &input {
            entry.broadcast(ServerMsg::Wake {
                messages: messages.clone(),
            });
        }
        entry.begin_running();
        // The guard lives for the whole turn, across a continuation run inside it.
        if clear.is_none() {
            clear = Some(ClearRunning(&entry));
        }
        if !started {
            started = true;
            entry.broadcast(ServerMsg::TurnStarted);
        }
        // A root chat's typed message is read against the open questions of its project: the model
        // gets one hidden line naming them and closes the one the user answered with his own words.
        // A daemon answer notice (an interactive prompt with no client id) carries no note.
        let operator_typed = match &input {
            Input::Prompt {
                text,
                source: frank_types::hook::PromptSource::Interactive,
                print: false,
                ..
            } => !crate::inbox::daemon_notice(text),
            Input::Queued(messages) => {
                !messages
                    .iter()
                    .any(|m| matches!(m, Message::Custom(note) if note.custom_type == "inbox"))
                    && chat
                        .queued_message_texts(messages)
                        .iter()
                        .any(|text| !crate::inbox::daemon_notice(text))
            }
            _ => false,
        };
        if operator_typed
            && self.is_registered_root(&entry)
            && let Some(note) = crate::inbox::open_questions_note(self, &entry)
        {
            chat.push_model_note(note);
        }
        let run = Box::pin(forward_asks(&entry, async {
            // The turn's first user message is the prompt's own; a later one is a steer the turn
            // drained, matched against the steers clients queued with an id.
            let mut prompt = match &input {
                Input::Prompt { client_id, .. } => client_id.clone(),
                Input::Wake(_) | Input::Resume { .. } | Input::Ask { .. } | Input::Queued(_) => None,
            };
            // The typed messages this continuation admitted were recorded as asks then, so the landing
            // of each one does not take a pen marker again: a later typed copy keeps its own marker.
            let mut admitted_landing = match &input {
                Input::Queued(messages) => chat.queued_message_texts(messages),
                _ => Vec::new(),
            };
            let mut on_event = |event: AgentEvent| {
                if let AgentEvent::MessageStart {
                    message: message @ Message::User(user),
                } = &event
                {
                    landed.set(true);
                    // The loop took this message off the queue, so the saved queue must drop it before a
                    // restart could queue it again.
                    self.persist_queue_after_drain(&entry);
                    if prompt_message.get() {
                        own_user_line.set(true);
                    }
                    let submitted = match &user.content {
                        UserMessageContent::Text(text) => {
                            let submitted = prompt.take().or_else(|| entry.take_steer(text));
                            if let Some(at) = admitted_landing.iter().position(|admitted| admitted == text) {
                                admitted_landing.swap_remove(at);
                            } else if !prompt_message.replace(false) {
                                landed_texts
                                    .borrow_mut()
                                    .extend(entry.take_unlanded(text));
                            } else if held > 0 {
                                // The turn's own prompt leads with the steers held while a compaction
                                // ran: the typed ones among them are messages the user sent.
                                landed_texts
                                    .borrow_mut()
                                    .extend(entry.take_unlanded_prefix(text));
                            }
                            submitted
                        }
                        UserMessageContent::Blocks(parts) => {
                            // A message with pictures: its text is still a typed message to record,
                            // and the turn's own prompt flag is spent by this first message too.
                            let text = parts.iter().find_map(|part| match part {
                                UserContent::Text(text) => Some(text.text.as_str()),
                                _ => None,
                            });
                            if let Some(text) = text
                                && let Some(at) = admitted_landing.iter().position(|admitted| admitted == text)
                            {
                                admitted_landing.swap_remove(at);
                            } else if !prompt_message.replace(false) {
                                if let Some(text) = text {
                                    landed_texts
                                        .borrow_mut()
                                        .extend(entry.take_unlanded(text));
                                }
                            } else if held > 0
                                && let Some(text) = text
                            {
                                landed_texts
                                    .borrow_mut()
                                    .extend(entry.take_unlanded_prefix(text));
                            }
                            prompt.take()
                        }
                    };
                    if let Some(client_id) = submitted {
                        entry.broadcast(ServerMsg::Submitted {
                            client_id,
                            message: message.clone(),
                        });
                    }
                }
                // The sink appended this message before the event got here, so its line is queued.
                if let AgentEvent::MessageEnd {
                    message: message @ Message::User(_),
                } = &event
                    && own_user_line.replace(false)
                {
                    entry.note_prompt_landed(message);
                }
                if let AgentEvent::MessageEnd {
                    message: Message::Assistant(reply),
                } = &event
                {
                    reply_failed.set(matches!(reply.stop_reason, StopReason::Error | StopReason::Refusal));
                    refused.set(matches!(reply.stop_reason, StopReason::Refusal));
                    if matches!(reply.stop_reason, StopReason::Error) {
                        let detail = reply
                            .error_message
                            .as_deref()
                            .map(|message| format!(": {message}"))
                            .unwrap_or_default();
                        reply_error.set(Some(format!(
                            "the turn ended with stopReason error{detail}"
                        )));
                    } else {
                        reply_error.set(None);
                    }
                }
                // A turn cut during a tool call ends with no AgentEnd, so a valid block its reply wrote before
                // that call is read here, as the message ends. The newest valid block of the turn counts.
                if let AgentEvent::MessageEnd {
                    message: message @ Message::Assistant(_),
                } = &event
                    && let Some(text) = round_reply_text(std::slice::from_ref(message))
                    && parse_handoff(text).is_ok()
                {
                    *ask_reply.borrow_mut() = Some(text.to_owned());
                    entry.set_round_reply(text);
                }
                if let AgentEvent::ToolExecutionStart { tool_name, .. } = &event {
                    worked.set(true);
                    if changes_state(tool_name) {
                        plan_worked.set(true);
                    }
                }
                if let Some((seen, promoted)) = &mut first_plan
                    && let AgentEvent::ToolExecutionEnd { tool_name, result, .. } = &event
                    && tool_name == frank_tools::todo::NAME.as_str()
                    && !result.is_error
                    && let Some(phases) = phases_in(result.details.as_ref())
                {
                    let next = in_progress(&phases);
                    match result.details.as_ref().and_then(|d| d.get("op")).and_then(|op| op.as_str()) {
                        Some("start" | "init") => *promoted = false,
                        Some("done" | "drop" | "block" | "rm") if *seen != next => {
                            *promoted = seen.is_some() && next.is_some();
                        }
                        _ if *seen != next => *promoted = false,
                        _ => {}
                    }
                    *seen = next;
                }
                // The hand-off is the newest reply in a run that carries a valid block. A reply without one, such as
                // the answer to an advisor's note, never replaces a valid block already read.
                if let AgentEvent::AgentEnd { messages } = &event
                    && let Some(text) = round_reply_text(messages)
                {
                    let mut reply = ask_reply.borrow_mut();
                    if parse_handoff(text).is_ok() || reply.as_deref().is_none_or(|kept| parse_handoff(kept).is_err()) {
                        *reply = Some(text.to_owned());
                        if parse_handoff(text).is_ok() {
                            entry.set_round_reply(text);
                        }
                    }
                }
                entry.broadcast(ServerMsg::Event { event });
            };
            let outcome = match &input {
                Input::Prompt {
                    text,
                    images,
                    source,
                    ..
                } => {
                    chat.send_images_from(*source, text, images.clone(), &token, &mut on_event)
                        .await
                        .map(|failed| failed.map(|failed| frank_rpc::port::CompactionFailed(failed.0)))
                }
                Input::Ask { line, text, plan, .. } => {
                    chat.send_round(line, text, plan.clone(), &token, &mut on_event)
                        .await
                        .map(|failed| failed.map(|failed| frank_rpc::port::CompactionFailed(failed.0)))
                }
                Input::Wake(messages) => {
                    chat.send_messages(messages.clone(), &token, &mut on_event)
                        .await
                        .map(|failed| failed.map(|failed| frank_rpc::port::CompactionFailed(failed.0)))
                }
                Input::Resume { messages, waits, .. } => {
                    chat.send_resumed(messages.clone(), waits.clone(), &token, &mut on_event)
                        .await
                        .map(|failed| failed.map(|failed| frank_rpc::port::CompactionFailed(failed.0)))
                }
                Input::Queued(messages) => {
                    chat.send_messages(messages.clone(), &token, &mut on_event)
                        .await
                        .map(|failed| failed.map(|failed| frank_rpc::port::CompactionFailed(failed.0)))
                }
            };
            match outcome {
                Ok(failed) => failed.map(|failure| failure.to_string()),
                Err(error) => Some(format!("{error:#}")),
            }
            .or_else(|| reply_error.take())
        }));
        let error = frank_runtime::runtime::PRINT_PROMPT.scope(print, run).await;
        if held > 0 {
            match &error {
                Some(reason) if !landed.get() => log_kept(&entry, held, reason),
                _ => entry.drop_held_steers(held),
            }
        }
        let turn = entry.status().turn.unwrap_or_default();
        let normal = error.is_none() && !token.is_cancelled() && !reply_failed.get();
        // Read before the messages that landed in the turn are recorded: so far only the asks of the
        // turn's own prompt wait on it.
        let prompt_asks = Self::pending_turn_asks(&chat);
        // Typed messages the model saw in this turn belong to the ask that was open while it ran, or
        // are asks of their own whose typed turn this was.
        for text in landed_texts.into_inner() {
            if let Some(ask_id) = &asking_id {
                self.attach_ask_update(&entry, ask_id, &text).await;
            } else {
                self.record_user_ask(&entry, &text);
            }
        }
        // A turn that met a provider error or a refusal with no tool work did not run: it does not
        // count toward the idle cap, and the ask rests before trying again.
        let failed_round = (reply_failed.get() || error.is_some()) && !worked.get();
        // Settled while the entry still runs, so no tick starts the next round before its result is
        // kept. A turn a drain cut is left open for the next daemon to settle or run.
        if !(self.is_stopping() && token.is_cancelled()) {
            let reply = ask_reply.into_inner();
            let new_todos: Vec<String> = chat
                .open_todos()
                .into_iter()
                .filter(|item| !before_todos.contains(item))
                .collect();
            let user_stopped = entry.user_stopped();
            let facts = super::asks::TurnFacts {
                failure: error
                    .clone()
                    .or_else(|| reply_failed.get().then(|| reply.clone()).flatten()),
                reply,
                worked: worked.get(),
                plan_worked: plan_worked.get(),
                new_todos,
                work_running: chat.goal_work_running() > before_work,
                cancelled: user_stopped,
                cut: token.is_cancelled() && !user_stopped,
                prompt_asks,
                failed: failed_round,
                refused: refused.get(),
            };
            if let Some(ask_id) = &asking_id {
                self.settle_round(&entry, ask_id, &facts).await;
            } else {
                chat.end_plan_wait();
                self.settle_typed_turns(&entry, &facts, false).await;
                self.settle_plan_followup(&entry, &facts);
            }
        }
        if let Some((Some(item), true)) = first_plan
            && in_progress(&chat.todo_phases()).as_ref() == Some(&item)
        {
            self.remember_first_promotion(&entry, &chat, item);
        }
        // Unlanded typed messages that are neither still queued nor landed were withdrawn or are
        // no longer the text the queue sends (a template expands): they belong to no next turn.
        let (steers, follow_ups) = chat.queued_texts();
        entry.retain_unlanded(&steers, &follow_ups);
        self.persist_queue(&entry);
        // Close the inbox items of the `task` results this turn took, now that its messages are saved.
        crate::inbox::parent_turn_ended(entry.id(), &chat, normal);
        // A typed message queued on the chat while an ask round ran goes first: the round is cut
        // and this turn answers those messages as its own, before it ends or any round resumes. The
        // messages stay on the chat queue until the continuation is admitted to answer them.
        if input.asking().is_some() && entry.continue_after_round() {
            let _ = entry.take_continue_after_round();
            token = CancellationToken::new();
            entry.renew_cancel(token.clone());
            entry.set_ask_round(false);
            input = Input::Queued(Vec::new());
            continue;
        }
        // The entire reply, including advisor and result-check passes, is over. A full reload
        // replaces the agent, so leave it staged if a cancelled or failed reply left input queued.
        let reload = chat.explicit_reload_pending() && chat.pending_message_count() == 0;
        let warnings = chat.take_warnings();
        drop(chat);
        if reload && let Some(hold) = entry.take_turn_reload() {
            hold.apply_reload().await;
        }
        for message in warnings {
            entry.broadcast(ServerMsg::Warning { message });
        }
        entry.broadcast(ServerMsg::TurnEnded { turn, error });
        entry.count_turn();
        entry.end_turn();
        let home = self.adopt_identity(&entry);
        self.watch_wakes(&home);
        // The next round of an open ask, or the next ask, starts as soon as this turn has ended. A
        // turn something other than the user cancelled starts none here: a second attach that ended
        // this chat unloads it once no turn is active, and its asks stay open in the session file.
        if !token.is_cancelled() || entry.user_stopped() {
            self.tick_asks();
        }
        return;
        }
    }
}

/// Whether a tool call can change something. A read-only tool only reports what the round
/// already saw, and the todo list is tracked by the plan mark, so neither leaves work for another
/// plan round to do.
fn changes_state(tool_name: &str) -> bool {
    if tool_name == frank_tools::todo::NAME.as_str() {
        return false;
    }
    // The runtime's whole table, base tools and packs alike, so a packed read-only tool such as
    // `wait` starts no round of its own.
    let catalog = frank_runtime::tool_table::catalog();
    match (catalog.lookup)(tool_name) {
        Some(name) => !(catalog.read_only)(name),
        None => true,
    }
}

/// The todo tool normalizes the list to at most one in-progress item after every edit.
fn in_progress(phases: &[TodoPhase]) -> Option<String> {
    phases.iter().flat_map(|phase| &phase.tasks)
        .find(|item| item.status == TodoStatus::InProgress)
        .map(|item| item.content.clone())
}

/// Records on a print-origin session that it was prompted from the chat, once, so `/resume` lists
/// it.
fn mark_chat_prompt(chat: &Chat) -> anyhow::Result<()> {
    use frank_session::session::entries::{CHAT_PROMPT_CUSTOM_TYPE, SessionOrigin};
    if matches!(chat.session_header().origin, Some(SessionOrigin::Print))
        && !chat
            .tree()?
            .iter()
            .any(|entry| entry.is_chat_prompt_marker())
    {
        chat.append_custom(CHAT_PROMPT_CUSTOM_TYPE, "")?;
    }
    Ok(())
}

/// Forwards the asks a turn raises to the session while `run` is in flight, then takes the ask
/// receiver back for the next turn.
async fn forward_asks<T>(entry: &Rc<SessionEntry>, run: impl std::future::Future<Output = T>) -> T {
    settle_forwarder(entry).await;
    let Some(mut asks) = entry.take_asks() else {
        return run.await;
    };
    let stop = CancellationToken::new();
    let _stop = StopOnDrop(stop.clone());
    // Set when the run returned, so the forwarder raises the asks the turn sent. An aborted turn leaves it false.
    let returned = Rc::new(std::cell::Cell::new(false));
    let forwarder = {
        let entry = Rc::clone(entry);
        let stop = stop.clone();
        let returned = Rc::clone(&returned);
        crate::slow_step::spawn_named("run_ask_forwarder", async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    req = asks.recv() => match req {
                        // An aborted turn's ask (stop fired before the run returned) is dropped, as the drain below does.
                        Some(req) if returned.get() || !stop.is_cancelled() => {
                            crate::inbox::fold_ask(&entry, &req, now_ms()).await;
                            if returned.get() || !stop.is_cancelled() {
                                entry.open_ask(req);
                            }
                        }
                        Some(_) => {}
                        None => break,
                    },
                }
            }
            // An ask the turn sent before it ended is raised here, not dropped: its tool already told the model
            // the question is open, so a dropped reply would leave the question with no picker and no answer.
            // An aborted turn raises nothing: its asks are dropped as before.
            while let Ok(req) = asks.try_recv() {
                if returned.get() {
                    crate::inbox::fold_ask(&entry, &req, now_ms()).await;
                    if returned.get() || !stop.is_cancelled() {
                        entry.open_ask(req);
                    }
                }
            }
            entry.return_asks(asks);
        })
    };
    entry.set_forwarder(forwarder);
    let out = run.await;
    returned.set(true);
    stop.cancel();
    settle_forwarder(entry).await;
    out
}

/// Waits for the forwarder a previous turn left running. A turn that panicked or was aborted cannot await it,
/// so the next turn does, before it takes the receiver the forwarder hands back.
async fn settle_forwarder(entry: &SessionEntry) {
    if let Some(forwarder) = entry.take_forwarder() {
        let _ = forwarder.await;
    }
}

/// Cancels the forwarder when the turn's future is dropped by a panic or an abort, where the normal path reaches
/// its `cancel`. Only the cancel runs here: the forwarder puts the receiver back itself, so nothing is stranded.
/// A cancel from Drop without that hand-back is the failed attempt of an earlier issue: the receiver went into a handle no one awaited.
struct StopOnDrop(CancellationToken);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Logs that the `held` steers of a turn that never sent its message stay held for the next
/// compaction end.
fn log_kept(entry: &SessionEntry, held: usize, reason: &str) {
    if held > 0 {
        let _ = crate::log::write_line(&format!(
            "held steers for session {} kept: {reason}",
            entry.id()
        ));
    }
}

/// Ends a turn that never ran, as a `TurnEnded` carrying the reason it was refused (`None` when it was
/// cancelled), so a held client following the turn returns that reason instead of waiting for an end.
fn end_refused(entry: &SessionEntry, error: Option<String>) {
    let turn = entry.status().turn.unwrap_or_default();
    entry.broadcast(ServerMsg::TurnEnded { turn, error });
    entry.end_turn();
}

