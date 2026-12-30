use super::*;
use crate::lanes::runtime::events::{has_hub_tool, read_unpointed};
use crate::lanes::runtime::resume::mail_identity;
use crate::orch::registry::Lane;
use frank_tools_lanes::msg::{Envelope, PointerBlock, pointer_block};
use frank_tools_lanes::tools::task::undelivered;

/// The hub agent a hold takes mail as.
pub(in crate::lanes::runtime) struct Mailbox {
    hub: Arc<Hub>,
    agent: String,
}

impl Mailbox {
    pub(in crate::lanes::runtime) fn set_state(&self, state: AgentState) {
        self.hub.set_state(&self.agent, state);
    }

    /// The mail its chat was not pointed at. It reads the inbox and its position files.
    pub(in crate::lanes::runtime) fn unpointed(&self) -> Vec<Envelope> {
        self.hub.unpointed(&self.agent).unwrap_or_default()
    }

    /// `unpointed` on a blocking thread, for the hold's poll each `lanes.childReapPollMs`.
    pub(in crate::lanes::runtime) async fn unpointed_off_loop(&self) -> Vec<Envelope> {
        read_unpointed(&self.hub, &self.agent).await
    }
}

/// Clears a hold's `held` flag and its orch mark when the hold task ends by any path, a panic
/// included. Without it a task that panics leaves the flag set, and `frank update` and the idle exit
/// wait on a hold no task serves. It clears only the entry that still holds this chat, so a wake
/// that took the chat over (`converse`) or a teardown that removed the entry leaves nothing to clear.
/// It also leaves a successor's own hold alone: under a different hold id, `held` is that hold's
/// to clear.
pub(in crate::lanes::runtime) struct HoldClear {
    runtime: Rc<LaneRuntime>,
    lane: String,
    chat: std::rc::Weak<Chat>,
    /// The identity of the hold this guard was armed for: a successor's own hold carries a
    /// different id, and clearing `held` under it would strand that hold's task.
    id: u64,
    /// Cleared when a wake run takes the hold over: that run's `converse` clears `held` itself.
    pub(in crate::lanes::runtime) armed: bool,
}

impl HoldClear {
    pub(in crate::lanes::runtime) fn new(
        runtime: &Rc<LaneRuntime>,
        lane: &str,
        chat: &Rc<Chat>,
        id: u64,
    ) -> Self {
        Self {
            runtime: Rc::clone(runtime),
            lane: lane.to_owned(),
            chat: Rc::downgrade(chat),
            id,
            armed: true,
        }
    }
}

impl Drop for HoldClear {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // A chat that is gone has no entry to clear, so the upgrade fails rather than comparing an
        // address that a new chat could reuse.
        let Some(chat) = self.chat.upgrade() else {
            return;
        };
        // A panic that unwinds while the live map is borrowed leaves the borrow to the unwind, so a
        // failed borrow is skipped rather than aborting the process.
        let Ok(mut live) = self.runtime.live.try_borrow_mut() else {
            return;
        };
        let Some(entry) = live.get_mut(&self.lane) else {
            return;
        };
        let holds_ours = entry
            .chat
            .as_ref()
            .is_some_and(|held| Rc::ptr_eq(held, &chat));
        if entry.held
            && holds_ours
            && entry
                .hold
                .as_ref()
                .is_none_or(|hold| hold.id == self.id)
        {
            entry.held = false;
            self.runtime.orch.borrow_mut().set_hold(&self.lane, false);
        }
    }
}

impl LaneRuntime {
    /// Whether the lane still holds children: its chat has children running or completions
    /// pending, or a descendant run is still in this process. A settle reads it at two points, so
    /// this one predicate keeps those reads the same.
    pub(in crate::lanes::runtime) fn holding_children(&self, lane: &str, lane_chat: &Option<Rc<Chat>>) -> bool {
        lane_chat.as_ref().is_some_and(|chat| {
            if chat.running_children() > 0 || chat.pending_completions() > 0 {
                return true;
            }
            let orch = self.orch.borrow();
            let live = self.live.borrow();
            !live.is_empty() && descendants_in_live(&orch, |id| live.contains_key(id), lane)
        })
    }

    /// `send` wakes every hold but a cancelled or failed one, so the hold's hub agent takes mail on the
    /// same terms: set here, over a refusal made while the turn was still ending. Returns where the hold
    /// reads its mail, or `None` when nothing will read it.
    pub(in crate::lanes::runtime) fn open_hold_mail(&self, mail: Option<&LaneMail>, stopped: bool) -> Option<Mailbox> {
        let mail = mail?;
        let state = if stopped { AgentState::Finishing } else { AgentState::Running };
        mail.hub.set_state(&mail.agent, state);
        (!stopped).then(|| Mailbox { hub: Arc::clone(&mail.hub), agent: mail.agent.clone() })
    }

