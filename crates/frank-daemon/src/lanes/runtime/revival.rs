//! Revive and outage handling: provider failures, queued revives, pauses and probes.

use super::*;
use frank_tools_lanes::tools::task::land::{
    PendingRework, mark_rework_started, pending_rework, take_pending_rework_round,
};

/// The error a scheduled run carries when its report opens with BLOCKED: the run failed, and is not restarted.
pub(super) const SCHEDULED_BLOCKED: &str = "scheduled run reported BLOCKED";

/// The model an automatic restart of a lane goes on with: `ran_on`, or the model at another provider that a
/// fallback took the lane to and that answered it, since only a chosen move leaves the provider of its replies.
async fn restart_model(ran_on: String, transcript: Option<PathBuf>) -> String {
    let answered = match transcript {
        Some(path) => tokio::task::spawn_blocking(move || {
            Chat::answering_model(&SessionManager::open_read_only(&path).ok()?)
        })
        .await
        .ok()
        .flatten(),
        None => None,
    };
    answered
        .filter(|model| outage::provider_of_model(model) != outage::provider_of_model(&ran_on))
        .unwrap_or(ran_on)
}

impl LaneRuntime {
    /// Whether a lane that settled `Failed` with `error` is restarted once on its own model. Not when
    /// `holding` children, when a daemon restart ended it, when its error is an outage (credit, capacity,
    /// off or unreachable: the outage queue keeps those), when its provider is down, when it is a revive
    /// (`revived_from`, a task revive excepted) or has a successor, when it is remote, or has no working
    /// directory. A scheduled run that reported BLOCKED is its own answer and is not restarted.
    pub(super) fn restart_due(&self, lane: &str, holding: bool, error: &str) -> bool {
        if self.is_stopping() || !self.settings.get::<LanesSettings>().auto_revive || holding {
            return false;
        }
        if revive::is_restart_end(error)
            || revive::is_credit_outage(error)
            || revive::is_capacity_outage(error)
            || revive::is_off_outage(error)
            || revive::is_unreachable_outage(error)
            || (error.starts_with(SCHEDULED_BLOCKED) && self.schedules().is_last_lane(lane))
        {
            return false;
        }
        let orch = self.orch.borrow();
        let Some(row) = orch.lane(lane) else {
            return false;
        };
        if row.remote.is_some()
            || row.cwd.is_none()
            || (row.revived_from.is_some() && !row.is_task_revive())
            || orch.successor_anywhere(lane).is_some()
        {
            return false;
        }
        !row.model
            .as_deref()
            .is_some_and(|model| self.outage.is_down(outage::provider_of_model(model)))
    }

    /// Restarts the failed lane `failed` once, on its [`restart_model`], with `task` as its brief when it
    /// saved no transcript. Returns the new lane's id when the restart was admitted. A restart the
    /// admission refuses or holds joins the revive queue on that same model.
    pub(super) async fn revive_failed(self: &Rc<Self>, failed: &str, task: String) -> Option<String> {
        self.orch.borrow_mut().restore(failed);
        // Read before the row checks, so nothing awaits between them and the spawn.
        let ran = self
            .orch
            .borrow()
            .lane(failed)
            .and_then(|row| Some((row.model.clone()?, row.transcript.clone())));
        let model = match ran {
            Some((ran_on, transcript)) => Some(restart_model(ran_on, transcript).await),
            None => None,
        };
        let Some(row) = self.orch.borrow().lane(failed).cloned() else {
            eprintln!("frank-daemon: lane {failed} not revived: the lane is gone");
            return None;
        };
        // A lane cancelled after it settled Failed is not restarted: its cancel is the answer.
        if row.state != LaneState::Failed {
            eprintln!("frank-daemon: lane {failed} not restarted: it settled {}", row.state.as_str());
            return None;
        }
        let queued = outage::Pause {
            lane: failed.to_owned(),
            task: Some(task.clone()),
            model: model.clone(),
            pin: None,
            thinking: None,
            verbatim: true,
            transcript: None,
        };
        match self
            .spawn_revive(&row, model, None, Some(task), "failed", None, true, None, None)
            .await
        {
            Ok(new) => Some(new),
            Err(Revived::Refused | Revived::Held) => {
                self.hold_paused(vec![queued]);
                None
            }
            Err(_) => None,
        }
    }

