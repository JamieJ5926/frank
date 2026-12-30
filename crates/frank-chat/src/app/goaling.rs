//! The goal round driver: `/goal <objective>` starts a goal, and each round it runs ends by feeding
//! the round's last reply through the handoff schema before the next round may start.
//!
//! The driver shares the chat's one turn loop with everything else (`app::Ui::turn`), so a round is
//! awaited inline and a user message typed during a round steers it rather than opening a second
//! one. The bounds and the schema are `frank_runtime::goal`'s; this module only decides what to do
//! with each outcome.

use anyhow::Result;
use ratatui::crossterm::event::Event;
use tokio::sync::mpsc;

use frank_runtime::goal::{self, Goal, GoalPhase};
use frank_fmt::text::fill;

use super::super::goal_mode::{self, Request};
use super::super::remote::RemoteChat as Chat;
use super::{Next, Prompt};

impl super::Ui<'_> {
    /// Counts a model call's tokens into the running goal round, notes that the round did work when a
    /// tool starts, and returns whether `event` starts a turn: the turn cap of a goal round counts
    /// those.
    pub(super) fn goal_event(&mut self, event: &frank_types::AgentEvent) -> bool {
        if let frank_types::AgentEvent::Call { call } = event
            && self.goal_turn_cap.is_some()
            && let Some(goal) = self.active_goal.as_mut()
        {
            goal.count_tokens(&call.usage);
        }
        if let frank_types::AgentEvent::ToolExecutionStart { .. } = event
            && self.goal_turn_cap.is_some()
            && let Some(goal) = self.active_goal.as_mut()
        {
            goal.note_work();
        }
        matches!(event, frank_types::AgentEvent::TurnStart)
    }

    /// Runs `/goal`: starts a goal and its first round, resumes a restored one, reports it, or stops
    /// it. A refused line is one error row and leaves the goal as it was.
    pub(in crate) async fn goal_command(
        &mut self,
        chat: &Chat,
        rest: &str,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        let text = &self.app.text_table.tui.goal;
        let request = goal_mode::parse(rest);
        if let Some(refusal) = goal_mode::refusal(self.active_goal.as_ref(), &request) {
            let message = goal_mode::refusal_text(&refusal, text);
            self.state.push_error(message);
            return Ok(Next::Idle);
        }
        match request {
            Request::Status => {
                let notice = match &self.active_goal {
                    Some(active) => fill(
                        &text.status_notice,
                        &[
                            ("phase", active.phase.name()),
                            ("round", &active.round.to_string()),
                            ("max", &active.max_rounds.to_string()),
                            ("objective", &active.objective),
                        ],
                    ),
                    None => text.not_running_notice.clone(),
                };
                self.state.push_notice(notice);
                Ok(Next::Idle)
            }
            Request::Stop => {
                // A stopped goal stays on the session as `stopped`, so `/goal` reports it and
                // `/goal resume` can continue the round it stopped, as it does after a restart.
                let phase = self.active_goal.as_ref().map(|goal| goal.phase);
                match phase {
                    Some(phase) if phase.is_active() => {
                        self.record_goal(chat, GoalPhase::Stopped, None).await;
                        if let Some(stopped) = self.active_goal.as_ref() {
                            let notice = goal_mode::ended_text(stopped, None, text);
                            self.state.push_notice(notice);
                        }
                    }
                    Some(_) => {
                        if let Some(goal) = self.active_goal.as_ref() {
                            // A stop queued behind the round it stopped runs after the round has
                            // already recorded and reported the stop; report where the goal stands.
                            let notice = fill(
                                &text.status_notice,
                                &[
                                    ("phase", goal.phase.name()),
                                    ("round", &goal.round.to_string()),
                                    ("max", &goal.max_rounds.to_string()),
                                    ("objective", &goal.objective),
                                ],
                            );
                            self.state.push_notice(notice);
                        }
                    }
                    None => self.state.push_notice(text.not_running_notice.clone()),
                }
                self.sync_goal_label();
                Ok(Next::Idle)
            }
            Request::Resume => {
                // A restored goal is `active` although no round is running, so `active` resumes too.
                let resumable = self.active_goal.as_ref().is_some_and(|goal| {
                    matches!(
                        goal.phase,
                        GoalPhase::Active | GoalPhase::Stopped | GoalPhase::Idle
                    )
                });
                if !resumable {
                    self.state.push_notice(text.nothing_to_resume.clone());
                    return Ok(Next::Idle);
                }
                if let Some(active) = self.active_goal.as_mut() {
                    active.resume();
                }
                self.goal_reason = None;
                self.sync_goal_label();
                // Boxed: a round runs the reply loop, which reaches this command again through `run_immediate`.
                Box::pin(self.goal_rounds(chat, keys)).await
            }
            Request::Start(objective) => {
                let settings = chat.goal_settings();
                if let Some(previous) = self.active_goal.take() {
                    let notice =
                        goal_mode::ended_text(&previous, self.goal_reason.as_deref(), text);
                    self.state.push_notice(notice);
                }
                self.goal_reason = None;
                let active = Goal::start(
                    &objective,
                    settings.max_rounds,
                    settings.max_turns_per_round,
                    settings.max_tokens,
                )
                .with_idle_cap(settings.max_idle_rounds);
                let notice = fill(
                    &text.started_notice,
                    &[
                        ("objective", &active.objective),
                        ("max", &active.max_rounds.to_string()),
                    ],
                );
                self.state.push_notice(notice);
                self.active_goal = Some(active);
                self.record_goal(chat, GoalPhase::Active, None).await;
                self.sync_goal_label();
                Box::pin(self.goal_rounds(chat, keys)).await
            }
        }
    }

    /// Runs rounds until the goal ends or the user quits. Each round takes its last assistant reply
    /// through the handoff schema; a goal whose read fails ends there and says why.
    pub(super) async fn goal_rounds(
        &mut self,
        chat: &Chat,
        keys: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Result<Next> {
        loop {
            let Some(active) = self.active_goal.as_ref() else {
                return Ok(Next::Idle);
            };
            if !active.phase.is_active() {
                return Ok(Next::Idle);
            }
            let template = match chat.goal_prompt().await {
                Ok(template) => template,
                Err(error) => {
                    self.state.push_error(format!("{error:#}"));
                    self.record_goal(chat, GoalPhase::Stopped, Some(&error.to_string()))
                        .await;
                    if let Some(stopped) = self.active_goal.take() {
                        let notice = goal_mode::ended_text(
                            &stopped,
                            self.goal_reason.as_deref(),
                            &self.app.text_table.tui.goal,
                        );
                        self.state.push_notice(notice);
                    }
                    self.sync_goal_label();
                    return Ok(Next::Idle);
                }
            };
            let prompt = active.round_prompt(&template);
            self.state.push_notice(goal_mode::round_notice(
                active,
                &self.app.text_table.tui.goal,
            ));
            self.goal_turn_cap = Some(active.max_turns);
            self.goal_turns = 0;
            // A round that waits on a running child or job is not idle, though it may start no tool:
            // the work counts when it runs just before the turn or just after it.
            if let Some(goal) = self.active_goal.as_mut() {
                goal.begin_round(chat.running_work() > 0);
            }
            let next = self
                .turn(
                    chat,
                    Prompt::Text(prompt, Vec::new(), frank_types::hook::PromptSource::Goal),
                    keys,
                )
                .await?;
            self.goal_turn_cap = None;
            if next == Next::Quit {
                return Ok(Next::Quit);
            }
            // `/goal stop` during the turn already recorded the stop; the cancelled round has no
            // handoff to settle and no next round starts.
            if self.active_goal.as_ref().is_none_or(|goal| !goal.phase.is_active()) {
                self.sync_goal_label();
                return Ok(Next::Idle);
            }
            if chat.running_work() > 0
                && let Some(goal) = self.active_goal.as_mut()
            {
                goal.note_work();
            }
            // A round that never started (a restart, a session switch or a daemon reload during its wait)
            // has no reply of its own: history still ends with the previous round's handoff. The goal
            // stops uncharged; a switch has not run yet, so this records on the goal's own session.
            if self.goal_turns == 0 && !self.state.last_turn_interrupted() {
                self.record_goal(chat, GoalPhase::Stopped, None).await;
            } else {
                self.settle_goal(chat).await;
            }
            self.sync_goal_label();
            match self.active_goal.as_ref().map(|goal| goal.phase) {
                Some(GoalPhase::Active) => continue,
                Some(_) => {
                    if let Some(goal) = self.active_goal.clone() {
                        let notice = goal_mode::ended_text(
                            &goal,
                            self.goal_reason.as_deref(),
                            &self.app.text_table.tui.goal,
                        );
                        self.state.push_notice(notice);
                    }
                    return Ok(Next::Idle);
                }
                None => return Ok(Next::Idle),
            }
        }
    }

    /// Takes the round's handoff into the goal and records where the goal now stands. A reply
    /// without a handoff the schema accepts ends the goal with `invalid handoff` and the reason; a
    /// round the user interrupted ends it as stopped, because its reply was cut before any handoff.
    async fn settle_goal(&mut self, chat: &Chat) {
        if self.state.last_turn_interrupted() {
            self.record_goal(chat, GoalPhase::Stopped, None).await;
            return;
        }
        let history = chat.history();
        // A round whose closing reply failed or was cut off stops the goal naming that failure, not
        // the missing handoff block it also left.
        if let Some(reason) = goal::round_reply(&history)
            .and_then(frank_headless::run::failure_text)
        {
            self.goal_reason = Some(reason.clone());
            self.record_goal(chat, GoalPhase::InvalidHandoff, Some(&reason))
                .await;
            return;
        }
        let reply = goal::round_reply_text(&history).unwrap_or_default();
        match goal::parse_handoff(reply) {
            Ok(handoff) => {
                let Some(mut active) = self.active_goal.take() else {
                    return;
                };
                let settings = chat.goal_settings();
                let checked = match std::env::current_dir() {
                    Ok(cwd) => {
                        goal::record_checked(
                            &mut active,
                            handoff,
                            &settings.done_check,
                            std::time::Duration::from_secs(settings.done_check_timeout_secs),
                            &cwd,
                        )
                        .await
                    }
                    Err(error) => Err(error.into()),
                };
                let phase = active.phase;
                self.active_goal = Some(active);
                match checked {
                    Ok(()) => {
                        self.goal_reason = None;
                        self.record_goal(chat, phase, None).await;
                    }
                    Err(error) => {
                        let reason = format!("{error:#}");
                        self.state.push_error(reason.clone());
                        self.record_goal(chat, GoalPhase::Stopped, Some(&reason))
                            .await;
                    }
                }
            }
            Err(error) => {
                let reason = error.to_string();
                self.goal_reason = Some(reason.clone());
                self.record_goal(chat, GoalPhase::InvalidHandoff, Some(&reason))
                    .await;
            }
        }
    }

    /// Writes the goal's current state as one `goal` session entry, with `phase` as it now stands.
    async fn record_goal(&mut self, chat: &Chat, phase: GoalPhase, reason: Option<&str>) {
        let Some(active) = self.active_goal.as_mut() else {
            return;
        };
        active.phase = phase;
        let record = active.entry_record(reason);
        if let Err(error) = chat.record_goal(&record).await {
            let text = format!("could not save the goal: {error:#}");
            self.state.push_error(text);
        }
    }

    /// Puts the goal's status in the footer, or clears it when no goal is on the session.
    fn sync_goal_label(&mut self) {
        let text = &self.app.text_table.tui.goal;
        let label = self
            .active_goal
            .as_ref()
            .map(|goal| goal_mode::footer_label(goal, text));
        self.state.set_goal_label(label);
    }

    /// Restores the goal a resumed or switched session recorded, and says so. A restored goal does
    /// not continue on its own: `/goal resume` starts its next round.
    pub(super) fn restore_goal(&mut self, chat: &Chat) {
        let Some(record) = chat.goal() else {
            self.active_goal = None;
            self.sync_goal_label();
            return;
        };
        let settings = chat.goal_settings();
        let goal = frank_runtime::goal::goal_of(
            &record,
            settings.max_tokens,
            settings.max_idle_rounds,
        );
        if goal.phase.is_active() {
            let text = &self.app.text_table.tui.goal;
            self.state.push_notice(fill(
                &text.restored_notice,
                &[
                    ("round", &goal.round.to_string()),
                    ("max", &goal.max_rounds.to_string()),
                    ("objective", &goal.objective),
                ],
            ));
        }
        self.active_goal = Some(goal);
        self.sync_goal_label();
    }
}
