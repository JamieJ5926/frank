//! The wire ops on a live lane: cancel, send, amend, mail, batch flushing and counts.

use super::*;
use super::report::is_attention_word;
use super::turn::sweep_lane;

#[path = "stall.rs"]
mod stall;

/// Refuses a named level that `selector` does not offer.
fn level_allowed(
    selector: &str,
    allowed: &[ThinkingLevel],
    level: Option<ThinkingLevel>,
) -> Result<(), String> {
    let Some(level) = level.filter(|level| !allowed.contains(level)) else {
        return Ok(());
    };
    let names: Vec<&str> = allowed.iter().map(|level| level.name()).collect();
    Err(format!(
        "model {selector} does not allow thinking level {}; it allows {}",
        level.name(),
        names.join(", ")
    ))
}

impl LaneRuntime {
    /// Labels the job `lane` once it ended (`settle::record_job_labels`). Every place a lane that worked ends calls it;
    /// one that calls it before the lane's settle names the state in `ending`.
    pub(super) fn record_job_labels(&self, lane: &str, ending: Option<LaneState>) {
        let index = self.cached_held_generation().setup.index_location();
        crate::lanes::settle::record_job_labels(&self.orch, self.agent_dir.clone(), &self.settings, index, lane, ending);
    }

    /// How many lanes are running: what a drain leaves to finish.
    pub fn running_count(&self) -> usize {
        self.orch
            .borrow()
            .roster()
            .iter()
            .filter(|lane| lane.state == LaneState::Running)
            .count()
    }

    /// Cancel every lane still running, and every held parent (its run settled, its children still
    /// run), the way the drain cancels a turn at its deadline, each settled with `reason`. Returns how
    /// many lanes it cancelled.
    pub fn cancel_in_flight(self: &Rc<Self>, reason: &str) -> usize {
        let mut lanes: Vec<String> = self
            .orch
            .borrow()
            .roster()
            .into_iter()
            .filter(|lane| lane.state == LaneState::Running)
            .map(|lane| lane.id.clone())
            .collect();
        let held: Vec<String> = self
            .live
            .borrow()
            .iter()
            .filter(|(_, lane)| lane.held)
            .map(|(id, _)| id.clone())
            .filter(|id| !lanes.contains(id))
            .collect();
        lanes.extend(held);
        for lane in &lanes {
            let _ = self.cancel(lane, reason, None);
        }
        lanes.len()
    }