    /// Settles a provider-error failure's outage. Credit failure is the whole provider's: mark it down
    /// and keep its lane revivable under `provider out of credit: <provider>` (recorded whatever
    /// `lanes.autoRevive` says). A `holding` lane on a provider that is not down is left alone. Capacity,
    /// 429 or switched-off holds on its provider for `lanes.providerHoldSecs` till it answers; a lane on a
    /// provider already down is paused for its probe. A lane that is not in an outage is restarted by
    /// `restart_due` and `revive_failed`, not here.
    pub(super) fn settle_provider_failure(
        self: &Rc<Self>,
        lane: &str,
        task: String,
        mail: Option<&LaneMail>,
        holding: bool,
    ) {
        let Some(row) = self.orch.borrow().lane(lane).cloned() else {
            return;
        };
        let error = row.error.as_deref().unwrap_or_default();
        // An off refusal names the model its route refused. The admission model can be on another provider
        // (a playbook or profile row decides the route), so the hold keys on the named model.
        let model = revive::off_model(error)
            .filter(|_| revive::is_off_outage(error))
            .map_or_else(|| row.model.clone().unwrap_or_default(), str::to_owned);
        let provider = outage::provider_of_model(&model).to_owned();
        let credit = row.error.as_deref().is_some_and(revive::is_credit_outage);
        if credit {
            let text =
                format!("provider {provider} out of credit: lanes pause until it answers again");
            self.mark_provider_down(&model, lane, task.clone(), mail, false, &text);
            let reason = format!("provider out of credit: {provider}");
            eprintln!("frank-daemon: lane {lane} paused: {reason}");
            self.orch.borrow_mut().set_error(lane, reason);
            return;
        }
        if holding && !self.outage.is_down(&provider) {
            eprintln!("frank-daemon: lane {lane} not revived: it still holds its children");
            return;
        }
        if !self.outage.is_down(&provider) {
            let hold_secs = self.settings.get::<LanesSettings>().provider_hold_secs;
            let off = revive::is_off_outage(error);
            // A probe-revived lane already waited out its provider: a new hold would restart the
            // cap, so its next answer fails it. Other (incl. task) revives hold like a first run.
            let parent_waited = row.revived_from.as_deref().is_some_and(|from| {
                self.orch.borrow().lane(from).is_some_and(|parent| {
                    revive::is_waiting_on_outage(parent.error.as_deref(), &parent.action)
                })
            });
            let revived = parent_waited && !row.is_task_revive();
            if hold_secs == 0 || revived || !(off || revive::is_capacity_outage(error)) {
                return;
            }
            let (text, reason) = if off {
                (
                    format!(
                        "provider {provider} is off: lanes hold until it is switched on or lanes.providerHoldSecs ({hold_secs} s) passes"
                    ),
                    format!("provider {provider} {}", revive::LANE_OFF_HELD),
                )
            } else {
                (
                    format!(
                        "provider {provider} at capacity: lanes hold until it answers or lanes.providerHoldSecs ({hold_secs} s) passes"
                    ),
                    format!("provider {provider} {}", revive::LANE_HELD),
                )
            };
            self.mark_provider_down(&model, lane, task, mail, true, &text);
            eprintln!("frank-daemon: lane {lane} paused: {reason}");
            self.orch.borrow_mut().set_error(lane, reason);
            return;
        }
        self.outage.pause(&provider, lane, Some(task), None, None, true, None);
        let reason = format!("provider {provider} is down: {}", revive::LANE_PAUSED);
        eprintln!("frank-daemon: lane {lane} paused: {reason}");
        self.orch.borrow_mut().set_error(lane, reason);
    }

    /// Marks the provider of `model` down under `lane`, as a credit failure or a capacity hold. The
    /// first lane that takes it down logs `text`, notifies, and notes it in the owner's chat.
    pub(super) fn mark_provider_down(
        self: &Rc<Self>,
        model: &str,
        lane: &str,
        task: String,
        mail: Option<&LaneMail>,
        capacity: bool,
        text: &str,
    ) {
        let notice = mail.map(|mail| outage::Notice {
            hub: Arc::clone(&mail.hub),
            agent: mail.agent.clone(),
            owner: mail.owner.clone(),
        });
        let now = std::time::Instant::now();
        let newly = self.outage.mark_down(model, lane, Some(task), notice, now, capacity);
        if !capacity {
            self.orch.borrow_mut().set_credit_down(outage::provider_of_model(model), true);
        }
        if newly {
            eprintln!("frank-daemon: {text}");
            notify::send(&self.settings, &format!("frank-daemon: {text}"));
            if let Some(mail) = mail {
                mail.hub.note(&mail.agent, &mail.owner, text, true, None);
            }
        }
    }

    /// The global layer as the daemon's profile reads it now (active profile + preset expansion,
    /// so a profile's `enabledProviders` counts), from the global layer alone, so a project
    /// settings file cannot switch a provider back on.
    pub(super) fn global_settings(&self) -> anyhow::Result<Settings> {
        let cwd = self.workspace_root.clone();
        // Only the global layer is read, so the daemon's own settings stand in for it.
        let last = self.held_generation().unwrap_or_else(|| self.cached_held_generation());
        let setup = or_last(Setup::load_in(cwd.clone(), None), &cwd, Some(&last.setup))?;
        Ok(setup.global_only.settings)
    }

    /// The providers the global settings switch off (`disabledProviders`), as `global_settings` reads them.
    pub(super) fn switched_off(&self) -> anyhow::Result<Vec<String>> {
        Ok(self.global_settings()?.disabled_providers)
    }