    /// Whether a lane holds hub mail its chat has not seen yet, or a short report still being sent to it:
    /// a child can post its report to the parent's hub inbox during the parent's turn, so the turn's end
    /// must hold for that mail even when no child still runs. Mail a `hub inbox` read or a hold pointed at
    /// is no longer unpointed, so it never wakes the lane twice.
    pub(in crate::lanes::runtime) async fn mail_waiting(&self, mail: Option<&LaneMail>) -> bool {
        match mail {
            Some(mail) => {
                !read_unpointed(&mail.hub, &mail.agent).await.is_empty()
                    || self.short_batches.borrow().iter().any(|batch| {
                        batch.owner == mail.agent && Arc::ptr_eq(&batch.hub, &mail.hub)
                    })
            }
            None => false,
        }
    }

    /// Whether a short report to this mailbox is still held for its batch, or being sent.
    pub(in crate::lanes::runtime) fn report_batched(&self, mailbox: &Mailbox) -> bool {
        self.short_batches.borrow().iter().any(|batch| batch.owner == mailbox.agent)
    }

    /// For a hold no child result will wake: wakes the lane for hub mail it was not pointed at (`mail`), else
    /// for text queued on its chat that no turn took. A `send` made while the turn settled queued such text and
    /// woke nothing. A wake run takes queued text before its first request, so one text wakes the lane once.
    /// A lane without the `hub` tool is not pointed at mail: the mail itself is queued, and wakes it as
    /// queued text does. Answers as `wake_for_mail` does.
    pub(in crate::lanes::runtime) fn wake_for_unread(
        self: &Rc<Self>,
        lane: &str,
        chat: &Chat,
        mail: Option<(&Mailbox, &[Envelope])>,
    ) -> Option<bool> {
        match mail {
            Some((mailbox, unread)) if has_hub_tool(chat) => {
                if let Some(woke) = self.wake_for_mail(lane, chat, mailbox, unread) {
                    return Some(woke);
                }
            }
            Some((_, unread)) if !unread.is_empty() => self.deliver_mail(lane, chat),
            _ => {}
        }
        if chat.queued_texts().0.is_empty() {
            return None;
        }
        Some(match self.wake_lane(lane) {
            Ok(()) => true,
            Err(error) => {
                eprintln!("frank-daemon: lane {lane} steer wake not started: {error}");
                false
            }
        })
    }

    /// For a hold no child result will wake: wakes the lane for mail it was not pointed at, as a steer
    /// would, and points it at that mail. `None`: no such mail. `Some(true)`: the wake run took the hold
    /// over. `Some(false)`: the wake did not start.
    pub(in crate::lanes::runtime) fn wake_for_mail(
        self: &Rc<Self>,
        lane: &str,
        chat: &Chat,
        mailbox: &Mailbox,
        unread: &[Envelope],
    ) -> Option<bool> {
        let msg = self.settings.get::<MsgSettings>();
        let block = pointer_block(unread, msg.pointer_excerpt_chars, msg.pointer_max_bytes)?;
        if let Err(error) = self.wake_lane(lane) {
            eprintln!("frank-daemon: lane {lane} mail wake not started: {error}");
            return Some(false);
        }
        // The wake run starts only once this task yields, so the pointer is queued before its turn.
        queue_pointer(lane, chat, &mailbox.hub, &mailbox.agent, &block);
        Some(true)
    }

    /// For the wake run of a lane held again after a restart, whose chat did not exist when the wake started:
    /// shows it the mail it was not pointed at, as a hold's wake does.
    pub(in crate::lanes::runtime) async fn point_at_mail(&self, lane: &str, chat: &Chat, hub: &Arc<Hub>, agent: &str) {
        if !has_hub_tool(chat) {
            return self.deliver_mail_off_loop(lane, chat).await;
        }
        let unread = read_unpointed(hub, agent).await;
        let msg = self.settings.get::<MsgSettings>();
        if let Some(block) = pointer_block(&unread, msg.pointer_excerpt_chars, msg.pointer_max_bytes) {
            queue_pointer(lane, chat, hub, agent, &block);
        }
    }

    /// Sends a short report from `agent` that still waits for its second to end, and waits out a batch being
    /// sent: an agent closed before that send would have its report dropped, and a second report in the same
    /// batch would list one lane twice.
    pub(in crate::lanes::runtime) async fn send_waiting_reports(self: &Rc<Self>, agent: &str) {
        loop {
            let (waiting, sending) = {
                let batches = self.short_batches.borrow();
                let waiting = batches
                    .iter()
                    .find(|batch| batch.entries.iter().any(|entry| entry.agent == agent))
                    .map(|batch| batch.id);
                // The placeholder a batch leaves while its send is on the blocking pool.
                (waiting, batches.iter().any(|batch| batch.second == u64::MAX))
            };
            match waiting {
                Some(id) => self.flush_short_batch(id).await,
                None if sending => tokio::task::yield_now().await,
                None => return,
            }
        }
    }