    /// Posts a finished lane's report to its owner. A report shorter than `lanes.shortMailBytes` is
    /// held with the other short reports that settle in the same second for the same owner and hub,
    /// and the held batch goes out as one mail when that second ends. Returns `true` when the report
    /// is held: its sender stays live until the batch goes out, and `close` closes it then.
    pub(super) async fn post_report(
        self: &Rc<Self>,
        lane: &str,
        mail: &LaneMail,
        report: &str,
        close: bool,
    ) -> bool {
        if self.routine_suppressed(lane, report) { return false; }
        let text = &with_outcome(report); // root pointer shows only the first chars, so the outcome leads it
        if text.len() >= self.settings.get::<LanesSettings>().short_mail_bytes {
            if send_report_off_loop(&mail.hub, &mail.agent, &self.report_recipient(lane, mail), text, lane).await {
                self.orch.borrow_mut().mail_sent(lane);
            }
            return false;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let second = now.as_secs();
        let entry = ShortEntry {
            lane: lane.to_owned(),
            agent: mail.agent.clone(),
            text: text.to_owned(),
            close,
        };
        let mut held = self.short_batches.borrow_mut();
        let owner = if mail.scheduled_reviewer { self.report_recipient(lane, mail) } else { mail.owner.clone() };
        if let Some(batch) = held.iter_mut().find(|batch| batch.second == second && batch.owner == owner && Arc::ptr_eq(&batch.hub, &mail.hub)) {
            batch.entries.push(entry);
            return true;
        }
        let id = self.short_batch_seq.get();
        self.short_batch_seq.set(id + 1);
        held.push(ShortBatch { id, second, hub: Arc::clone(&mail.hub), owner, scheduled_reviewer: mail.scheduled_reviewer, entries: vec![entry] });
        drop(held);
        let until_next_second = Duration::from_nanos(u64::from(1_000_000_000 - now.subsec_nanos())); let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("control_short_batch_flush", async move { tokio::time::sleep(until_next_second).await; runtime.flush_short_batch(id).await; });
        true
    }

    /// Scheduled routine reports post no mail when `msg.wakeOnRoutine` is off. A report led by the lane's
    /// failure is not routine.
    pub(super) fn routine_suppressed(&self, lane: &str, report: &str) -> bool {
        let failed = report.strip_prefix(lane).is_some_and(|rest| rest.starts_with(" failed: "));
        !self.settings.get::<MsgSettings>().wake_on_routine && self.schedules().is_last_lane(lane) && !failed && !is_attention_word(report)
    }

    pub(super) fn report_recipient(&self, lane: &str, mail: &LaneMail) -> String {
        let root = mail.hub.root();
        if mail.owner != root && self.owner_receives(&mail.owner) { return mail.owner.clone(); }
        if !mail.scheduled_reviewer { return root; }
        let head = self.orch.borrow().lane(lane).map_or_else(String::new, |r| r.review_head.clone()); match self.orch.borrow().review_owner(&head) { Some(owner) if owner != mail.agent && mail.hub.agent(&owner).is_some() => owner, _ => root }
    }
    /// `owner` is a hub id: a lane id, a `task` lane's label, or a session or root that is no lane.
    pub(super) fn owner_receives(&self, owner: &str) -> bool {
        let orch = self.orch.borrow();
        if orch.held(owner) { return true; }
        if let Some(row) = orch.lane_or_archived(owner) { return row.state == LaneState::Running; }
        let mut named = orch.known_rows().filter(|row| row.session.is_some() && row.label.as_deref() == Some(owner)).peekable();
        named.peek().is_none() || named.any(|row| row.state == LaneState::Running || orch.held(&row.id))
    }
    /// Sends every held short batch now. The daemon calls it as it stops, when the flush timers
    /// would be dropped with the local task set.
    pub fn flush_short_batches(&self) {
        for requested in std::mem::take(&mut *self.short_batches.borrow_mut()) {
            let recipient = self.batch_recipient(&requested);
            let lanes = batch_lanes(&requested);
            let sent = send_batch(requested, recipient);
            self.mark_batch_sent(sent, &lanes);
        }
    }

    /// Sends the held short batch `id`, if it is still held. The send runs on the blocking pool.
    pub(super) async fn flush_short_batch(&self, id: u64) {
        let batch = { let mut held = self.short_batches.borrow_mut(); held.iter().position(|batch| batch.id == id).map(|index| held.remove(index)) };
        let Some(batch) = batch else { return };
        let recipient = self.batch_recipient(&batch);
        let lanes = batch_lanes(&batch);
        // An empty batch counts as owed to the recipient until the send has ended, so its hold does not end
        // before the report is in its inbox. No report joins it: no settle falls in its second.
        self.short_batches.borrow_mut().push(ShortBatch { id, second: u64::MAX, hub: Arc::clone(&batch.hub), owner: recipient.clone(), scheduled_reviewer: false, entries: Vec::new() });
        let sent = tokio::task::spawn_blocking(move || send_batch(batch, recipient))
            .await
            .unwrap_or_else(|error| {
                eprintln!("frank-daemon: report batch send task failed: {error}");
                false
            });
        self.short_batches.borrow_mut().retain(|batch| batch.id != id);
        self.mark_batch_sent(sent, &lanes);
    }

    fn mark_batch_sent(&self, sent: bool, lanes: &[String]) {
        if sent {
            let mut orch = self.orch.borrow_mut();
            for lane in lanes {
                orch.mail_sent(lane);
            }
        }
    }

    fn batch_recipient(&self, batch: &ShortBatch) -> String {
        let root = batch.hub.root();
        if batch.owner == root || self.owner_receives(&batch.owner) { return batch.owner.clone(); }
        let Some(first) = batch.entries.first().filter(|_| batch.scheduled_reviewer) else { return root };
        let head = self.orch.borrow().lane(&first.lane).map_or_else(String::new, |r| r.review_head.clone());
        match self.orch.borrow().review_owner(&head) {
            Some(found) if found != first.agent && batch.hub.agent(&found).is_some() && self.owner_receives(&found) => found,
            _ => root,
        }
    }

    /// Cancel a lane and every lane under it. A lane running in this process ends through its
    /// own token; a lane the daemon no longer owns is ended in the orch core. Each lane's error
    /// names `reason`, who cancelled it.
    pub fn cancel(
        self: &Rc<Self>,
        lane: &str,
        reason: &str,
        session: Option<&str>,
    ) -> Result<(), String> {
        // A refused cancel must leave the lane whole, so the refusal comes before any hold or outage is freed.
        if let Some(refusal) = self.orch.borrow().owner_refusal(lane, session) {
            return Err(refusal);
        }
        // A hold is freed before the tree cascade: its lane has no running run of its own, but
        // its children still run and would otherwise wake the cancelled lane again with their
        // cancelled results.
        let hold_state = {
            let mut live = self.live.borrow_mut();
            live.get_mut(lane)
                .filter(|lane_live| lane_live.held)
                .map(|lane_live| {
                    lane_live.held = false;
                    self.orch.borrow_mut().set_hold(lane, false);
                    (lane_live.chat.clone(), lane_live.hold.take())
                })
        };
        // A lane an outage holds for its revive is failed with no run: cancelling it takes it out of the
        // outage, so the revive never fires.
        let parked = self.outage.forget(lane);
        let stopped = self.orch.borrow_mut().cancel(lane, reason, session)?;
        // A lane the sampler holds in SIGSTOP is resumed here, so a cancel is never left frozen and
        // the lane's throttle mark clears with it. `stopped` holds the lane and every lane under it.
        self.release_throttle(lane);
        for id in &stopped {
            self.release_throttle(id);
            // A cancelled lane leaves the resume queue now, and its transcript is free to open.
            if self.resume_queue.borrow_mut().remove(id).is_some() {
                // It worked before the restart, and no turn will end it now.
                self.record_job_labels(id, None);
            }
            self.launch_holds.borrow_mut().remove(id);
            // A lane with no task yet settles nowhere else.
            self.forget_queued(id);
        }
        // Orch::cancel settles these lanes without LaneSettle, so their claims are released here.
        for stopped_lane in &stopped {
            crate::lanes::settle::release_claims(stopped_lane);
        }
        if parked {
            self.orch.borrow_mut().cancel_parked(lane, reason);
            let outcome = crate::orch::LaneOutcome::Cancelled(reason.to_owned());
            let search = self.settings.get::<frank_settings::session_search::SessionSearchSettings>().clone();
            let cancelled = crate::lanes::settle::settle_reason(&outcome);
            crate::slow_step::spawn_named("control_record_ended_facts", crate::lanes::settle::record_ended_facts(self.agent_dir.clone(), search, lane.to_owned(), cancelled));
            self.record_job_labels(lane, None);
        }
        if let Some((chat, hold)) = hold_state {
            if let Some(chat) = &chat {
                chat.cancel_children();
            }
            if let Some(hold) = hold {
                if let Some(mail) = hold.mail {
                    mail.hub.close_agent(&mail.agent);
                }
                // The children share this worktree: it is retired once the last of them has stopped.
                let child_reap_poll = Duration::from_millis(
                    self.settings()
                        .get::<LanesSettings>()
                        .child_reap_poll_ms
                        .max(1),
                );
                let settle = crate::lane_workspace::Settle::of(
                    self.settings().get::<LanesSettings>(),
                );
                let running = chat.clone();
                let lane_name = lane.to_owned();
                let runtime = Rc::clone(self);
                crate::slow_step::spawn_named("control_cancel_hold_reap", async move {
                    if let Some(chat) = running {
                        loop {
                            let live_ids: Vec<String> =
                                runtime.live.borrow().keys().cloned().collect();
                            let busy =
                                children_busy(&runtime.orch.borrow(), &lane_name, &chat, &live_ids);
                            if !busy {
                                break;
                            }
                            tokio::time::sleep(child_reap_poll).await;
                        }
                    }
                    // The hold task may already have exited, taking its sweep with it; stop the
                    // lane's processes here, before the workspace they stand in is retired.
                    let grace = Duration::from_millis(
                        runtime
                            .settings()
                            .get::<frank_settings::bash::BashSettings>()
                            .kill_grace_ms,
                    );
                    sweep_lane(runtime.lane_scope(), lane_name.clone(), grace).await;
                    let (mut workspace, saved, saved_on_wip, save_failed) = match hold.workspace {
                        Some(workspace) => {
                            commit_leftovers_off_loop(&lane_name, workspace, settle).await
                        }
                        None => (None, None, false, None),
                    };
                    if let Some(commit) = &saved {
                        runtime.note_saved(&lane_name, commit, saved_on_wip);
                    }
                    if let Some(error) = &save_failed {
                        runtime.note_save_failed(&lane_name, error);
                    }
                    crate::lanes::settle::keep_if_revivable(
                        &runtime.orch.borrow(),
                        &lane_name,
                        workspace.as_mut(),
                        &runtime
                            .settings()
                            .get::<frank_settings::gate::GateSettings>()
                            .scratch_root,
                    );
                    drop(workspace);
                });
            }
            let chat = chat.clone();
            let teardown_lane = lane.to_owned();
            crate::slow_step::spawn_named("control_cancel_session_close", async move {
                if let Some(chat) = chat {
                    // The memory pass this teardown starts reads the lane id, so it is held until the teardown ends.
                    let _lane_id = chat.lane_id_scope(&teardown_lane);
                    chat.session_end().await;
                    chat.release().await;
                    chat.spawn_close_memory();
                }
            });
            self.orch.borrow_mut().set_hold(lane, false);
            let ended = self.live.borrow_mut().remove(lane);
            if let Some(live) = ended {
                self.release_lane_host(&live);
            }
        } else if stopped.is_empty() && !parked {
            return Err(self.not_running(lane));
        }
        if stopped.is_empty() {
            return Ok(());
        }
        let tokens: Vec<CancellationToken> = {
            let live = self.live.borrow();
            stopped
                .iter()
                .filter_map(|id| live.get(id).map(|lane| lane.cancel.clone()))
                .collect()
        };
        for token in tokens {
            token.cancel();
        }
        for id in &stopped {
            self.cancel_remote(id);
        }
        Ok(())
    }

    /// The reason `cancel` settled `lane` with: the error of the row it wrote before it fired the lane's
    /// token, so the run that observes the token reads the reason its cancel named.
    pub(super) fn cancelled_reason(&self, lane: &str) -> String {
        self.orch
            .borrow()
            .lane(lane)
            .and_then(|row| row.error.clone())
            .unwrap_or_default()
    }

    /// Steer a running lane with `text`, for a caller with no lane behind it (an operator's command,
    /// an inbox answer, a root chat): a notice that the steer was lost goes to the project's root.
    pub fn send(self: &Rc<Self>, lane: &str, text: &str) -> Result<(), String> {
        self.send_from(None, lane, text)
    }

    /// Whether a message to `lane` could be delivered now, judged without sending or changing any
    /// queue. `Some(true)` means it could, `Some(false)` that the lane definitively cannot take one
    /// (ended, archived, or a settled roster row), and `None` that the answer is transient or
    /// unknown (paused daemon, a hold whose worktree is being rebuilt, still admitting or starting
    /// remotely, a roster row still `Running` with no live entry yet, which may revive, or a row
    /// absent or in an unknown state, never read as terminal from absence alone). Mirrors
    /// `send_from`'s order: pause, remote mirror, live entry and hold, then admission and roster
    /// state.
    pub(crate) fn answer_reachable_now(&self, lane: &str) -> Option<bool> {
        if pause_refusal(&self.daemon_dir).is_some() {
            return None;
        }
        if let Some(remote) = self.remote_of(lane) {
            return if remote.ended {
                Some(false)
            } else if remote.row.lane.is_none() {
                None
            } else {
                Some(true)
            };
        }
        {
            let live = self.live.borrow();
            if let Some(lane_live) = live.get(lane) {
                // A `stopped` hold is not terminal: the hold task sets it while it rebuilds the
                // lane's worktree and clears it before waking the lane, so a message refused now
                // may be taken once the rebuild ends.
                if lane_live
                    .hold
                    .as_ref()
                    .is_some_and(|hold| hold.stopped)
                {
                    return None;
                }
                // Chat, pre-chat pending, or a held lane `send_from` wakes.
                return Some(true);
            }
        }
        if self.admitting.borrow().contains_key(lane) {
            return None;
        }
        let orch = self.orch.borrow();
        match orch.lane_or_archived(lane) {
            Some(row) if row.state.is_settled() => Some(false),
            // A running, unfinished or unknown row may still revive or resume; its absence from the
            // roster is not authoritative terminal state, especially during a restart.
            _ => None,
        }
    }

    /// Steer a running lane with `text` as the lane `sender`, or with no lane behind it.
    pub(super) fn send_from(
        self: &Rc<Self>,
        sender: Option<&str>,
        lane: &str,
        text: &str,
    ) -> Result<(), String> {
        self.send_from_recorded(sender, lane, text).map(|_| ())
    }

    /// Steer a running lane like [`Self::send`] and wait until the steer is recorded in the lane's
    /// session transcript, so a caller told the message was sent keeps it across a daemon kill. A
    /// lane whose chat is not built yet has no transcript to record in: its steer stays in memory
    /// as before, and the wait is only what the lane row's save already was.
    pub async fn send_acked(self: &Rc<Self>, lane: &str, text: &str) -> Result<(), String> {
        let Some((chat, record_error)) = self.send_from_recorded(None, lane, text)? else {
            return Ok(());
        };
        if let Some(error) = record_error {
            return Err(format!("the steer to {lane}: {error}"));
        }
        if !frank_session::session::store::transcript_written().await {
            return Err(format!(
                "the steer to {lane} is queued, but its transcript record was not written"
            ));
        }
        match chat.transcript_write_error() {
            Some(error) => Err(format!(
                "the steer to {lane} is queued, but its transcript record failed: {error}"
            )),
            None => Ok(()),
        }
    }

    /// [`Self::send_from`], returning the lane's chat when the steer went into it, so its transcript
    /// record is the one a caller waits for, and the record's failure when the steer was queued but
    /// its record was not written. Queue admission alone decides the result of the synchronous
    /// send: a steer the chat accepted stays queued, and only the acknowledgement that waits on
    /// the record (`send_acked`) reports a record failure to its caller.
    fn send_from_recorded(
        self: &Rc<Self>,
        sender: Option<&str>,
        lane: &str,
        text: &str,
    ) -> Result<Option<(Rc<Chat>, Option<String>)>, String> {
        if let Some(refusal) = pause_refusal(&self.daemon_dir) {
            return Err(refusal);
        }
        if let Some(sent) = self.forward_send(sender, lane, text) {
            return sent.map(|()| None);
        }
        // `None`: the text goes to the lane. `Some(true)`: a cancelled or failed hold, or a lane whose turn is
        // over while its run still settles or records a restart survivor's result: no turn reads the text, so
        // it is refused. `Some(false)`: held, to be woken.
        let hold = {
            let live = self.live.borrow();
            live.get(lane).and_then(|lane_live| {
                let stopped = lane_live.hold.as_ref().is_some_and(|hold| hold.stopped);
                (lane_live.held || stopped).then_some(stopped)
            })
        };
        match hold {
            Some(true) => {
                let error = self.not_running(lane);
                self.note_send(lane, text, &Err(error.clone()));
                return Err(error);
            }
            // A wake runs before the text is queued, so a wake the daemon cannot start is the send's
            // error and the sender is not told a text was delivered that sits in no reader's buffer.
            Some(false) => {
                self.wake_lane(lane)?;
            }
            None => {}
        }
        let sent = {
            let mut live = self.live.borrow_mut();
            match live.get_mut(lane) {
                Some(lane_live) => {
                    if let Some(chat) = &lane_live.chat {
                        // The steer's transcript record is what makes the send durable: a resumed
                        // lane re-queues what the record lists and the transcript lacks.
                        chat.steer(text)
                            .map_err(|refused| refused.to_string())
                            .map(|_| {
                                let record_error = chat.record_queued_steers().err().map(|error| {
                                    format!("the steer is queued, but its transcript record failed: {error}")
                                });
                                if let Some(error) = &record_error {
                                    eprintln!("frank-daemon: lane {lane}: {error}");
                                }
                                Some((Rc::clone(chat), record_error))
                            })
                    } else {
                        self.pre_chat_steer(&lane_live.steer_host, text)
                            .and_then(|queued| {
                                let queued_bytes = lane_live
                                    .pending
                                    .iter()
                                    .map(|t| SteerCaps::text_bytes(t))
                                    .sum();
                                self.steer_caps
                                    .admit_into(
                                        lane_live.pending.len(),
                                        queued_bytes,
                                        0,
                                        SteerCaps::text_bytes(&queued),
                                        0,
                                    )
                                    .map(|()| lane_live.pending.push(queued))
                                    .map_err(|refused| refused.to_string())
                            })
                            .map(|()| None)
                    }
                }
                None => Err(self.not_live(lane)),
            }
        };
        self.note_send(lane, text, &sent.as_ref().map(|_| ()).map_err(Clone::clone));
        sent
    }

    /// The refusal of a change that needs the lane's chat, when this daemon holds none. A mirror whose
    /// machine has not ended the lane names that machine while the row is unsettled here or holds the
    /// machine's lane id. A settled mirror with no id gets the refusal of a lane not running.
    fn no_chat(&self, lane: &str) -> String {
        let machine = self.orch.borrow().lane(lane).and_then(|row| {
            let remote = row.remote.as_ref().filter(|remote| {
                !remote.ended && (!row.state.is_settled() || remote.row.lane.is_some())
            })?;
            Some(remote.row.machine.clone())
        });
        match machine {
            Some(machine) => format!(
                "lane {lane} runs on {machine}, not on this machine; make the change on {machine}"
            ),
            None => self.not_live(lane),
        }
    }

    /// Amends the brief of a running lane's child: its chat replaces the `heading` section with `text`.
    /// A lane whose chat is not up yet has no session to amend, so it is refused like a lane not running,
    /// and a lane another machine runs is refused with that machine's name.
    pub fn amend(self: &Rc<Self>, lane: &str, heading: &str, text: &str) -> Result<String, String> {
        if let Some(refusal) = pause_refusal(&self.daemon_dir) {
            return Err(refusal);
        }
        let live = self.live.borrow();
        match live.get(lane).and_then(|lane_live| lane_live.chat.as_ref()) {
            Some(chat) => chat
                .amend_brief(heading, text)
                .map(|_| format!("Amended {heading} of {lane}")),
            None => Err(self.no_chat(lane)),
        }
    }

    /// Moves a lane to `model`, at any provider, and to `thinking` when one is named, without stopping it: its
    /// next model request goes to the new row, with the conversation it has. A lane still waiting to start, or
    /// paused on an outage, is moved by [`Self::move_waiting`]. An unknown model, a lane that has ended and a
    /// level the model does not offer are refused before anything changes. The row is pinned first, so a resume
    /// after a crash between the write and the switch runs the new model; a switch the live chat
    /// refuses undoes that pin, restoring the row it overwrote, so a refused swap leaves the lane
    /// exactly as it was. Asking for the model and level the lane already runs changes nothing.
    /// Returns the lane's row after the switch.
    pub async fn set_model(
        self: &Rc<Self>,
        lane: &str,
        model: &str,
        thinking: Option<ThinkingLevel>,
        role_off: Option<&str>,
    ) -> Result<LaneRow, String> {
        if let Some(refusal) = pause_refusal(&self.daemon_dir) {
            return Err(refusal);
        }
        let chat = match self.moving_chat(lane) {
            Some(chat) => chat,
            None => {
                let generation = self.live_generation().await?;
                // The chat can come up during that read.
                match self.moving_chat(lane) {
                    Some(chat) => chat,
                    None => {
                        self.move_waiting(lane, &generation, model, thinking)?;
                        return self.row(lane).await.ok_or_else(|| self.not_running(lane));
                    }
                }
            }
        };
        let model = match role_off {
            Some(off) => self.seat_entry_on(lane, model, off).await?,
            None => model.to_owned(),
        };
        let (selector, _, allowed) = chat
            .model_levels(&model)
            .map_err(|error| format!("{error:#}"))?;
        level_allowed(&selector, &allowed, thinking)?;
        let (from, to) = self
            .switch_model(lane, &chat, &model, thinking, role_off.is_none())
            .await?;
        if from != to {
            chat.log_manual_swap(&from, &to);
            // The operator's pick ends stepping.
            if let Some(live) = self.live.borrow_mut().get_mut(lane) {
                live.step = None;
            }
            chat.set_outage_wait(self.step_outage_wait(lane));
            chat.set_step_models(self.step_pair(lane));
        }
        self.row(lane).await.ok_or_else(|| self.not_running(lane))
    }

    /// The chat a move of `lane` switches. `None` for a lane with no chat yet, and for one paused on an outage,
    /// whose old chat runs no more.
    fn moving_chat(&self, lane: &str) -> Option<Rc<Chat>> {
        if self.is_paused(lane) {
            return None;
        }
        self.live.borrow().get(lane)?.chat.clone()
    }

    /// The model a lane that follows its role moves to: the first entry of its seat's list whose provider is not
    /// `off`, as the catalog resolves it (a bare id or `@level` entry included). `default` is taken only when the
    /// list has no such entry. The lane's thinking level is its own, not the entry's `@level`.
    async fn seat_entry_on(self: &Rc<Self>, lane: &str, default: &str, off: &str) -> Result<String, String> {
        let Some(seat) = self.orch.borrow().lane(lane).map(|row| row.seat.clone()) else {
            return Ok(default.to_owned());
        };
        let generation = self.live_generation().await?;
        let disabled = generation.disabled_providers();
        let usable = Self::seat_models(&generation, &seat).into_iter().find_map(|entry| {
            let base = entry.split('@').next().unwrap_or(&entry);
            let row = generation.catalog.find(base).ok()?;
            let provider = row.model.provider.as_str();
            let switched_off = provider == off || disabled.iter().any(|switched| switched == provider);
            (!switched_off).then(|| row.model.key().to_string())
        });
        Ok(usable.unwrap_or_else(|| default.to_owned()))
    }

    /// Whether an outage holds `lane` for a revive.
    fn is_paused(&self, lane: &str) -> bool {
        self.outage.parked_ids().iter().any(|paused| paused == lane)
    }

    /// Moves a lane no chat serves. One that has not started takes the pinned model when it starts (`take_move`),
    /// here or, when its spawn is not sent yet, on the machine it is placed on.
    /// One paused on an outage of another provider is revived on the new model now.
    fn move_waiting(
        self: &Rc<Self>,
        lane: &str,
        generation: &Generation,
        model: &str,
        thinking: Option<ThinkingLevel>,
    ) -> Result<(), String> {
        let paused = self.is_paused(lane);
        if paused {
            self.orch.borrow_mut().restore(lane);
        }
        let saved = {
            let orch = self.orch.borrow();
            orch.lane(lane)
                .filter(|row| match &row.remote {
                    // Nothing was sent to its machine yet.
                    Some(remote) => {
                        row.state == LaneState::Running
                            && remote.row.lane.is_none()
                            && self.load_spawn(lane).is_none()
                    }
                    None => {
                        paused
                            || row.state == LaneState::Running
                            || self.live.borrow().get(lane).is_some_and(|live| live.held)
                    }
                })
                .map(|row| row.thinking.clone())
        };
        let Some(saved) = saved else {
            return Err(self.no_chat(lane));
        };
        let (selector, reasoning, allowed) = generation
            .model_levels(model)
            .map_err(|error| format!("{error:#}"))?;
        level_allowed(&selector, &allowed, thinking)?;
        let level = thinking.or_else(|| {
            saved
                .as_deref()
                .and_then(ThinkingLevel::from_name)
                .filter(|level| allowed.contains(level))
        });
        self.pin_lane(
            lane,
            &selector,
            level.filter(|_| reasoning).map(|level| level.name().to_owned()),
        );
        if let Some(live) = self.live.borrow_mut().get_mut(lane) {
            live.step = None;
        }
        self.lane_moved.notify_waiters();
        if let Some(pause) = self.outage.move_paused(lane, &selector, thinking) {
            let runtime = Rc::clone(self);
            crate::slow_step::spawn_named("revival_moved", async move {
                runtime.outage.batch_idle().await;
                runtime.outage.begin_batch();
                runtime.revive_in_order(vec![pause]).await;
                runtime.outage.end_batch();
            });
        }
        Ok(())
    }

    /// Pins the row of `lane` to `model` alone: a chain it carried leads back to the model it leaves.
    fn pin_lane(&self, lane: &str, model: &str, thinking: Option<String>) {
        let mut orch = self.orch.borrow_mut();
        orch.pin_model(lane, model.to_owned(), thinking);
        if orch.lane(lane).is_some_and(|row| !row.chain.is_empty()) {
            orch.amend_row(lane, |row| row.chain.clear());
        }
    }

    /// The one switch of a live lane's model. Returns the model it ran and the one it runs now,
    /// equal when nothing changed. `pin` also makes `model` the one the lane resumes with.
    pub(super) async fn switch_model(
        self: &Rc<Self>,
        lane: &str,
        chat: &Chat,
        model: &str,
        thinking: Option<ThinkingLevel>,
        pin: bool,
    ) -> Result<(String, String), String> {
        let (selector, reasoning, _) = chat
            .model_levels(model)
            .map_err(|error| format!("{error:#}"))?;
        let current = format!("{}/{}", chat.provider(), chat.model_id());
        if current == selector && thinking.is_none_or(|level| level == chat.thinking().1) {
            return Ok((selector.clone(), selector));
        }
        let level = thinking.unwrap_or_else(|| chat.thinking().1);
        // The row about to be overwritten, restored when the live chat refuses the switch, so a
        // refused swap leaves the lane row exactly as it was.
        let previous = {
            let orch = self.orch.borrow();
            orch.lane(lane).map(|row| {
                (
                    row.launch_model.clone(),
                    row.chain.clone(),
                    row.model.clone(),
                    row.thinking.clone(),
                )
            })
        };
        let row_level = reasoning.then(|| level.name().to_owned());
        if pin {
            self.pin_lane(lane, &selector, row_level);
        } else {
            let mut orch = self.orch.borrow_mut();
            orch.unpin_model(lane, selector.clone());
            orch.set_thinking(lane, row_level);
        }
        let from = chat.serving_model();
        let swapped: Result<(), String> = async {
            chat.set_model(&selector)
                .await
                .map_err(|error| format!("{error:#}"))?;
            if let Some(level) = thinking {
                chat.set_thinking_level(level)
                    .map_err(|error| format!("{error:#}"))?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = swapped {
            if let Some((launch_model, chain, model, prev_thinking)) = previous {
                self.orch.borrow_mut().restore_pin(
                    lane,
                    launch_model,
                    chain,
                    model,
                    prev_thinking,
                );
            }
            return Err(error);
        }
        self.lane_moved.notify_waiters();
        self.orch
            .borrow_mut()
            .set_thinking(lane, effective_thinking(chat));
        Ok((from, selector))
    }

    /// The text a steer sent before the lane's chat exists queues: `text` expanded with the lane's own
    /// generation, the one its chat will expand with, so the bytes admitted are the bytes held.
    pub(super) fn pre_chat_steer(
        &self,
        host: &Option<(PathBuf, Option<String>, Option<bool>)>,
        text: &str,
    ) -> Result<String, String> {
        let Some((cwd, profile, trust)) = host else {
            return Ok(text.to_owned());
        };
        let shared = self
            .host_shared(cwd, profile.as_deref(), *trust)
            .map_err(|error| format!("{error:#}"))?;
        Ok(expand_steer(&shared.generation(), text).into_owned())
    }

    /// Notes a steer on the lane's project hub so the IRC tab shows it, delivered or failed. A lane on
    /// another machine has no cwd here, so it is noted on its mail's hub ([`Self::lane_mail_home`]). Nothing
    /// is noted when the lane has no row or no hub opens.
    pub(super) fn note_send(&self, lane: &str, text: &str, sent: &Result<(), String>) {
        let Some((cwd, source, parent)) = self.orch.borrow().lane(lane).map(|row| {
            (row.cwd.clone(), row.remote.as_ref().map(|remote| remote.source.clone()), row.parent.clone())
        }) else {
            return;
        };
        let Some(cwd) = cwd.or(source).map(|dir| self.lane_mail_home(lane, parent.as_deref(), &dir).0) else {
            return;
        };
        let Some(hub) = self.hub_for(&cwd) else {
            return;
        };
        let (delivered, reason) = match sent {
            Ok(()) => (true, None),
            Err(error) => (false, Some(error.clone())),
        };
        hub.note(&hub.root(), lane, text, delivered, reason);
    }

    /// Send `text` to the hub agent `to`, answering one receipt per recipient. A caller that names
    /// the lane it speaks as sends to that project's root as the lane, and every other target as the
    /// root agent, which is how a shell with no lane sends. A connection bound to a session passes
    /// its `cwd` and speaks on that project's hub. One bound to none passes the project its lane or
    /// directory belongs to, or `None` for the one project hub that holds `to`.
    /// `Ok(None)` when no hub searched holds `to`, so the caller can try a session of that name.
    /// A hub row that mirrors a lane another machine runs steers that lane on that machine instead of
    /// mailing the row.
    pub async fn send_mail(
        self: &Rc<Self>,
        cwd: Option<&Path>,
        from: Option<&str>,
        to: &str,
        text: &str,
        urgent: bool,
    ) -> Result<Option<Vec<frank_rpc::protocol::MsgReceipt>>, String> {
        let mut holders = self
            .mail_hubs(cwd)?
            .into_iter()
            .filter(|hub| hub.resolve(to).is_ok());
        let Some(hub) = holders.next() else {
            return Ok(None);
        };
        if holders.next().is_some() {
            return Err(format!(
                "{to} names an agent in more than one project; name it by its lane id"
            ));
        }
        let target = hub.resolve(to)?;
        // A lane's shell speaks to its project's root as the lane, so the send is not the root's own
        // message to itself. A `task` child's hub row is the id its task call gave it, not its lane id.
        let speaker = match from {
            Some(lane) if target == hub.root() => {
                let born = self.task_born.borrow().get(lane).cloned();
                born.into_iter()
                    .chain(std::iter::once(lane.to_owned()))
                    .find(|id| hub.resolve(id).is_ok())
                    .unwrap_or_else(|| hub.root())
            }
            _ => hub.root(),
        };
        let receipts = frank_tools_lanes::msg::send_or_steer(
            hub,
            &RuntimeSteer(Rc::clone(self)),
            &speaker,
            to,
            text,
            None,
            urgent,
        )
        .await?;
        Ok(Some(
            receipts
                .into_iter()
                .map(|receipt| frank_rpc::protocol::MsgReceipt {
                    to: receipt.to,
                    delivered: receipt.delivered,
                    reason: receipt.reason,
                })
                .collect(),
        ))
    }

    /// Whether `to` names a project's root chat: the alias `root` or the configured
    /// `msg.rootName`. Every hub this daemon opens takes its root name from this daemon's one
    /// settings object (policy.rs open_hub), so no held hub can have a different root name, and
    /// that name is the sender project's root. Every other name is looked for across every hub.
    pub fn names_a_root(&self, to: &str) -> bool {
        frank_tools_lanes::msg::names_root(to, &self.settings.get::<MsgSettings>().root_name)
    }

    /// Every hub agent this daemon holds, across its project hubs. Messaging off is the same
    /// error `send_mail` returns. The rows are the hub's own roster, sorted by id.
    pub async fn hub_agents(&self) -> Result<Vec<frank_rpc::protocol::AgentPresence>, String> {
        let hubs = self.mail_hubs(None)?;
        // A roster reads each agent's inbox file, so it runs on the blocking pool.
        let mut agents = tokio::task::spawn_blocking(move || {
            hubs.iter()
                .flat_map(|hub| hub.roster())
                .map(|row| frank_rpc::protocol::AgentPresence {
                    id: row.id,
                    name: row.name,
                    parent: row.parent,
                    seat: row.seat,
                    state: frank_tools_lanes::msg::presence::state_label(row.state).to_owned(),
                    doing: row.doing,
                    unread: row.unread,
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|error| format!("hub roster did not finish: {error}"))?;
        agents.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(agents)
    }

    /// The project directory a caller at `cwd`, speaking as `lane` when it names one, belongs to:
    /// the directory that holds the mail ([`Self::mail_home`]) of that lane while that directory
    /// exists, else of the lane whose worktree holds `cwd`, else the nearest directory this daemon already holds a hub for, which is the
    /// project containing it. A directory outside every project is refused, so a stray cwd never
    /// opens a hub of its own.
    pub fn project_of(&self, cwd: &Path, lane: Option<&str>) -> Result<PathBuf, String> {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        // The mail's directory is asked for before whether it exists: a lane whose own worktree is
        // gone still shares the hub of the lane above it.
        let home = |lane: &str| {
            let dir = self.orch.borrow().lane(lane)?.cwd.clone()?;
            Some(self.mail_home(Some(lane), &dir, None).0).filter(|home| home.is_dir())
        };
        if let Some(dir) = lane.and_then(home) {
            return Ok(dir);
        }
        if let Some(dir) = self
            .worktrees
            .borrow()
            .iter()
            .find(|(_, dir)| holds(dir, &cwd))
            .and_then(|(lane, _)| home(lane))
        {
            return Ok(dir);
        }
        let mut dir = cwd.as_path();
        loop {
            if self.project_hub(dir).is_some() {
                return Ok(dir.to_path_buf());
            }
            match dir.parent() {
                Some(parent) => dir = parent,
                None => break,
            }
        }
        Err(format!(
            "{} is not in a project: run frank msg from a project directory",
            cwd.display()
        ))
    }

    /// The hub this runtime already holds for the project at `dir`, without opening one.
    fn project_hub(&self, dir: &Path) -> Option<Arc<Hub>> {
        let hub_dir = hub_dir(&self.settings, &self.agent_dir, dir);
        msg::shared()
            .filter(|hub| hub.dir() == hub_dir.as_path())
            .or_else(|| self.hubs.borrow().get(&hub_dir).cloned())
    }

    /// The hub mail queued for the agent `id`, drained unless `peek`, as the wire form. `after` reads only
    /// envelopes with a seq greater than it. `Err` names an agent no project hub holds, or one more than one
    /// project hub holds.
    pub async fn read_mail(
        &self,
        id: &str,
        peek: bool,
        after: Option<u64>,
    ) -> Result<Vec<frank_rpc::protocol::MailMessage>, String> {
        if let Some(request) = id.strip_prefix(super::remote::PLACED_MAIL) {
            let dir = self.msg_dir();
            let limit = self.settings.get::<MsgSettings>().history_limit;
            let request = request.to_owned();
            // A lost job is an error, so the placing machine asks for the same bytes on its next poll.
            return super::lane_files::submit_acked(move || {
                Self::placed_mail_in(&dir, limit, &request)
            })
            .await
            .unwrap_or_else(|| Err("the lane files writer did not finish the read".to_owned()));
        }
        let hubs = self.mail_hubs(None)?;
        let mut holders = hubs
            .iter()
            .filter_map(|hub| hub.resolve(id).ok().map(|agent| (hub, agent)));
        let Some((hub, agent)) = holders.next() else {
            return Err(format!("unknown agent: {id}"));
        };
        if holders.next().is_some() {
            return Err(format!(
                "{id} names an agent in more than one project; name it by its lane id"
            ));
        }
        // A read past a cursor takes nothing, so it runs as a peek. A consuming read takes on the
        // blocking pool; a caller dropped during that await loses what it took.
        let envelopes = if peek || after.is_some() {
            hub.peek_inbox(&agent, after, None).await?
        } else {
            hub.drain_inbox(&agent, None, hub.config().history_limit).await?
        };
        Ok(envelopes
            .into_iter()
            .map(|envelope| frank_rpc::protocol::MailMessage {
                seq: envelope.seq,
                from: envelope.from,
                body: envelope.body,
                reply_to: envelope.reply_to,
                urgent: envelope.urgent,
                at: envelope.at,
                fanout: envelope.fanout,
            })
            .collect())
    }

    /// The hubs a message looks for its target in: the one of the project at `cwd`, else every
    /// project hub this daemon holds, the process-wide one included.
    pub(super) fn mail_hubs(&self, cwd: Option<&Path>) -> Result<Vec<Arc<Hub>>, String> {
        let unavailable = || "the message hub is not available for this project".to_owned();
        if !self.settings.get::<MsgSettings>().enabled {
            return Err(unavailable());
        }
        if let Some(cwd) = cwd {
            return self
                .hub_for(cwd)
                .map(|hub| vec![hub])
                .ok_or_else(unavailable);
        }
        let mut hubs: Vec<Arc<Hub>> = self.hubs.borrow().values().cloned().collect();
        if let Some(shared) = msg::shared()
            && !hubs.iter().any(|hub| hub.dir() == shared.dir())
        {
            hubs.push(shared);
        }
        Ok(hubs)
    }

    /// The hub traffic the IRC tab shows: every project hub's recent sends, oldest first, keeping the
    /// newest `msg.historyLimit`. A channel post is one entry per member under one id. Empty when
    /// messaging is off.
    pub fn irc_traffic(&self) -> Vec<IrcMessage> {
        let mut rows: Vec<IrcMessage> = self
            .mail_hubs(None)
            .unwrap_or_default()
            .iter()
            .flat_map(|hub| hub.recent())
            .collect();
        rows.sort_by(|a, b| (a.ts_ms, &a.id, &a.to).cmp(&(b.ts_ms, &b.id, &b.to)));
        rows.dedup_by(|a, b| a.id == b.id && a.to == b.to);
        let keep = self.settings.get::<MsgSettings>().history_limit;
        rows.split_off(rows.len().saturating_sub(keep))
    }

    /// Lanes running now and not suspended.
    pub fn lanes_in_flight(&self) -> usize {
        super::super::lanes_in_flight(&self.orch.borrow())
    }

    /// `panel.settledReportBytes`. The panel document keeps this many bytes of a settled lane's
    /// report. The lane row keeps the rest.
    pub fn settled_report_bytes(&self) -> usize {
        self.settings
            .get::<frank_settings::panel::PanelSettings>()
            .settled_report_bytes
    }
}

/// The daemon's steer of a hub row that mirrors a lane another machine runs.
struct RuntimeSteer(Rc<LaneRuntime>);

impl frank_tools_lanes::msg::PlacedSteer for RuntimeSteer {
    fn placed_remotely(&self, lane: &str) -> bool {
        self.0
            .orch
            .borrow()
            .lane(lane)
            .is_some_and(|row| row.remote.is_some())
    }

    fn steer(&self, lane: &str, text: &str) -> Result<(), String> {
        self.0.send(lane, text)
    }
}

/// Whether `dir` holds `cwd`, by their real paths.
fn holds(dir: &Path, cwd: &Path) -> bool {
    cwd.starts_with(dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()))
}

fn batch_lanes(batch: &ShortBatch) -> Vec<String> {
    batch.entries.iter().map(|entry| entry.lane.clone()).collect()
}