    /// Revives the lanes a recovered provider left queued, one batch per call. A batch waits while
    /// a provider is down, the daemon is paused, the disk floor is short, or the last batch still
    /// runs; a batch is at most `daemon.restartResumeMax` lanes.
    pub fn revive_queued(self: &Rc<Self>) {
        let queued = self.outage.queued_len();
        if self.is_stopping()
            || queued == 0
            || self.outage.any_down()
            || self.outage.batch_running()
        {
            return;
        }
        if pause_refusal(&self.daemon_dir).is_some() {
            return;
        }
        if let Some(disk) = self.disk_floor_short() {
            if !self.outage.held_logged.get() {
                let hold = format!(
                    "{queued} queued lanes stay paused and revive in batches once there is room"
                );
                eprintln!("frank-daemon: {}", resume::floor_hold_line(&disk, &hold));
                self.outage.held_logged.set(true);
            }
            return;
        }
        self.outage.held_logged.set(false);
        let cap = self.restart_cap();
        if cap == 0 {
            if !self.outage.cap_logged.get() {
                eprintln!(
                    "frank-daemon: daemon.restartResumeMax is 0, so {queued} queued lanes stay paused"
                );
                self.outage.cap_logged.set(true);
            }
            return;
        }
        self.outage.cap_logged.set(false);
        let in_flight = {
            let orch = self.orch.borrow();
            let roster = orch.roster();
            self.outage
                .last_batch()
                .iter()
                .filter(|id| {
                    roster.iter().any(|lane| {
                        lane.revived_from.as_deref() == Some(id.as_str())
                            && lane.state == LaneState::Running
                    })
                })
                .count()
        };
        if self
            .outage
            .retry_at
            .get()
            .is_some_and(|at| std::time::Instant::now() < at)
        {
            return;
        }
        let n = revive::next_batch_len(queued, cap, in_flight);
        if n == 0 {
            return;
        }
        let batch = self.outage.take_queued(n);
        let k = self.outage.batches.get() + 1;
        self.outage.batches.set(k);
        let remaining = self.outage.queued_len();
        eprintln!(
            "frank-daemon: revive batch {k}: reviving {n} paused lanes ({remaining} still queued; daemon.restartResumeMax {cap})"
        );
        // The batch is admitted on a local task, so a tick never waits on admission. The next tick waits
        // for `reviving` to clear, then reads the lanes this batch admitted.
        self.outage.begin_batch();
        let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("revival_batch", async move {
            let admitted = runtime.revive_in_order(batch).await;
            runtime.outage.set_last_batch(admitted);
            runtime.outage.end_batch();
        });
    }

    /// Fails the lanes of each hold (capacity, rate limit or switched off) in `due` that ran past its
    /// cap, `lanes.providerHoldSecs`, and returns the providers still to probe. A credit outage is never
    /// given up.
    pub(super) fn give_up_holds(
        &self,
        due: Vec<(String, String, usize)>,
        now: std::time::Instant,
        hold: Duration,
        hold_secs: u64,
    ) -> Vec<(String, String, usize)> {
        due.into_iter()
            .filter(|(provider, _, _)| {
                let Some(paused) = self.outage.give_up(provider, now, hold) else {
                    return true;
                };
                let reason = format!(
                    "provider {provider} still unavailable after lanes.providerHoldSecs ({hold_secs} s): lane failed"
                );
                for pause in &paused {
                    self.orch
                        .borrow_mut()
                        .set_error(&pause.lane, reason.clone());
                }
                notify::send(
                    &self.settings,
                    &format!("frank-daemon: {reason} ({} held lanes)", paused.len()),
                );
                false
            })
            .collect()
    }