    /// Whether a result is owed: one of the lanes `children`, those the ledger has no delivery for, is no
    /// longer running. The roster and the archive are in memory.
    fn child_result_owed(&self, children: &[String]) -> bool {
        let orch = self.orch.borrow();
        children
            .iter()
            .any(|lane| orch.lane_or_archived(lane).is_some_and(|child| child.state != LaneState::Running))
    }

    /// Holds again a lane that was held for its children when the daemon stopped. It has no chat until it
    /// wakes: mail for it, or a child's result it is owed once no descendant runs, starts a run on its saved
    /// session. The hold ends when no descendant runs and neither waits. A paused daemon starts no wake and
    /// keeps the hold. A lane whose worktree cannot be checked out again is not woken and the hold ends.
    pub(in crate::lanes::runtime) fn hold_after_restart(self: &Rc<Self>, row: &Lane) {
        let Some(cwd) = row.cwd.clone() else { return };
        let (agent, parent) = mail_identity(row);
        if let Some(agent) = &agent {
            self.task_born.borrow_mut().insert(row.id.clone(), agent.clone());
        }
        let Some(mail) = self
            .mail_for(&row.id, &row.seat, row.model.as_deref(), &cwd, agent, parent, "")
            .map(|mail| Self::report_sink(mail, row.report_to.as_deref()))
        else {
            return;
        };
        let mailbox = Mailbox { hub: Arc::clone(&mail.hub), agent: mail.agent.clone() };
        let hold_id = self.next_hold.get();
        self.next_hold.set(hold_id.wrapping_add(1));
        let (report, _) = watch::channel::<Option<LaneReport>>(None);
        let cancelled_report = CancelledReport {
            runtime: Rc::clone(self),
            lane: row.id.clone(),
            sender: report.clone(),
            report: None,
        };
        self.live.borrow_mut().insert(
            row.id.clone(),
            Live {
                cancel: CancellationToken::new(),
                chat: None,
                pending: Vec::new(),
                steer_host: Some((cwd, row.profile.clone(), row.trust)),
                report,
                held: true,
                hold: Some(Hold { id: hold_id, mail: Some(mail), workspace: None, stopped: false }),
                step: None,
            },
        );
        self.orch.borrow_mut().set_hold(&row.id, true);
        let runtime = Rc::clone(self);
        let row = row.clone();
        let lane = row.id.clone();
        crate::slow_step::spawn_named("turn_restart_hold", async move {
            let mut cancelled_report = cancelled_report;
            let poll = Duration::from_millis(
                runtime.settings().get::<LanesSettings>().child_reap_poll_ms.max(1),
            );
            // A wake or a cancel takes the hold out of the entry.
            let owns_hold = || {
                runtime.live.borrow().get(&lane).is_some_and(|live| {
                    live.held && live.hold.as_ref().is_some_and(|hold| hold.id == hold_id)
                })
            };
            // The restart dropped the lane's counts. The result it yielded is delivered already, so its wake
            // run carries it and is not nudged for another.
            if let Ok(report) = runtime.ended_with_session(&lane).await {
                if report.data.is_some() && owns_hold() {
                    let mut counts = runtime.counts.borrow_mut();
                    let counts = counts.entry(lane.clone()).or_default();
                    counts.submitted.clone_from(&report.data);
                    counts.data.clone_from(&report.data);
                    counts.settled_output.clone_from(&report.output);
                }
                cancelled_report.report = Some(report);
            }
            let mut refused = false;
            // Kept over a poll: a wake refused after the checkout still tells its run of the new tree.
            let mut rebuilt = false;
            // The child lanes whose result the ledger owed when last read. No chat writes the ledger while the
            // hold waits, so it is read once, and again only after a descendant ran.
            let mut owed: Option<Vec<String>> = None;
            loop {
                tokio::time::sleep(poll).await;
                if !owns_hold() {
                    return;
                }
                let unread = mailbox.unpointed_off_loop().await;
                if !owns_hold() {
                    return;
                }
                if unread.is_empty() {
                    let busy = {
                        let orch = runtime.orch.borrow();
                        let live = runtime.live.borrow();
                        orch.children_of(&lane).iter().any(|child| child.state == LaneState::Running)
                            || descendants_in_live(&orch, |id| live.contains_key(id), &lane)
                    };
                    if busy {
                        owed = None;
                        continue;
                    }
                    if runtime.report_batched(&mailbox) {
                        continue;
                    }
                    if owed.is_none() {
                        let transcript = row.transcript.clone();
                        let read = tokio::task::spawn_blocking(move || transcript.map(|file| owed_children(&file)));
                        owed = Some(read.await.ok().flatten().unwrap_or_default());
                        // Everything looked at above may have changed during the read.
                        continue;
                    }
                    if !runtime.child_result_owed(owed.as_deref().unwrap_or_default()) {
                        // No more mail is taken; one last look finds what arrived before that.
                        mailbox.set_state(AgentState::Finishing);
                        if mailbox.unpointed().is_empty() {
                            break;
                        }
                        mailbox.set_state(AgentState::Running);
                        continue;
                    }
                }
                if crate::admission::pause_refusal(&runtime.daemon_dir).is_some() {
                    continue;
                }
                // A worktree that cannot be checked out again stays that way: the lane is not woken.
                // A send during the checkout would run in a half-written tree, so it is refused meanwhile.
                let refuse_sends = |refuse: bool| {
                    if let Some(hold) = runtime.live.borrow_mut().get_mut(&lane).and_then(|live| live.hold.as_mut())
                        && hold.id == hold_id
                    {
                        hold.stopped = refuse;
                    }
                };
                refuse_sends(true);
                let restored = runtime.restore_for_wake_off_loop(&row).await;
                refuse_sends(false);
                match restored {
                    Ok(restored) => rebuilt |= restored,
                    Err(reason) => {
                        if !owns_hold() {
                            return;
                        }
                        runtime.note_unwoken(&lane, &reason);
                        break;
                    }
                }
                // A wake or a cancel during the checkout took the hold, or the daemon was paused.
                if !owns_hold() {
                    return;
                }
                if crate::admission::pause_refusal(&runtime.daemon_dir).is_some() {
                    continue;
                }
                let Err(error) = runtime.wake_restored_lane(&lane, rebuilt) else {
                    return;
                };
                // Retried each poll, logged once.
                if !refused {
                    refused = true;
                    eprintln!("frank-daemon: lane {lane} wake not started: {error}");
                }
            }
            let report = runtime.ended_with_session(&lane).await;
            // A wake or a cancel during the read took the hold.
            if !owns_hold() {
                return;
            }
            if let Some(entry) = runtime.live.borrow().get(&lane)
                && let Ok(report) = report
            {
                entry.report.send_replace(Some(report));
            }
            let ended = runtime.live.borrow_mut().remove(&lane);
            if let Some(live) = ended {
                runtime.release_lane_host(&live);
            }
            runtime.orch.borrow_mut().set_hold(&lane, false);
            runtime.forget_queued(&lane);
            crate::inbox::reconcile_lane(&runtime, &lane).await;
            runtime.send_waiting_reports(&mailbox.agent).await;
            mailbox.hub.close_agent(&mailbox.agent);
            runtime.drop_unheld_tokens();
        });
    }
}