    /// Probes every downed provider whose interval (the transient account cooldown) ran out,
    /// each on its own task so a slow one never holds this loop; an answering probe revives
    /// that provider's paused lanes once, on their own models.
    pub fn probe_due(self: &Rc<Self>) {
        self.revive_queued();
        if self.is_stopping() {
            return;
        }
        let auto_revive = self.settings.get::<LanesSettings>().auto_revive;
        let interval = Duration::from_millis(
            self.settings
                .get::<AccountsSettings>()
                .transient_cooldown_ms,
        );
        let policy = self.settings.get::<AccountsSettings>().cooldown_policy();
        let auth_dir = accounts::auth_dir(self.settings.auth_dir.as_deref()).map(Path::to_path_buf);
        let thinking = self.settings.default_thinking_level;
        let idle = self.settings.http_idle_timeout_ms;
        let stream_event_max_bytes = self.settings.http_stream_event_max_bytes;
        let hold_secs = self.settings.get::<LanesSettings>().provider_hold_secs;
        let hold = Duration::from_secs(hold_secs);
        let now = std::time::Instant::now();
        let due = self.outage.take_due(now);
        // Before the off-list read: a failed read must not keep an expired capacity hold alive.
        let due = self.give_up_holds(due, now, hold, hold_secs);
        if due.is_empty() {
            return;
        }
        // A switched-off provider is never probed; its outage keeps paused lanes and reschedules
        // one interval on, as a failed probe, and probes again once switched back on.
        let off = match self.switched_off() {
            Ok(off) => off,
            Err(error) => {
                eprintln!(
                    "frank-daemon: reading disabledProviders for the probe failed: {error:#}"
                );
                for (provider, _, _) in &due {
                    self.outage.probe_done(provider, false, interval, hold);
                }
                return;
            }
        };
        for (provider, model, account) in due {
            if off.contains(&provider) {
                self.outage.probe_done(&provider, false, interval, hold);
                continue;
            }
            let runtime = Rc::clone(self);
            let agent_dir = self.agent_dir.clone();
            let disabled = off.clone();
            let auth_dir = auth_dir.clone();
            crate::slow_step::spawn_named("revival_probe", async move {
                let probe = frank_archive::probe::run(
                    &model,
                    &agent_dir,
                    auth_dir.as_deref(),
                    policy,
                    &disabled,
                    thinking,
                    idle,
                    stream_event_max_bytes,
                    account,
                )
                .await;
                let error = probe.as_ref().err().map(|error| format!("{error:#}"));
                let answered = revive::probe_answered(error.as_deref());
                if let Some(error) = &error {
                    eprintln!("frank-daemon: probe of {provider} on {model} failed: {error}");
                }
                if answered {
                    runtime.orch.borrow_mut().set_credit_down(&provider, false);
                }
                let outage::Answered {
                    paused,
                    notice,
                    resumed,
                } = runtime.outage.probe_done(&provider, answered, interval, hold);
                let status = error.as_deref().map_or("a reply".to_owned(), |error| {
                    format!("an HTTP status outside the outage: {error}")
                });
                if resumed > 0 {
                    eprintln!(
                        "frank-daemon: provider {provider} is answering again on {model} with {status}: {resumed} waiting lanes go on"
                    );
                }
                if paused.is_empty() {
                    return;
                }
                if !auto_revive {
                    let count = paused.len();
                    let cap = runtime.restart_cap();
                    runtime.outage.queue(paused);
                    eprintln!(
                        "frank-daemon: provider {provider} is answering again on {model} with {status}: {count} paused lanes queued; lanes.autoRevive is off, they revive in batches of at most daemon.restartResumeMax ({cap}), one log line per batch"
                    );
                    return;
                }
                eprintln!(
                    "frank-daemon: provider {provider} is answering again on {model} with {status}: reviving {} paused lanes",
                    paused.len()
                );
                if let Some(notice) = &notice {
                    let text = format!(
                        "provider {provider} is answering again: reviving {} paused lanes",
                        paused.len()
                    );
                    if let Err(error) =
                        notice
                            .hub
                            .send(&notice.agent, &notice.owner, &text, None, false)
                    {
                        eprintln!(
                            "frank-daemon: provider {provider} recovery notice to {} dropped: {error}",
                            notice.owner
                        );
                    }
                }
                // Outside `revive_queued`, so mark this batch too; first wait for any batch still
                // admitting, so two batches never admit at once.
                runtime.outage.batch_idle().await;
                runtime.outage.begin_batch();
                runtime.revive_in_order(paused).await;
                runtime.outage.end_batch();
            });
        }
    }

    /// Revives the lanes in order, each through the spawn gates. A lane whose revive is refused, and
    /// every lane after it, goes back to the front of the queue and the run stops there. A held lane
    /// goes back too, ahead of those, but the run goes on past it. Returns the lanes admitted.
    pub(super) async fn revive_in_order(self: &Rc<Self>, lanes: Vec<outage::Pause>) -> Vec<String> {
        let mut admitted = Vec::new();
        let mut back = Vec::new();
        let mut lanes = lanes.into_iter();
        while let Some(pause) = lanes.next() {
            let outcome = self.revive_paused(&pause).await;
            // A held lane stays in hand-over until `hold_paused` queues it, so the idle exit sees it.
            if !matches!(outcome, Revived::Held) {
                self.outage.end_handover(&pause.lane);
            }
            if queue_exit(&mut self.orch.borrow_mut(), &pause.lane, &outcome) {
                admitted.push(pause.lane);
                continue;
            }
            match outcome {
                Revived::Held => back.push(pause),
                Revived::Refused => {
                    back.push(pause);
                    break;
                }
                Revived::Admitted | Revived::Unrevivable => {}
            }
        }
        // Lanes are left unrun only after a refusal.
        back.extend(lanes);
        if !back.is_empty() {
            self.hold_paused(back);
        }
        admitted
    }

    /// Puts the paused lanes back at the front of the queue and holds the queue for
    /// `lanes.reviveRetryMs` before the next revive attempt.
    pub(super) fn hold_paused(self: &Rc<Self>, paused: Vec<outage::Pause>) {
        // A queued lane says so on its row, so a placed lane's mirror keeps following it.
        for pause in &paused {
            self.orch
                .borrow_mut()
                .set_action(&pause.lane, revive::REVIVE_QUEUED.to_owned());
        }
        self.outage.put_back(paused);
        let retry = Duration::from_millis(u64::from(
            self.settings.get::<LanesSettings>().revive_retry_ms,
        ));
        self.outage
            .retry_at
            .set(Some(std::time::Instant::now() + retry));
    }

    /// Revives one outage-paused lane on its own model, once. Ignores the never-again rule: the
    /// pause was never its fault. Its spawned row still carries `revivedFrom`, so a later ordinary
    /// failure revives no second time.
    pub(super) async fn revive_paused(self: &Rc<Self>, pause: &outage::Pause) -> Revived {
        let failed = pause.lane.as_str();
        let skip = |reason: &str| eprintln!("frank-daemon: lane {failed} not revived: {reason}");
        if self.is_stopping() {
            skip("the daemon is stopping");
            return Revived::Refused;
        }
        self.orch.borrow_mut().restore(failed);
        // Loaded before the row checks, so nothing awaits between them and the spawn.
        let placed = self
            .orch
            .borrow()
            .lane(failed)
            .filter(|row| !row.seat_named.is_empty())
            .and_then(|row| Some((row.cwd.clone()?, row.profile.clone(), row.trust)));
        let shared = match placed {
            Some((cwd, profile, trust)) => self
                .host_shared_off_thread(&cwd, profile.as_deref(), trust)
                .await
                .ok()
                .map(|(_, shared)| shared),
            None => None,
        };
        let Some(row) = self.orch.borrow().lane(failed).cloned() else {
            skip("the lane is gone");
            return Revived::Unrevivable;
        };
        if row.state != LaneState::Failed {
            skip("it settled on its own");
            return Revived::Unrevivable;
        }
        if row.remote.is_some() {
            skip("it ran on another machine");
            return Revived::Unrevivable;
        }
        if self.orch.borrow().successor_anywhere(failed).is_some() {
            skip("a later lane already continues its session");
            return Revived::Unrevivable;
        }
        // A pause/spawn model pins the revive. With neither, send no model and carry the row's
        // chain (empty locally), so the spawn resolves the seat's chain as a resume does, not
        // this row's last-run model. No no-model skip: a seat resolving nothing fails at reserve.
        // A carried chain, and a model queued from it, lose the rows removed since; a chain left
        // empty resolves this machine's seat.
        let mut carried = row.chain.clone();
        let mut queued: Vec<String> = pause.model.clone().into_iter().collect();
        if let Some(shared) = shared {
            let generation = shared.generation();
            Self::drop_removed_models(&mut carried, &row.seat_named, &generation, &row.seat);
            Self::drop_removed_models(&mut queued, &row.seat_named, &generation, &row.seat);
        }
        let pinned = queued.pop().or_else(|| row.launch_model.clone());
        let chain = if pinned.is_none() {
            carried
        } else {
            Vec::new()
        };
        self.spawn_revive(
            &row,
            pinned,
            Some(chain),
            pause.task.clone(), "paused on a provider outage", pause.pin.clone(),
            pause.verbatim, pause.thinking, pause.transcript.clone(),
        )
        .await
        .map_or_else(|outcome| outcome, |_| Revived::Admitted)
    }