/// The child lanes whose result the children ledger of the session `transcript` still owes it. The `task`
/// call that would have collected it died with the daemon, and a chat built on the session reads the child
/// back, so only a wake delivers it. It reads the ledger, the lanes archive for a revived child and the
/// session, so it runs on a blocking thread.
fn owed_children(transcript: &Path) -> Vec<String> {
    let ledger = frank_archive::child_ledger::read(&transcript.with_extension(""));
    if ledger.is_empty() {
        return Vec::new();
    }
    let journal = SessionManager::open_read_only(transcript).ok();
    undelivered(ledger, journal.as_ref())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| entry.lane)
        .collect()
}

/// The report of a lane on a restart hold, for the followers already waiting when a cancel removes its
/// entry: sent when the hold task ends, unless a wake keeps the entry, whose run sends its own.
struct CancelledReport {
    runtime: Rc<LaneRuntime>,
    lane: String,
    sender: watch::Sender<Option<LaneReport>>,
    report: Option<LaneReport>,
}

impl Drop for CancelledReport {
    fn drop(&mut self) {
        let Some(report) = self.report.take() else {
            return;
        };
        // A failed borrow is skipped, so a panic unwind cannot abort; dropping the sender then ends the waits.
        let Ok(live) = self.runtime.live.try_borrow() else {
            return;
        };
        if live.get(&self.lane).is_some_and(|entry| entry.report.same_channel(&self.sender)) {
            return;
        }
        drop(live);
        self.sender.send_if_modified(|value| {
            if value.is_some() {
                return false;
            }
            *value = Some(report);
            true
        });
    }
}

/// Queues the pointer to `block`'s mail on `chat` and marks that mail pointed.
fn queue_pointer(lane: &str, chat: &Chat, hub: &Arc<Hub>, agent: &str, block: &PointerBlock) {
    if let Err(refused) = chat.steer(&block.text) {
        eprintln!("frank-daemon: lane {lane} mail pointer not queued: {refused}");
    } else {
        hub.mark_pointed(agent, block.last_seq);
    }
}