    /// Spawns the revive of one settled lane: `row` on `model`, resuming its transcript or
    /// re-running `task`; `why` names the log line. `verbatim`/`thinking`/`transcript` are the
    /// pause's admission intent: a parked admission renders its brief once (unless already
    /// verbatim) on its requested level + captured resume; a running lane's pause
    /// (`true`/`None`/`None`) revives as before.
    pub(super) async fn spawn_revive(
        self: &Rc<Self>,
        row: &crate::orch::registry::Lane,
        model: Option<String>,
        chain: Option<Vec<String>>,
        task: Option<String>,
        why: &str, pin: Option<String>,
        verbatim: bool, thinking: Option<ThinkingLevel>, transcript: Option<PathBuf>,
    ) -> Result<String, Revived> {
        let failed = row.id.clone();
        let skip = |reason: &str| eprintln!("frank-daemon: lane {failed} not revived: {reason}");
        // Effective resume is the pause's captured transcript, else the row's. A parked
        // resume with nonempty task text (an operator follow-up) keeps that text, resume still
        // set; a running-lane resume gets bare `continue`, discarding its rendered task.
        let parked_resume = transcript.is_some();
        let resume = transcript.or_else(|| row.transcript.clone());
        let text = match (&resume, task) {
            (Some(_), Some(text)) if parked_resume && !text.is_empty() => text,
            (Some(_), _) => "continue".to_owned(),
            (None, Some(text)) => text,
            (None, None) => {
                skip("it saved no transcript and no task text");
                return Err(Revived::Unrevivable);
            }
        };
        let Some(cwd) = row.cwd.clone() else {
            skip("it has no working directory");
            return Err(Revived::Unrevivable);
        };
        // A spent ancestor's cap never clears on its own, so this refusal leaves the revive
        // queue instead of holding it at the front forever.
        if let Some(spent) = self.orch.borrow().spent_usd_ancestor(row.parent.as_deref()) {
            skip(&spent.refusal_message());
            return Err(Revived::Unrevivable);
        }
        // Temporary: the client quits or the turn ends, so the lane stays queued.
        // The reservation lives until the spawn returns, when the Running row refuses the waiting opens.
        let _reservation = match resume.as_deref().map(|file| self.claim_open_session(file)).transpose() {
            Ok(reservation) => reservation.flatten(),
            Err(why) => {
                skip(&why);
                return Err(Revived::Held);
            }
        };
        // Log model: a pinned/chained revive names its head. The unpinned empty-chain path
        // returns only the lane id, so it names none, not this row's last-run model.
        let on_model = model.clone().or_else(|| match chain.as_deref() {
            Some([]) | None => None,
            Some(chain) => chain.first().cloned(),
        });
        // Rendered text runs as-is; a parked admission's raw goal runs unrendered, so
        // `place_and_start` renders it exactly once.
        let spawn = LaneSpawn {
            task: text,
            verbatim: row.transcript.is_some() || verbatim,
            // Queued-at: None (a revival batch's release is not a pool queue); a resumed
            // transcript keeps its file's own stamp, which the archive reads instead.
            queued_at_ms: None,
            // Own-row revive: admission already capped its level at its parent's; uncapped here.
            delegation: None, gate_handoff: row.gate_handoff, result_check: row.result_check,
            role: Some(row.seat.clone()),
            parent: row.parent.clone(),
            label: row.label.clone().unwrap_or_default(),
            model,
            model_grants: row.model_grants.clone(),
            role_routes: row.role_routes.clone(),
            report_to: None,
            chain: chain.unwrap_or_default(),
            // Pause's captured level if any; `None` keeps a resumed session's saved level.
            thinking,
            approval_mode: row.approval_mode,
            approval_target: row.approval_target.clone(),
            priority: row.priority.clone(),
            write: row.write,
            cwd: Some(cwd),
            hub_cwd: row.hub_cwd.clone(),
            agent: self.task_born.borrow().get(&row.id).cloned(),
            concurrency: row
                .session
                .clone()
                .map(|session| self.continued_group(session)),
            transcripts: None,
            resume,
            board: None,
            profile: row.profile.clone(),
            trust: row.trust,
            machine: None,
            context: None,
            delegable: None,
            width: None,
            width_cap: row.width_cap.clone(),
            reviewers: None,
            isolated: false,
            shared: false,
            tools: row.tool_ceiling.clone(),
            budget: SpawnBudget::default(),
            // A revived reviewer still reviews its origin row's head; empty elsewhere, as before.
            review_head: (!row.review_head.is_empty()).then(|| row.review_head.clone()),
            revive: Some(Revive::new(failed.clone(), Reviver::Auto)),
        };
        match self.spawn_lane_pinned(spawn, row.budget, pin).await {
            Ok(new) => {
                match &on_model {
                    Some(on_model) => eprintln!(
                        "frank-daemon: lane {failed} {why}; revived as {new} on {on_model}"
                    ),
                    None => eprintln!("frank-daemon: lane {failed} {why}; revived as {new}"),
                }
                Ok(new)
            }
            Err(error) => {
                skip(&error.message);
                Err(if error.refused {
                    Revived::Refused
                } else {
                    Revived::Unrevivable
                })
            }
        }
    }

    /// The one rework round a reviewer's FAIL gives a lane: resumes its own saved session with the
    /// findings the review hold's refusal carried, so the lane repairs what was found instead of the
    /// unit being dropped as refused. The bound is the marker `land::take_pending_rework_round` writes
    /// before the lane starts, so a second FAIL, or a rework that is itself refused, starts no second
    /// round. The marker stays pending until the rework lane starts, so the next daemon start continues
    /// a round this daemon took and never started.
    /// The lane itself starts on a local task: it waits for the refused lane to finish settling, then
    /// reserves the session file (retrying while a client holds it), then waits until no write lease
    /// on the session is live. Every skip logs one line naming the reason.
    pub(in crate::lanes) async fn rework_refused_review(
        self: &Rc<Self>,
        failed: &str,
        word: &str,
        findings: &str,
    ) {
        let skip = |reason: &str| eprintln!("frank-daemon: lane {failed} not reworked: {reason}");
        self.orch.borrow_mut().restore(failed);
        let Some(row) = self.orch.borrow().lane(failed).cloned() else {
            return skip("the lane is gone");
        };
        let Some(transcript) = row.transcript.clone() else {
            return skip("it saved no transcript");
        };
        // The refused head is the one settle recorded on the row (`cwd` is the parent's checkout, not
        // the lane's). Its repository is kept too, so a continued round can tell that the head landed.
        let head = row.head.clone().filter(|head| row.start_head.as_ref() != Some(head)).unwrap_or_default();
        let repo = match row.cwd.clone() {
            Some(cwd) => tokio::task::spawn_blocking(move || {
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(&cwd)
                    .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
                    .output()
                    .ok()
                    .filter(|out| out.status.success())
                    .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default(),
            None => String::new(),
        };
        // Before the round is taken: a session held open elsewhere must not spend it.
        let _reservation = match self.claim_open_session(&transcript) {
            Ok(reservation) => reservation,
            Err(why) => return skip(&why),
        };
        let round = PendingRework {
            lane: failed.to_owned(),
            word: word.to_owned(),
            head,
            repo: PathBuf::from(repo),
            findings: findings.to_owned(),
        };
        if let Err(why) = take_pending_rework_round(&transcript, &round) {
            return skip(&why);
        }
        if let Err(why) = self.start_rework(row, transcript, word, findings) {
            skip(why);
        }
    }

    /// Continues every rework round an earlier daemon took and never started: each local lane whose
    /// rework marker is still pending. A round whose lane was cancelled, was already continued, or whose
    /// refused head has landed is marked started and starts nothing.
    pub(super) fn continue_pending_reworks(self: &Rc<Self>) {
        let marked: Vec<(String, PathBuf)> = self
            .orch
            .borrow()
            .known_rows()
            .filter(|row| row.remote.is_none())
            .filter_map(|row| Some((row.id.clone(), row.transcript.clone()?)))
            .collect();
        let trunk = self.settings.get::<LanesSettings>().review_base.clone();
        let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("revival_continue_reworks", async move {
            let read = tokio::task::spawn_blocking(move || {
                marked
                    .into_iter()
                    .filter_map(|(lane, transcript)| {
                        let round = pending_rework(&transcript).filter(|round| round.lane == lane)?;
                        let landed = !round.head.is_empty()
                            && std::process::Command::new("git")
                                .arg("--git-dir")
                                .arg(&round.repo)
                                .args(["merge-base", "--is-ancestor", &round.head, &trunk])
                                .output()
                                .is_ok_and(|out| out.status.success());
                        Some((transcript, round, landed))
                    })
                    .collect::<Vec<_>>()
            })
            .await;
            let pending = match read {
                Ok(pending) => pending,
                Err(error) => {
                    eprintln!("frank-daemon: pending reworks not read: {error}");
                    return;
                }
            };
            // No await from here, so a cancel or a revive cannot land between a check and its start.
            for (transcript, round, landed) in pending {
                let lane = &round.lane;
                runtime.orch.borrow_mut().restore(lane);
                let Some(row) = runtime.orch.borrow().lane(lane).cloned() else {
                    continue;
                };
                let continued = runtime.orch.borrow().successor_anywhere(lane).is_some();
                if row.state == LaneState::Cancelled {
                    mark_rework_started(&transcript);
                    eprintln!("frank-daemon: lane {lane} not reworked: it was cancelled");
                } else if continued {
                    mark_rework_started(&transcript);
                    eprintln!("frank-daemon: lane {lane} not reworked: it was already continued");
                } else if landed {
                    mark_rework_started(&transcript);
                    let sha8 = round.head.get(..8).unwrap_or(&round.head);
                    eprintln!("frank-daemon: lane {lane} not reworked: its head {sha8} already landed");
                } else {
                    match runtime.start_rework(row, transcript, &round.word, &round.findings) {
                        Ok(()) => eprintln!("frank-daemon: lane {lane} rework continues after a restart"),
                        Err(why) => eprintln!("frank-daemon: lane {lane} not reworked: {why}"),
                    }
                }
            }
        });
    }

    /// Starts the rework round already recorded for `row` on a local task, and marks it started once
    /// the lane spawns. `Err` names what the row lacks, and leaves the round pending.
    fn start_rework(
        self: &Rc<Self>,
        row: crate::orch::registry::Lane,
        transcript: PathBuf,
        word: &str,
        findings: &str,
    ) -> Result<(), &'static str> {
        let Some(model) = row.model.clone() else {
            return Err("it has no model");
        };
        let Some(cwd) = row.cwd.clone() else {
            return Err("it has no working directory");
        };
        let spawn = LaneSpawn {
            task: frank_tools_lanes::tools::task::land::rework_text_for(word, findings),
            verbatim: true,
            delegation: None, gate_handoff: row.gate_handoff, result_check: row.result_check,
            role: Some(row.seat.clone()),
            parent: row.parent.clone(),
            label: row.label.clone().unwrap_or_default(),
            model: Some(model.clone()),
            model_grants: row.model_grants.clone(),
            role_routes: row.role_routes.clone(),
            report_to: None,
            chain: Vec::new(),
            // A rework round revives the failed lane's own row, not a pool queue, so it records
            // queued_at_ms = started_ms and its wait reads 0.
            queued_at_ms: None,
            thinking: None,
            approval_mode: row.approval_mode,
            approval_target: row.approval_target.clone(),
            priority: row.priority.clone(),
            write: row.write,
            cwd: Some(cwd),
            hub_cwd: row.hub_cwd.clone(),
            agent: None,
            concurrency: row
                .session
                .clone()
                .map(|session| self.continued_group(session)),
            transcripts: None,
            resume: Some(transcript.clone()),
            board: None,
            profile: row.profile,
            trust: row.trust,
            machine: None,
            context: None,
            delegable: None,
            width: None,
            width_cap: row.width_cap.clone(),
            reviewers: None,
            isolated: false,
            shared: false,
            tools: row.tool_ceiling.clone(),
            budget: SpawnBudget::default(),
            review_head: None,
            revive: Some(Revive::new(row.id.clone(), Reviver::Auto)),
        };
        let runtime = Rc::clone(self);
        let failed = row.id.clone();
        let budget = row.budget;
        // In hand-over until the spawn returns, so the idle exit waits for the rework. No await in between.
        self.outage.put_back(vec![outage::Pause {
            lane: failed.clone(),
            task: None,
            model: None,
            pin: None,
            thinking: None,
            verbatim: true,
            transcript: None,
        }]);
        let _ = self.outage.take_queued(1);
        self.outage.register_rework(&failed, transcript.clone());
        // This runs inside the refused lane's own settle, which still holds the session's write
        // lease and has yet to retire its worktree: a rework started now would be fenced off its
        // transcript. So the task waits for that lane to leave the live map, reserves the session file
        // again (opens are refused by the live lane until then; a client that got in first is waited out),
        // and waits for the lease to drop.
        // After a restart the refused lane is in no map while a resumed child, which may share its
        // worktree, still runs, so the first wait holds for running children too.
        crate::slow_step::spawn_named("revival_rework", async move {
            let poll = Duration::from_millis(
                runtime.settings.get::<LanesSettings>().child_reap_poll_ms.max(1),
            );
            // A cancel of the refused lane takes it out of the hand-over, and the rework gives up.
            let spawned = 'rework: {
                let cancelled = || !runtime.outage.parked_ids().contains(&failed);
                while runtime.live.borrow().contains_key(&failed)
                    || runtime.resume_queue.borrow().contains_key(&failed)
                    || runtime.orch.borrow().running_children(&failed) > 0
                {
                    if cancelled() {
                        break 'rework None;
                    }
                    tokio::time::sleep(poll).await;
                }
                let mut logged = false;
                let _reservation = loop {
                    if cancelled() {
                        break 'rework None;
                    }
                    match runtime.claim_open_session(&transcript) {
                        Ok(reservation) => break reservation,
                        Err(why) => {
                            if !logged {
                                eprintln!("frank-daemon: lane {failed} rework waits: {why}");
                                logged = true;
                            }
                            tokio::time::sleep(poll).await;
                        }
                    }
                };
                while frank_session::session::store_caps::lease_is_live(&transcript) {
                    if cancelled() {
                        break 'rework None;
                    }
                    tokio::time::sleep(poll).await;
                }
                let mut spawn = spawn;
                spawn.model = Some(restart_model(model.clone(), Some(transcript.clone())).await);
                // No await between this check and the spawn.
                if cancelled() {
                    break 'rework None;
                }
                let reason = format!("its refused lane {failed} was cancelled");
                let cancel = |id: &str| {
                    if let Err(why) = runtime.cancel(id, &reason, None)
                        && runtime.is_running(id)
                    {
                        eprintln!("frank-daemon: rework {id} of lane {failed} not cancelled: {why}");
                    }
                };
                // A cancel that lands during admission ends the reserved row at once, so a daemon that
                // dies here holds no Running rework. The spawn is polled to its end either way.
                // Read now, not before the waits above: `frank lane budget` may have set a cap since.
                let budget = runtime
                    .orch
                    .borrow()
                    .lane_or_archived(&failed)
                    .map_or(budget, |row| row.budget);
                let spawning = runtime.spawn_lane(spawn, budget, None);
                tokio::pin!(spawning);
                let spawned = loop {
                    tokio::select! {
                        biased;
                        spawned = &mut spawning => break spawned,
                        () = tokio::time::sleep(poll) => {}
                    }
                    if cancelled() {
                        let rows: Vec<String> = runtime
                            .orch
                            .borrow()
                            .roster()
                            .into_iter()
                            .filter(|row| {
                                row.state == LaneState::Running
                                    && row.revived_from.as_deref() == Some(failed.as_str())
                                    && row.revived_by == Some(Reviver::Auto)
                            })
                            .map(|row| row.id.clone())
                            .collect();
                        for id in &rows {
                            cancel(id);
                        }
                    }
                };
                if cancelled() {
                    // spawn_lane has no await after it spawns the lane's job, and none sits between its
                    // return and this cancel, so the job sends no model request.
                    if let Ok(new) = &spawned {
                        cancel(new);
                    }
                    break 'rework None;
                }
                if spawned.is_ok() {
                    mark_rework_started(&transcript);
                }
                Some(spawned)
            };
            let Some(spawned) = spawned else {
                eprintln!("frank-daemon: lane {failed} not reworked: it was cancelled");
                return;
            };
            runtime.outage.end_handover(&failed);
            match spawned {
                Ok(new) => {
                    // Admission drops a step-down model, so the new row says what the rework runs on.
                    let on = runtime.orch.borrow().lane(&new).and_then(|row| row.model.clone()).unwrap_or(model);
                    eprintln!("frank-daemon: lane {failed} refused by a reviewer; reworking as {new} on {on}");
                }
                Err(error) => eprintln!("frank-daemon: lane {failed} not reworked: {}", error.message),
            }
        });
        Ok(())
    }
}

/// What a queued lane's revive outcome does to its row, on the orch that holds it. Each exit from the
/// queue goes through `Orch::unqueue`, and the result says whether the lane was admitted. A refused
/// or held revive stays queued and is not written here.
pub(super) fn queue_exit(orch: &mut Orch, lane: &str, outcome: &Revived) -> bool {
    match outcome {
        Revived::Admitted => {
            orch.unqueue(lane, false);
            true
        }
        Revived::Unrevivable => {
            orch.unqueue(lane, true);
            false
        }
        Revived::Refused | Revived::Held => false,
    }
}

