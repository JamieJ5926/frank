//! The spawn path: admission, placement, the brief, and starting a lane's task.

use super::*;
use frank_archive::session_archive::lane_facts::{DeliverableKind, LaneFacts};
use frank_types::LaneTrigger;

use crate::lanes::report_file::{brief_with_template, lane_deliverable};
use crate::orch::registry::report_kind;
mod brief;
mod free_width;
mod key_claim;
mod local_refusal;
mod room;
mod resumed_worktree;
mod revive;
mod start_facts;

impl LaneRuntime {
    /// What started `lane`. Its own method so the borrow of `orch` ends before a caller awaits.
    pub(super) fn recorded_trigger(&self, lane: &str) -> Option<LaneTrigger> {
        self.orch.borrow().trigger(lane)
    }

    /// Admit a lane and start its task. Returns the new lane id.
    ///
    /// A lane needs a seat (`role`) and a working directory. A write lane runs in its own git worktree
    /// unless it is `shared`, whatever `cwd` is. A read-only lane runs in `cwd`
    /// itself, and so does a write lane outside a repository. `isolated` forces a worktree.
    ///
    /// `trigger` is what started the lane, `None` when the request revives a lane and so takes that
    /// lane's ([`crate::orch::Orch::new_lane_trigger`]).
    pub async fn spawn_lane(
        self: &Rc<Self>,
        request: LaneSpawn,
        budget: Budget,
        trigger: Option<LaneTrigger>,
    ) -> Result<String, SpawnFailure> {
        self.spawn_placed(request, budget, trigger)
            .await
            .map(|spawned| spawned.lane)
    }

    /// [`Self::spawn_lane`], with the `placed` text the lane's row keeps: where it runs and why.
    pub async fn spawn_placed(
        self: &Rc<Self>,
        request: LaneSpawn,
        budget: Budget,
        trigger: Option<LaneTrigger>,
    ) -> Result<SpawnedLane, SpawnFailure> {
        let cpu = self.cpu_sample.get();
        let lane = self
            .admit(request, budget, None, cpu, None, None, false, trigger, None)
            .await
            .map_err(|failure| SpawnFailure {
                message: coded_message(&failure),
                code: failure.code,
                refused: failure.refused,
            })?;
        let placed = self
            .orch
            .borrow()
            .lane(&lane)
            .map(|row| row.placed.clone())
            .ok_or_else(|| format!("lane {lane} is missing right after it spawned"))?;
        Ok(SpawnedLane { lane, placed })
    }

    /// Admit a lane and wait until it is placed and started: the wire spawn and the daemon's revives use this.
    pub(super) async fn admit(
        self: &Rc<Self>,
        request: LaneSpawn,
        budget: Budget,
        pin: Option<Pinned>, cpu: Option<(f32, f32)>, replay_key: Option<String>, tags: Option<crate::orch::SpawnTags>,
        disk_floor_exempt: bool,
        trigger: Option<LaneTrigger>,
        starter: Option<&str>,
    ) -> Result<String, SpawnFailure> {
        let generation = self.admission_generation().await.map_err(|error| SpawnFailure { code: None, message: error, refused: false })?;
        // The folder the request names is read before the reservation, off the runtime thread, so the settings
        // check inside `reserve_admission` finds it kept and walks nothing on that thread.
        let warmed = match &request.cwd {
            Some(dir) => Some(self.warm_settings(dir).await.map_err(|error| SpawnFailure { code: None, message: error, refused: false })?),
            None => None,
        };
        match self.reserve_admission(request, budget, pin, cpu, replay_key, &generation, tags, disk_floor_exempt, trigger, starter, warmed.as_ref())? {
            Reserved::Existing(lane) => {
                crate::orch::orch_written().await;
                Ok(lane)
            }
            Reserved::New(admission) if !admission.may_wait => self.settle_admission(*admission).await,
            // Answers with the id once the lane starts to wait, at the reservation or later.
            Reserved::New(admission) => {
                let lane = admission.lane.clone();
                let settled = self.detach_admission(*admission);
                let poll = Duration::from_millis(
                    self.cached_held_generation().settings().get::<LanesSettings>().child_reap_poll_ms.max(1),
                );
                tokio::pin!(settled);
                loop {
                    if self.orch.borrow().is_waiting(&lane) {
                        return Ok(lane);
                    }
                    tokio::select! {
                        result = &mut settled => {
                            return result.map_err(|error| SpawnFailure::from(format!("admission of {lane} stopped: {error}")))?;
                        }
                        () = tokio::time::sleep(poll) => {}
                    }
                }
            }
        }
    }

    /// [`Self::spawn_placed`] without the wait: the lane is reserved and its id returned before placement
    /// or the workspace runs, and those run on a local task. The daemon thread never waits on admission, so the
    /// sync spawns use this; a failure after the reservation settles the lane `Failed`, which is what the caller reads.
    pub fn spawn_detached(
        self: &Rc<Self>,
        request: LaneSpawn,
        budget: Budget,
    ) -> Result<SpawnedLane, SpawnFailure> {
        let cpu = self.cpu_sample.get();
        // The reservation below resolves the seat against the same held generation, reloaded first when a
        // settings file moved (within `daemon.generationStampTtlMs`), so an edited limit counts here too.
        let live = self.orch.borrow().live_generation();
        let generation = live.unwrap_or_else(|| self.cached_held_generation());
        // The caller is a chat's or a lane's `task` call. A lane's child takes its parent's trigger instead.
        let trigger = Some(LaneTrigger::Person);
        match self.reserve_admission(request, budget, None, cpu, None, &generation, None, false, trigger, None, None)? {
            Reserved::Existing(lane) => {
                // A lane still in admission has no placement yet: it answers as the spawn that started it did.
                let placed = if self.admitting.borrow().contains_key(&lane) {
                    "placed=pending".to_owned()
                } else {
                    self.orch
                        .borrow()
                        .lane(&lane)
                        .map(|row| row.placed.clone())
                        .unwrap_or_default()
                };
                Ok(SpawnedLane { lane, placed })
            }
            Reserved::New(admission) => {
                let lane = admission.lane.clone();
                let placed = match &admission.waits {
                    Some(why) => format!("placed=pending why={why}"),
                    None => "placed=pending".to_owned(),
                };
                self.detach_admission(*admission);
                Ok(SpawnedLane { lane, placed })
            }
        }
    }

    fn detach_admission(
        self: &Rc<Self>,
        mut admission: Admission,
    ) -> tokio::task::JoinHandle<Result<String, SpawnFailure>> {
        let lane = admission.lane.clone();
        // Listed as waiting before the caller reads the row.
        if let Some(why) = admission.waits.take() {
            self.orch.borrow_mut().wait_for(&lane, why);
        }
        let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("spawn_settle_admission", async move {
            runtime.settle_admission(admission).await.inspect_err(|failure| {
                eprintln!("frank-daemon: admission of {lane} failed: {}", failure.message);
            })
        })
    }

    /// Runs a reserved admission to its end under the lane's `admitting` entry, which `admitted` waits on. The
    /// guard clears the entry however the admission ends, a dropped caller included, so no reader waits forever.
    pub(super) async fn settle_admission(
        self: &Rc<Self>,
        admission: Admission,
    ) -> Result<String, SpawnFailure> {
        let _admitting = Admitting {
            runtime: Rc::clone(self),
            lane: admission.lane.clone(),
        };
        self.finish_admission(admission).await
    }

    /// The reservation's lane-store write, held open in `reserving` until the admission has read its result.
    fn track_reservation(self: &Rc<Self>, lane: &str) -> Written {
        let written = self.orch.borrow_mut().take_written();
        let (open, reserving) = watch::channel(());
        self.reserving.borrow_mut().insert(lane.to_owned(), reserving);
        let (runtime, lane) = (Rc::clone(self), lane.to_owned());
        Box::pin(async move {
            let stored = written.await;
            runtime.reserving.borrow_mut().remove(&lane);
            // Closing wakes `persisted`, which runs only after this poll: by then a failed reservation has
            // settled the lane Failed, with no await between here and that settle.
            drop(open);
            stored
        })
    }

    /// [`crate::orch::Orch::persisted_since`] that, on an error, also waits for each lane's reservation
    /// result, so the caller reads a lane that never runs as Failed. A later write leaves it running.
    /// The wait is for the reservation alone, never for placement or the run.
    pub(super) fn persisted(&self, mark: u64, lanes: &[String]) -> impl Future<Output = Result<(), String>> + 'static {
        let written = self.orch.borrow().persisted_since(mark, lanes);
        let reserving: Vec<_> = lanes.iter().filter_map(|lane| self.reserving.borrow().get(lane).cloned()).collect();
        async move {
            let stored = written.await;
            if stored.is_err() {
                for mut open in reserving {
                    let _ = open.changed().await;
                }
            }
            stored
        }
    }

    /// The synchronous half of an admission: every refusal that needs no I/O is decided here, and the
    /// lane is reserved, so its id exists before placement runs.
    pub(super) fn reserve_admission(
        self: &Rc<Self>,
        mut request: LaneSpawn,
        mut budget: Budget,
        pin: Option<Pinned>, cpu: Option<(f32, f32)>, wire_key: Option<String>, generation: &Generation,
        tags: Option<crate::orch::SpawnTags>, disk_floor_exempt: bool, trigger: Option<LaneTrigger>,
        starter: Option<&str>, warmed: Option<&super::last_good::Warmed>,
    ) -> Result<Reserved, SpawnFailure> {
        // A revive runs on the setup its lane started on: the roster row of `revive.from` names it when it has one.
        let origin_profile = request.revive.as_ref().and_then(|revive| {
            self.orch.borrow().lane_or_archived(&revive.from).and_then(|row| row.profile.clone())
        });
        if let Some(profile) = origin_profile {
            request.profile = Some(profile);
        }
        // A revive keeps the trust choice its origin lane carried; a spawn with none keeps its own.
        let origin_trust = request.revive.as_ref().and_then(|revive| {
            self.orch.borrow().lane_or_archived(&revive.from).and_then(|row| row.trust)
        });
        request.trust = origin_trust.or(request.trust);
        if self.is_stopping() {
            return Err(Self::stopping_refusal());
        }
        if let Some(message) = pause_refusal(&self.daemon_dir) {
            return Err(SpawnFailure {
                code: Some(ErrorCode::Busy),
                message,
                refused: true,
            });
        }
        // A schedule fire and a pool launch keep their own retry, so they are refused as before.
        let may_wait = room::may_wait(&request) && !matches!(trigger, Some(LaneTrigger::Schedule | LaneTrigger::Pool));
        if !may_wait
            && crate::admission::new_child_spawn(&request)
            && let Some(message) = crate::admission::lane_limit_refusal(
                &self.daemon_dir,
                self.orch.borrow().running_child_count(),
            )
        {
            return Err(SpawnFailure {
                code: Some(ErrorCode::Busy),
                message,
                refused: true,
            });
        }
        // The admission's `lanes.*` keys come from the live generation `admit` resolved, so an edit counts from the next spawn.
        let lanes = generation.settings().get::<LanesSettings>();
        let parent_cap = request.parent.as_deref().and_then(|parent| self.parent_cap(parent));
        let running = self.orch.borrow().running_count();
        // The local inference reservation caps only spawns that run here; a named peer applies its own slot check.
        let runs_locally = request
            .machine
            .as_deref()
            .is_none_or(|machine| machine == frank_settings::remote::LOCAL);
        let max = if runs_locally {
            crate::admission::effective_lane_max(self, lanes.max_total)
        } else {
            lanes.max_total
        };
        let reserve = lanes.root_reserve;
        let non_root = crate::admission::non_root_spawn(&request);
        // A new job waits for a place unless the limit admits none at all.
        let mut waits = may_wait.then(|| self.places_shortage(&request, cpu, lanes)).flatten();
        if waits.is_none()
            && let Some(message) = crate::admission::lane_cap_refusal_with_effective(
            running,
            lanes.max_total,
            max,
            reserve,
            non_root,
            parent_cap,
        ) {
            return Err(SpawnFailure {
                code: Some(ErrorCode::Busy),
                message,
                refused: true,
            });
        }
        if waits.is_none()
            && let Some((daemon, lane_cpu)) = cpu
            && let Some(message) = cpu_budget_refusal(daemon, lane_cpu, lanes.cpu_budget_percent)
        {
            eprintln!("frank-daemon: {message}");
            return Err(SpawnFailure {
                code: Some(ErrorCode::Busy),
                message,
                refused: true,
            });
        }
        if refill::ceiling_set(lanes) {
            let day = LocalDay::of(Local::now()).map_err(|error| SpawnFailure {
                code: None,
                message: format!("daily spend ceiling: no local day to measure: {error:#}"),
                refused: true,
            })?;
            let metrics_on = self.settings.get::<MetricsSettings>().enabled;
            let spend = if metrics_on {
                match refill::cached_day_spend(self, lanes, &day, true) {
                    Ok(Some(spend)) => Some(spend),
                    Ok(None) => {
                        return Err(SpawnFailure {
                            code: Some(ErrorCode::Busy),
                            message: "daily spend ceiling: today's spend is not measured yet, retry in a moment".to_owned(),
                            refused: true,
                        });
                    }
                    Err(error) => {
                        return Err(SpawnFailure {
                            code: None,
                            message: format!(
                                "daily spend ceiling: cannot read today's spend, no new lane is admitted: {error:#}"
                            ),
                            refused: true,
                        });
                    }
                }
            } else {
                None
            };
            match refill::daily_verdict(
                metrics_on,
                spend.as_ref(),
                lanes.daily_max_usd,
                lanes.daily_max_tokens,
                lanes.daily_warn_percent,
            ) {
                DailyVerdict::Under => {}
                DailyVerdict::Unmeasured => {
                    return Err(SpawnFailure {
                        code: Some(ErrorCode::Busy),
                        message: "daily spend ceiling set but metrics.enabled is false, so the day's spend cannot be measured; set metrics.enabled = true or clear lanes.dailyMaxUsd and lanes.dailyMaxTokens".to_owned(),
                        refused: true,
                    });
                }
                DailyVerdict::Warn { key, percent } => {
                    let mut warned = self.daily_warned.borrow_mut();
                    warned.retain(|(date, _)| *date == day.date);
                    if warned.insert((day.date, key)) {
                        let text = format!(
                            "frank-daemon: daily spend is at {percent}% of {key} (warn at {}%); new lanes are refused at 100%",
                            lanes.daily_warn_percent
                        );
                        eprintln!("{text}");
                        notify::send(&self.settings, &text);
                    }
                }
                DailyVerdict::Over { key, spent, cap } => {
                    return Err(SpawnFailure {
                        code: Some(ErrorCode::Busy),
                        message: format!(
                            "daily spend ceiling reached: {spent} spent today of {cap} ({key}); no new lane is admitted until local midnight or until the key is raised. Running lanes are not affected."
                        ),
                        refused: true,
                    });
                }
            }
        }
        // A client names the form of the transcript on disk, `<name>.jsonl.zst` once the sweep compressed
        // it. Lane rows name the plain path, so every match below takes the plain form; the lane's leased
        // open restores the plain file, as a resumed chat's does.
        request.resume = request.resume.take().map(|path| frank_session::session::store_caps::plain_path(&path));
        // A spawn that names no machine is placed by `auto_place` unless `skip_auto_place` names a
        // reason it stays here. A machine picked this way that refuses the spawn is skipped, the next
        // one is tried, and the lane runs here when none is left.
        // A client's revive names the settled lane it continues, and who revived it. The source is
        // checked here, on every path a spawn takes, so the `task` tool's revive and the chat's
        // in-process spawns meet the same check as the wire's. The daemon's own auto-revive is
        // gated by its fallback rules and is not checked here.
        let prior_cap = match request.revive.clone() {
            Some(revive) if revive.by != Reviver::Auto => self.check_revive_source(
                &revive.from,
                request.resume.as_deref(),
                request.parent.as_deref(),
                revive.by,
            )?,
            _ => None,
        };
        // The operator's CLI and Agents panel see no journal on the public row. A task
        // revive, in contrast, takes its approval target from its new caller.
        if let Some(revive) = &request.revive
            && (request.hub_cwd.is_none() || revive.by == Reviver::Operator)
            && let Some(origin) = self.orch.borrow().lane_or_archived(&revive.from)
        {
            if request.hub_cwd.is_none() {
                request.hub_cwd = origin.hub_cwd.clone();
            }
            if revive.by == Reviver::Operator {
                request.approval_target = origin.approval_target.clone();
            }
        }
        request.width_cap = revive_width_cap(request.width_cap.take(), prior_cap.as_ref());
        // A revive or rework that only carries over the step-down model its lane ended on named no
        // model: the new lane starts on its seat's own model and steps from there. A restart of a failed
        // lane keeps the model it ran on, so it does not.
        if request.resume.is_some()
            && let Some(revive) = &request.revive
            && !self
                .orch
                .borrow()
                .lane(&revive.from)
                .is_some_and(|row| row.state == frank_types::LaneState::Failed)
            && let Some(asked) = request.model.as_ref().or_else(|| request.chain.first())
            && self.carries_step_down(&revive.from, asked)
        {
            request.model = None;
            request.chain.clear();
        }
        // Before anything reads the lane's models, so a tree another machine placed runs that machine's routes.
        super::grants::follow_route(self, &mut request);
        let tags = tags.or_else(|| self.enroll(&mut request, &mut budget));
        if let Some(revive) = &request.revive {
            budget = self.orch.borrow().revive_budget(&revive.from, budget);
        }
        let named = request.machine.take();
        let resumed = self.resumed(request.resume.as_deref());
        // `isolated` wins over `shared` (docs/tools.md): an isolated child gets its own worktree below
        // whatever `shared` says, so it does not share the parent's checkout.
        // A revive of a lane that shared its checkout shares it again: the revive request carries no `shared`.
        let shares_checkout = (request.shared || resumed.shared_lane(&self.workspace_root)) && !request.isolated;
        // A verifier's row records whether it ran in its parent's checkout: a detached worktree has no branch
        // either, so only the row tells them apart. A revive keeps its origin's answer and named commit.
        // A verifier with its own worktree has a start head; a row without one stays where it ran.
        let verifier = request.role.as_deref() == Some(lanes.verifier_seat.as_str());
        let origin = request.revive.as_ref().filter(|_| verifier).and_then(|revive| {
            self.orch
                .borrow()
                .lane_or_archived(&revive.from)
                .map(|row| (row.shares_checkout || row.start_head.is_none(), row.review_head.clone()))
        });
        let row_shares_checkout = match origin {
            Some((shares, head)) => {
                request.review_head = Some(head).filter(|head| !head.is_empty());
                shares
            }
            None => {
                shares_checkout
                    || (verifier && request.revive.is_none() && !request.write && !request.isolated && pin.is_none() && named.is_none())
            }
        };
        let reader_tree = resumed.reader_tree(&self.workspace_root).map(|(from, _)| from);
        let row_shares_checkout = row_shares_checkout && reader_tree.is_none();
        // A read-only lane stays here: a peer would pin its base and isolate it in a worktree
        // (`attach_remote` sends `isolated: true`), and a read-only lane needs none. Over the load ceiling
        // that cost is paid: see `yields_to_load`.
        // A child lane takes its parent's machine: its orch row mirrors the parent's host when the parent runs on a
        // peer. A parent this daemon does not know leaves the child to placement as before.
        let parent_host = request.parent.as_deref().and_then(|parent| {
            self.orch
                .borrow()
                .lane(parent)
                .map(|found| found.remote.as_ref().map(|remote| remote.row.machine.clone()))
        });
        let not_auto = skip_auto_place(
            request.revive.is_some(),
            request.resume.is_some(),
            pin.is_some(),
            shares_checkout,
            parent_host.is_some(),
            request.role.as_deref().unwrap_or_default(),
        )
        .or((!request.write).then_some(READ_ONLY_STAYS));
        let for_load = {
            let remote = self.settings.get::<RemoteSettings>();
            named.is_none()
                && yields_to_load(
                    not_auto,
                    matches!(parent_host, Some(Some(_))),
                    row_shares_checkout,
                    remote.auto_place && !self.settings.get::<MachinesSettings>().list().is_empty(),
                    over_load_ceiling(
                        remote.place_load_factor,
                        frank_loadbalance::local::load_average(),
                        std::thread::available_parallelism().map_or(1, |cores| cores.get()),
                    ),
                )
        };
        let parent_machine = match not_auto {
            Some(CHILD_TAKES_PARENT) => parent_host.flatten(),
            _ => None,
        };
        if request.concurrency.is_none()
            && let Some(revive) = &request.revive
        {
            request.concurrency = self.origin_group(&revive.from);
        }
        // A repeat of a spawn to a named machine under the same key returns the lane it started. The
        // reservation below runs before any await, so a second spawn under the key finds this lane.
        let replay_key = named.as_ref().and_then(|_| {
            spawn_key(
                request
                    .concurrency
                    .as_ref()
                    .map(|(session, _)| session.as_str()),
                request.agent.as_deref().filter(|agent| !agent.is_empty()),
            )
        });
        let park_key = wire_key.clone().or_else(|| replay_key.clone());
        if let Some(lane) = replay_key.as_ref().and_then(|key| {
            self.orch
                .borrow()
                .lane_by_key(key)
                .map(|lane| lane.id.clone())
        }) {
            return Ok(Reserved::Existing(lane));
        }
        let (held, spent_ancestor) = self
            .orch
            .borrow()
            .child_budget_and_spent(request.parent.as_deref(), budget);
        if let Some(spent) = spent_ancestor {
            return Err(SpawnFailure {
                code: Some(ErrorCode::Busy),
                message: spent.refusal_message(),
                refused: true,
            });
        }
        if let Some(message) = self.capped_window_refusal(&request, held.max_account_usage, generation) {
            return Err(SpawnFailure {
                code: Some(ErrorCode::Busy),
                message,
                refused: true,
            });
        }
        let cwd = request
            .cwd
            .clone()
            .ok_or_else(|| "a lane needs a working directory".to_owned())?;
        let seat = request
            .role
            .clone()
            .ok_or_else(|| "a lane needs a role".to_owned())?;
        // A revive runs where its origin was spawned, or in its project once that directory is gone: the repo holding frank/lane/<from>.
        let worktree_from = resumed.worktree_lane.clone();
        let cwd = match (worktree_from.as_ref().or(reader_tree.as_ref()), pin.as_ref()) {
            (Some(from), None) => self
                .orch
                .borrow()
                .lane_or_archived(from)
                .and_then(|row| {
                    row.cwd
                        .clone()
                        .filter(|dir| dir.is_dir())
                        .or_else(|| row.project.clone()).or_else(|| row.cwd.as_deref().map(frank_rpc::project::project_root))
                })
                .unwrap_or(cwd),
            (None, None) => resumed.shared_dir.filter(|dir| dir.is_dir()).unwrap_or(cwd),
            _ => cwd,
        };
        self.check_settings_at_start(&cwd, warmed)?;
        // A starter that no longer receives mail, or that this daemon does not know, counts as none.
        let starter = starter.filter(|id| self.orch.borrow().lane_or_archived(id).is_some() && self.owner_receives(id));
        // A session target is checked on the hub delivery uses for this lane's cwd, not on every held hub.
        if let Some(target) = request.report_to.as_deref()
            && !frank_rpc::commands::spawn_lane::is_report_file(target)
            && !self
                .mail_hubs(Some(&self.mail_home(
                    request.parent.as_deref().or(starter.filter(|_| request.hub_cwd.is_none())),
                    &cwd,
                    request.hub_cwd.as_deref(),
                ).0))?
                .iter()
                .any(|hub| hub.resolve(target).is_ok())
        {
            return Err(SpawnFailure::from(format!(
                "--report-to: no session or agent {target} is known to the message hub"
            )));
        }
        // A lane that continues another (a restart's or operator's revive, a rework, a move) keeps that
        // lane's target. It is taken after the check above: a session gone from the hub since the first
        // spawn must not refuse the revive. A `task` revive's report goes to its new caller.
        if request.report_to.is_none()
            && let Some(revive) = request.revive.as_ref().filter(|revive| revive.by != Reviver::Task)
        {
            request.report_to = self
                .orch
                .borrow()
                .lane_or_archived(&revive.from)
                .and_then(|row| row.report_to.clone());
        }
        // One review per (repository, head, requester): refuse a full-head review another running lane
        // claims for a DIFFERENT requester (`review_requester`: parent, else scheduler/any key, else
        // adhoc). Roster persists, so claims survive restart; a no-project/no-cwd row names no repo.
        let full_head = |head: &str| -> Option<String> { let head = head.trim(); ((head.len() == 40 || head.len() == 64) && head.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| head.to_ascii_lowercase()) };
        let review_requester = |parent: Option<&str>, key: Option<&str>| match (parent.filter(|v| !v.trim().is_empty()), key.filter(|v| !v.trim().is_empty())) { (Some(p), _) => format!("parent:{p}"), (None, Some(_)) => "scheduler".to_owned(), (None, None) => "adhoc".to_owned() };
        let pinned_head = pin.as_ref().filter(|_| self.is_review_seat(&seat)).and_then(|pin| full_head(&pin.base));
        if self.is_review_seat(&seat) && pin.is_some() && request.review_head.as_deref().is_some_and(|head| full_head(head) == pinned_head && pinned_head.is_some()) {
            let named_head = pinned_head.as_deref().unwrap_or_default();
            if let Some(target) = full_head(named_head) {
                let own_requester = review_requester(request.parent.as_deref(), wire_key.as_deref());
                let project = frank_rpc::project::project_root(&cwd);
                let claimed_by = self.orch.borrow().roster().into_iter().find_map(|row| {
                    if row.state != LaneState::Running { return None; }
                    let row_project = match (&row.project, &row.cwd) { (Some(p), _) => Some(p.clone()), (None, Some(c)) => Some(frank_rpc::project::project_root(c)), (None, None) => None };
                    let different_requester = review_requester(row.parent.as_deref(), row.key.as_deref()) != own_requester;
                    (row_project.as_ref() == Some(&project) && full_head(&row.review_head).as_deref() == Some(target.as_str()) && different_requester).then(|| row.id.clone())
                });
                if let Some(lane) = claimed_by {
                    return Err(SpawnFailure { code: Some(ErrorCode::Busy), message: format!("review already claimed for {} at {target} by lane {lane}", project.display()), refused: true });
                }
            }
        }
        // A spawn staying here runs local refusals before reserving (no row on refusal); a spawn that
        // may go to a peer runs them after placement. Reviewer seats reserve first, so a provider-down
        // refusal parks the row for the answering probe to revive (`finish_admission`); every other seat
        // keeps the pre-reserve check, and a reviewer refused otherwise settles `Failed` as before.
        let grants = super::grants::model_grants(self, &request);
        if request.model.is_none() {
            request.model = grants.get(&seat).cloned();
        }
        // A spawn naming no model takes the profile's model row for its seat, resolved by the one
        // precedence rule a launch reads (`launch_models`), under the setup the lane will run in. A lane
        // with a route for its seat takes the first row of the chain it carries instead, as its chat does.
        let routed = request.role_routes.contains_key(&seat) && !request.chain.is_empty();
        let profile_model = if request.model.is_some() {
            None
        } else {
            let shared = self.host_shared(&cwd, request.profile.as_deref(), request.trust).ok();
            let generation = shared
                .map(|shared| shared.generation())
                .unwrap_or_else(|| Arc::new(generation.clone()));
            let provider = generation.settings().default_provider.as_deref();
            let models = if routed {
                request.chain.clone()
            } else {
                generation
                    .seats
                    .seats
                    .iter()
                    .find(|row| row.name == seat)
                    .map(|row| frank_runtime::runtime::launch_models(row, None, &generation).models)
                    .unwrap_or_default()
            };
            models
                .into_iter()
                .find(|id| match provider {
                    Some(provider) if !id.contains('/') => generation.catalog.find(&format!("{provider}/{id}")).is_ok(),
                    _ => generation.catalog.find(id).is_ok(),
                })
                .or_else(|| request.chain.first().filter(|_| routed).cloned())
        };
        let local_checked = named.is_none() && not_auto.is_some() && !for_load && !self.is_review_seat(&seat);
        if may_wait && named.is_none() && waits.is_none() {
            waits = self.room_shortage(request.model.as_deref(), &request.chain, &seat, disk_floor_exempt);
        }
        // A model no wait can fix is refused now, not after the shortage passes.
        // Only for a lane that can run nowhere but here: a peer holds its own catalog and keys.
        // A pinned base carries its own settings, which the mapped checkout cannot speak for.
        let only_here = pin.is_none()
            && parent_machine.is_none()
            && match named.as_deref() {
                Some(machine) => machine == frank_settings::remote::LOCAL,
                None => {
                    not_auto.is_some() && !for_load
                        || !self.settings.get::<RemoteSettings>().auto_place
                        || self.settings.get::<MachinesSettings>().list().is_empty()
                }
            };
        if waits.is_some()
            && only_here
            && let Some(model) = request.model.as_deref()
            && let Some(message) = match self.host_shared(&cwd, request.profile.as_deref(), request.trust) {
                Ok(shared) => room::never_runs(&shared.generation(), model),
                Err(_) => room::never_runs(generation, model),
            }
        {
            return Err(SpawnFailure {
                code: None,
                message,
                refused: true,
            });
        }
        if local_checked && waits.is_none() { self.local_refusal(request.resume.as_deref(), request.model.as_deref(), &request.chain, &seat, disk_floor_exempt)?; }
        let taken = crate::lane_workspace::lane_ids_with_branch(&cwd);
        let revived_by = request.revive.as_ref().map(|revive| revive.by);
        let task_born = request.agent.is_some();
        let trigger = self.orch.borrow().new_lane_trigger(
            request.revive.as_ref().map(|revive| revive.from.as_str()),
            request.parent.as_deref(),
            trigger,
        );
        // Every revive and move continues its origin lane, so it keeps the origin's `§ Context`
        // unless it brings its own.
        if let Some(revive) = &request.revive
            && request.context.is_none()
        {
            request.context = self.orch.borrow().context(&revive.from);
            // A parked admission refusal joined the context to its task (`parked_task`); the lane
            // reads it once, as `§ Context`. Only the daemon's own revive carries that text: an
            // operator's or a parent's message is kept whole.
            if revive.by == Reviver::Auto
                && let Some(context) = request.context.as_deref().filter(|context| !context.is_empty())
                && let Some(length) = request
                    .task
                    .strip_suffix(context)
                    .and_then(|task| task.strip_suffix('\n'))
                    .map(str::len)
            {
                request.task.truncate(length);
            }
        }
        // A revive's caller has already claimed its file. Any other resume claims it here, after the last
        // refusal, since the lane's chat build takes the file from whoever in this process writes it.
        let claim = match request.resume.as_deref().filter(|_| request.revive.is_none()) {
            Some(file) => self.claim_open_session(file)?,
            None => None,
        };
        let mail_home = match request.parent {
            Some(_) => None,
            None => {
                let replaces = request.revive.as_ref().map(|revive| revive.from.as_str());
                self.settle_mail_home(replaces, starter, &cwd, request.hub_cwd.as_deref())
            }
        };
        let others_running = self.orch.borrow().running_count();
        let reserved = self.orch.borrow_mut().reserve(
                Reserve {
                    seat: seat.clone(),
                    model: request.model.clone(),
                    profile_model,
                    chain: request.chain.clone(),
                    model_grants: grants,
                    role_routes: request.role_routes.clone(),
                    parent: request.parent.clone(),
                    allow_self_seat: task_born || revived_by.is_some_and(|by| by != Reviver::Task),
                    max_total: lanes.max_total,
                    budget,
                    cwd: Some(cwd.clone()),
                    hub_cwd: request.hub_cwd.clone(),
                    mail_home,
                    write: request.write,
                    session: request
                        .concurrency
                        .as_ref()
                        .map(|(session, _)| session.clone()),
                    label: Some(request.label.clone()).filter(|label| !label.is_empty()),
                    tool_ceiling: request.tools.clone(),
                    context: request.context.clone(),
                    revived_from: request.revive.as_ref().map(|revive| revive.from.clone()),
                    revived_by,
                    width_cap: request.width_cap.clone(),
                    approval_mode: request.approval_mode,
                    review_head: pinned_head.or_else(|| request.review_head.clone().filter(|head| !head.is_empty())).unwrap_or_default(), gate_handoff: request.gate_handoff,
                    result_check: request.result_check,
                    approval_target: request.approval_target.clone(),
                    // The key is on the reserve row, so a concurrent second spawn's roster scan sees this lane's requester.
                    key: replay_key.clone().or_else(|| park_key.clone()),
                    shares_checkout: row_shares_checkout,
                    profile: request.profile.clone(),
                    trust: request.trust,
                    priority: request.priority.clone(),
                    waits: waits.is_some(),
                },
                &taken,
            );
        let lane = reserved.map_err(|error| self.reserve_failure(error))?;
        if let Some(claim) = claim {
            self.hold_claim_until_transcript(lane.clone(), claim);
        }
        let (experiment, arm) = tags.as_ref().map(|tags| (tags.experiment.clone(), tags.arm.clone())).unwrap_or_default();
        let facts = LaneFacts {
            experiment,
            arm,
            agents_running_at_start: i64::try_from(others_running).ok(),
            ..LaneFacts::default()
        };
        let search = self.settings.get::<frank_settings::session_search::SessionSearchSettings>().clone();
        crate::slow_step::spawn_named(
            "spawn_record_admission_facts",
            crate::lanes::settle::record_admission_facts(self.agent_dir.clone(), search, lane.clone(), facts),
        );
        if let Some(tags) = tags {
            self.orch.borrow_mut().set_spawn_tags(&lane, tags);
        }
        if let Some(trigger) = trigger {
            self.orch.borrow_mut().set_trigger(&lane, trigger);
        }
        if let Some(target) = &request.report_to {
            self.orch.borrow_mut().set_report_to(&lane, target.clone());
        }
        let written = self.track_reservation(&lane);
        self.pin_usage_base(&lane);
        if let Some(agent) = &request.agent {
            self.task_born
                .borrow_mut()
                .insert(lane.clone(), agent.clone());
        }
        self.admitting
            .borrow_mut()
            .insert(lane.clone(), watch::channel(false).0);
        if let Some(why) = &waits {
            let mut orch = self.orch.borrow_mut();
            orch.set_placed(&lane, format!("placed=pending why={why}"));
        }
        Ok(Reserved::New(Box::new(Admission {
            lane,
            request,
            budget,
            pin,
            replay_key: park_key,
            named,
            not_auto,
            parent_machine,
            for_load,
            worktree_from,
            seat,
            cwd,
            local_checked: local_checked && waits.is_none(), disk_floor_exempt,
            written,
            fell_back: None,
            waits,
            may_wait,
        })))
    }

    /// Holds a resumed file's reservation while nothing else says the lane has the file: until its row
    /// names the transcript its chat writes, or it settles or goes to another machine. An open of the file
    /// waits meanwhile, and a second spawn on it is refused.
    fn hold_claim_until_transcript(self: &Rc<Self>, lane: String, claim: tokio::sync::OwnedMutexGuard<()>) {
        let runtime = Rc::clone(self);
        let poll = Duration::from_millis(
            self.cached_held_generation().settings().get::<LanesSettings>().child_reap_poll_ms.max(1),
        );
        crate::slow_step::spawn_named("spawn_hold_resume_claim", async move {
            let _claim = claim;
            while runtime.orch.borrow().lane(&lane).is_some_and(|row| {
                row.state == LaneState::Running && row.transcript.is_none() && row.remote.is_none()
            }) {
                tokio::time::sleep(poll).await;
            }
        });
    }

    /// Starts the reserved lane on the machine `plan` names and records on its row what the placer
    /// resolved. `request.approval_mode` is the mode the peer lane runs under.
    pub(super) fn start_on(
        self: &Rc<Self>,
        lane: &str,
        request: LaneSpawn,
        plan: Plan,
        chain: Vec<String>,
        placed: String,
        playbook: Option<String>,
        deliverable: Option<String>,
    ) -> Result<(), SpawnFailure> {
        let carried_mode = request.approval_mode;
        self.attach_remote(lane.to_owned(), request, plan, chain)?;
        // The placer-side row records the mode the peer lane runs under, or a revive
        // of this row would re-resolve under the reviving daemon's own settings.
        self.orch.borrow_mut().amend_row(lane, |row| {
            row.approval_mode = carried_mode;
            row.placed = placed;
            row.playbook = playbook;
            row.deliverable = deliverable;
        });
        Ok(())
    }

    /// The async half of an admission: placement, then the workspace and the run.
    pub(super) async fn place_and_start(
        self: &Rc<Self>,
        admission: Admission,
    ) -> Result<String, SpawnFailure> {
        let Admission {
            lane,
            request,
            budget,
            mut pin,
            replay_key,
            named,
            not_auto,
            parent_machine,
            for_load,
            worktree_from,
            seat,
            cwd,
            local_checked, disk_floor_exempt,
            written,
            fell_back,
            waits: _,
            may_wait,
        } = admission;
        // Saved before the first await, so a handover or crash while the lane is still admitting
        // (placement, folder checkout) leaves the next start the request to run again with its
        // brief and any resume file: `resume_room_wait` re-runs this admission from it. A Placed
        // start left on a lane an auto-placed machine refused is replaced here too: this admission
        // is local now. The Local start replaces it once the lane is live, and a settle removes it.
        let group = self.load_queued(&lane).and_then(|queued| queued.group);
        self.store_queued(
            &lane,
            &queued::Queued {
                group,
                start: queued::QueuedStart::Waiting(Box::new(queued::WaitingStart {
                    request: request.clone(),
                    pin: pin.as_ref().map(|pin| pin.base.clone()),
                    replay_key: replay_key.clone(),
                    named: named.clone(),
                    not_auto: not_auto.map(str::to_owned),
                    parent_machine: parent_machine.clone(),
                    for_load,
                    worktree_from: worktree_from.clone(),
                    disk_floor_exempt,
                    may_wait,
                })),
            },
        );
        // The reservation's write is stored before the lane is placed or started; a write error fails the admission.
        written
            .await
            .map_err(|error| SpawnFailure::from(format!("lane store write failed: {error}")))?;
        // Before any refusal can park the lane, so its revive knows what the seat named at the start. A lane
        // with a route for its seat owes this machine's rows nothing, so its revive drops none of its chain.
        if !request.role_routes.contains_key(&seat) {
            self.record_seat_named(&lane, &request.chain, &seat, &cwd, request.profile.as_deref(), request.trust)
                .await;
        }
        // The lane's `lanes.defaultBudget` is the one of the setup it runs under. It is read here, as both the async
        // and the sync spawn pass this point, when the request names no USD cap. A load error keeps the daemon's live
        // value; the brief render reports the error.
        if budget.max_usd_micros.is_none() {
            let default_budget = match self.host_shared_off_thread(&cwd, request.profile.as_deref(), request.trust).await {
                Ok((_, shared)) => shared.generation().settings().get::<LanesSettings>().default_budget,
                Err(_) => self.cached_held_generation().settings().get::<LanesSettings>().default_budget,
            };
            if default_budget > 0.0 {
                let cap = (default_budget * 1_000_000.0) as u64;
                self.orch.borrow_mut().amend_row(&lane, |row| {
                    row.budget.max_usd_micros = Some(row.budget.max_usd_micros.map_or(cap, |held| held.min(cap)));
                });
            }
        }
        let mut request = request;
        // The `lanes.*` keys read below come from the live generation taken here, so an edit counts from the next spawn.
        let live = self.live_generation().await.map_err(SpawnFailure::from)?;
        // A write lane whose brief names no deliverable is a code lane, as a task item's writer is
        // (`spawn_facts::brief_lines`), so the yield guard and the report template read the same kind.
        // A read-only seat keeps no deliverable here, as its workspace capability is read-only.
        let writes = request.write && !live.settings().get::<LanesSettings>().read_only_seats.iter().any(|name| name == &seat);
        if writes && DeliverableKind::from_brief(&request.task).is_none() {
            request.task.push_str(&DeliverableKind::Code.brief_line());
        }
        let placed = match &named {
            Some(machine) => format!("placed={machine} why=named"),
            None => String::new(),
        };
        // The machines this spawn tries in turn: the one it names, else the ones `auto_place` lists
        // best first, none when the lane stays here.
        // The brief a placement checks for a path only the checkout holds (`path_not_committed`), without
        // the playbook text the `task` tool put on top: the paths a playbook names are not the brief's.
        let brief_text = {
            let mut parts = vec![without_playbook_block(&request.task)];
            if let Some(context) = &request.context {
                parts.push(context.as_str());
            }
            parts.join("\n")
        };
        // Over the load ceiling the child and read-only reasons give way to `auto_place`, unless the lane
        // needs this machine. `moved_base` is the commit it then starts at on a peer.
        let mut moved_base = None;
        if for_load {
            let (dir, root) = (cwd.clone(), self.source_root(&cwd));
            let (head, write) = (request.review_head.clone(), request.write);
            let timeout = self.fetch_timeout();
            moved_base = tokio::task::spawn_blocking(move || {
                peer_start(&dir, &root, head.as_deref(), write, timeout)
            })
            .await
            .ok()
            .flatten();
        }
        let gave_way = not_auto.filter(|_| moved_base.is_some());
        let not_auto = not_auto.filter(|_| gave_way.is_none());
        // Only a machine `auto_place` picked may fall back to this one, here or from the mirror
        // (`run_here`). A child lane's parent machine (`not_auto`) and a named machine are pinned: a
        // refusal there fails the spawn.
        let auto_picked = named.is_none() && not_auto.is_none();
        // A lane that falls back from its machine set its group's limit when it was first placed.
        let fallback = fell_back.is_some();
        let mut listed = None;
        // Round again after each wait for room, so a machine that has it by then is taken.
        let (placed, pinned_here) = 'room: loop {
        if may_wait && self.orch.borrow().is_waiting(&lane) {
            let generation = self.cached_held_generation();
            let lanes = generation.settings().get::<LanesSettings>();
            if let Some(why) = self.places_shortage(&request, self.cpu_sample.get(), lanes) {
                listed.get_or_insert_with(|| AdmissionWait::begin(self, &lane, false));
                self.wait_for_room(&lane, why).await?;
                continue;
            }
        }
        let mut placed = placed.clone();
        let mut pin_here = None;
        let mut candidates = Vec::new();
        let mut auto_why = String::new();
        let mut checked = None;
        if let Some(why) = fell_back.clone() {
            placed = why;
        } else if let Some(machine) = &named {
            candidates.push(machine.clone());
        } else if let Some(reason) = not_auto {
            match &parent_machine {
                Some(machine) => {
                    placed = format!("placed={machine} why=not auto-placed: {reason}");
                    candidates.push(machine.clone());
                }
                None => placed = format!("placed=local why=not auto-placed: {reason}"),
            }
        } else {
            let mut placement = self
                .auto_place(&lane, request.cwd.as_deref(), &brief_text, moved_base.clone())
                .await?;
            if let Some(reason) = gave_way {
                placement.why = format!(
                    "over the load ceiling, so \"{reason}\" gave way; {}",
                    placement.why
                );
            }
            placed = format!(
                "placed={} why={}",
                placement.machines.first().map_or("local", String::as_str),
                placement.why
            );
            auto_why = placement.why;
            candidates = placement.machines;
            // A busy peer behind this machine is still tried when this machine refuses the lane: busy only
            // reorders.
            if !placement.after_local.is_empty()
                && self
                    .local_refusal(request.resume.as_deref(), request.model.as_deref(), &request.chain, &seat, disk_floor_exempt)
                    .is_err()
            {
                candidates.extend(placement.after_local);
            }
            checked = placement.checked;
        }
        // The route a placed lane walks, resolved once and only when a machine is a candidate. Each candidate
        // must give one of the models it walks a credential before it takes the lane: the model the
        // spawn names, else the seat's route.
        let PlacedLaunch { chain, approval_mode: placed_approval_mode, role_routes } = if candidates.is_empty() {
            PlacedLaunch::default()
        } else {
            self.placed_launch(&request).await?
        };
        let models = match &request.model {
            Some(model) => vec![model.clone()],
            None => chain.clone(),
        };
        let mut refused = Vec::new();
        for machine in candidates {
            match self
                .place_checked(
                    &machine,
                    &seat,
                    request.cwd.as_deref(),
                    &brief_text,
                    models.clone(), request.write, checked.clone(),
                )
                .await
            {
                Ok(Placement::Remote(plan)) => {
                    if auto_picked {
                        placed = format!("placed={machine} why={auto_why}");
                        if !refused.is_empty() {
                            placed = format!("{placed}; refused first: {}", refused.join("; "));
                        }
                    }
                    // A cancel or a pause that settled this lane while it was placed has already ended it.
                    if !self.is_running(&lane) {
                        return Err(self.settled_refusal(&lane));
                    }
                    let playbook = playbook_name(&request.task).or_else(|| {
                        seat_default_playbook(&seat, &self.settings.get::<TaskSettings>())
                    });
                    let deliverable = lane_deliverable(&self.orch.borrow(), None, &request.task);
                    let plan = *plan;
                    self.end_room_wait(&lane);
                    let mut request = request;
                    if auto_picked {
                        let kept = Admission {
                            lane: lane.clone(),
                            request: request.clone(),
                            budget,
                            pin: Some(Pinned { base: plan.base().to_owned() }),
                            replay_key: replay_key.clone(),
                            named: None,
                            not_auto: None,
                            for_load: false,
                            parent_machine: None,
                            worktree_from: None,
                            seat: seat.clone(),
                            cwd: cwd.clone(),
                            local_checked: false,
                            disk_floor_exempt,
                            written: Box::pin(async { Ok(()) }),
                            fell_back: None,
                            waits: None,
                            may_wait,
                        };
                        self.run_here.borrow_mut().insert(lane.clone(), kept);
                    }
                    if request.approval_mode.is_none() {
                        request.approval_mode = placed_approval_mode;
                    }
                    // Only the request the machine is sent takes the routes: the row here and the spawn
                    // kept to run here keep this machine's settings.
                    request.role_routes = role_routes;
                    self.start_on(&lane, request, plan, chain.clone(), placed, playbook, deliverable)?;
                    // The saved start is on disk before the spawn is answered.
                    lane_files::written().await;
                    return Ok(lane);
                }
                Ok(Placement::Local { base }) => {
                    if machine != "local" {
                        placed = format!(
                            "placed=local why={machine} did not answer, remote.fallbackLocal runs it here"
                        );
                    }
                    pin_here = Some(Pinned { base });
                    break;
                }
                Err(failure) if auto_picked => {
                    let cooldown = Duration::from_secs(
                        self.settings.get::<RemoteSettings>().refusal_cooldown_secs,
                    );
                    self.refusals.borrow_mut().note(
                        &machine,
                        &failure,
                        checked.as_ref().map(|tree| tree.origin.as_str()),
                        Instant::now(),
                        cooldown,
                    );
                    eprintln!(
                        "frank-daemon: {machine} refused the auto-placed lane ({}); the next machine is tried",
                        failure.message
                    );
                    refused.push(format!("{machine}, which refused: {}", failure.message));
                    placed = format!(
                        "placed=local why=auto-placed on {}; {auto_why}",
                        refused.join("; ")
                    );
                }
                // A named or parent machine with every place taken is waited for.
                Err(failure) if may_wait && failure.refused && failure.code == Some(ErrorCode::Busy) => {
                    let why = format!("waits for {machine}: {}", failure.message);
                    listed.get_or_insert_with(|| AdmissionWait::begin(self, &lane, false));
                    self.wait_for_room(&lane, why).await?;
                    continue 'room;
                }
                Err(failure) => return Err(failure),
            }
        }
        if may_wait
            && let Some(why) = self.room_shortage(request.model.as_deref(), &request.chain, &seat, disk_floor_exempt)
        {
            listed.get_or_insert_with(|| AdmissionWait::begin(self, &lane, false));
            self.wait_for_room(&lane, why).await?;
            continue 'room;
        }
        break (placed, pin_here);
        };
        if let Some(base) = pinned_here {
            pin = Some(base);
        }
        drop(listed);
        self.end_room_wait(&lane);
        self.orch.borrow_mut().set_placed(&lane, placed);
        if !local_checked {
            self.local_refusal(
                request.resume.as_deref(),
                request.model.as_deref(),
                &request.chain,
                &seat,
                disk_floor_exempt,
            )?;
        }
        let LaneSpawn {
            delegation,
            task,
            verbatim,
            parent,
            label,
            queued_at_ms,
            model,
            model_grants: _,
            role_routes: _,
            chain: _,
            thinking,
            approval_mode,
            priority,
            write,
            agent,
            concurrency,
            transcripts,
            resume,
            board,
            profile,
            trust,
            machine: _,
            context,
            delegable,
            width,
            width_cap: _,
            review_head, gate_handoff: _, result_check: _, approval_target, reviewers, report_to,
            isolated,
            shared,
            tools,
            budget: _,
            revive,
            role: _,
            cwd: _,
            hub_cwd: _,
        } = request;
        let continued = fallback || revive.is_some() || resume.is_some();
        let revived_from = revive.map(|revive| revive.from);
        let transcripts = match transcripts {
            Some(dir) => dir,
            None => self.project_sessions(&cwd)?,
        };
        let worktree_owner = worktree_from.as_deref().map(|source| {
            let orch = self.orch.borrow();
            orch.lane_or_archived(source)
                .map_or_else(|| source.to_owned(), |row| super::resume::workspace_owner(&orch, &row))
        });
        let worktree_root = worktree_from
            .as_deref()
            .map(|source| {
                let orch = self.orch.borrow();
                orch.lane_or_archived(source).map_or_else(
                    || self.workspace_root.clone(),
                    |row| {
                        let owner = super::resume::workspace_owner(&orch, &row);
                        self.lane_root(&owner, &row)
                    },
                )
            })
            .unwrap_or_else(|| self.workspace_root.clone());
        // A revive of a lane whose worktree is gone starts a new checkout from the lane's branch tip,
        // below. Only a lane whose worktree and branch are both gone has nothing to start from, so
        // refuse that case first.
        if let Some(source) = worktree_from.as_deref()
            && let Some(owner) = worktree_owner.as_deref()
        {
            let unkept = !crate::orch::registry::worktree_kept(&worktree_root.join(owner), true);
            if unkept {
                let branch = self.orch.borrow().lane(source).and_then(|row| row.branch.clone());
                let (repo, lane_owner, row_branch) = (cwd.clone(), owner.to_owned(), branch.clone());
                let gone = tokio::task::spawn_blocking(move || {
                    crate::lane_workspace::lane_tip(&repo, &lane_owner, row_branch.as_deref()).is_err()
                })
                .await
                .map_err(|error| SpawnFailure {
                    code: None,
                    message: error.to_string(),
                    refused: false,
                })?;
                if gone {
                    return Err(SpawnFailure {
                        code: None,
                        message: format!(
                            "lane {source}'s worktree and its branch {} are both gone, so this revive has nothing to continue from",
                            crate::lanes::git_peer::workspace_branch(branch.as_deref(), owner)
                        ),
                        refused: true,
                    });
                }
            }
        }
        // A revive of a worktree lane starts its worktree at that lane's last commit, in the old
        // folder if it still stands or in a fresh checkout of the branch with the wip commit reapplied.
        let base_tip = match (worktree_from, pin.as_ref()) {
            (Some(from), None) => {
                let owner = worktree_owner.clone().unwrap_or_else(|| from.clone());
                let (source, lane_owner) = (cwd.clone(), owner.clone());
                let branch = self.orch.borrow().lane_or_archived(&from).and_then(|row| row.branch.clone());
                let tip = tokio::task::spawn_blocking(move || lane_tip(&source, &lane_owner, branch.as_deref()))
                    .await
                    .map_err(|error| SpawnFailure {
                        code: None,
                        message: error.to_string(),
                        refused: false,
                    })?
                    .map_err(|error| SpawnFailure::allocation(&error))?;
                Some((from, owner, tip))
            }
            _ => None,
        };
        let task = match &base_tip {
            Some((from, owner, tip)) => {
                let tmp = if !worktree_root.join(owner).join("tmp").is_dir() {
                    "was cleared when it settled, so files that lived only there are gone; unsaved work was saved to a bundle under data/lanes-kept"
                } else {
                    "is still there; check that a file is there before you rely on it"
                };
                format!(
                    "Lane {from} settled and its tmp dir ($TMPDIR) {tmp}. This lane's worktree is on frank/lane/{owner} at {tip}, the last commit {from} made.\n\n{task}"
                )
            }
            None => task,
        };
        let deliverable = lane_deliverable(&self.orch.borrow(), revived_from.as_deref(), &task);
        // A resumed lane's transcript already holds its brief. A verbatim task is a brief already, so it goes in unrendered, with the worker rules.
        let rendered = resume.is_none() && !verbatim;
        let task = if rendered {
            self.render_brief(
                &cwd,
                profile.as_deref(),
                trust,
                &seat,
                &task,
                delegable.as_deref(),
                width.as_deref(),
                reviewers.as_deref(),
                priority.as_deref(),
            )
            .await?
        } else if resume.is_none() {
            self.verbatim_brief(&cwd, profile.as_deref(), trust, task).await?
        } else {
            task
        };
        // A revive keeps its origin's playbook, since its own task may be a resume with no playbook line.
        let playbook = match &revived_from {
            Some(from) => self
                .orch
                .borrow()
                .lane_or_archived(from)
                .and_then(|row| row.playbook.clone()),
            None => playbook_name(&task).or_else(|| {
                seat_default_playbook(&seat, &self.settings.get::<TaskSettings>())
            }),
        };
        // A rendered brief carries its kind's report template under `# Report`, so the lane fills in the
        // headings in its yield. A resumed or verbatim brief is never rendered, so it gets none.
        let task = match report_kind(deliverable.as_deref(), playbook.as_deref()) {
            Some(kind) if rendered => {
                let (settings, agent_dir) = (self.settings.clone(), self.agent_dir.clone());
                tokio::task::spawn_blocking(move || brief_with_template(&settings, &agent_dir, &kind, task))
                    .await
                    .map_err(|error| SpawnFailure {
                        code: None,
                        message: format!("adding the report template to the brief did not finish: {error}"),
                        refused: false,
                    })?
            }
            _ => task,
        };
        let launch = model.clone();
        // The entry check is not the last word: placement and the workspace above can take a while,
        // and a reload's drain can begin meanwhile. A lane reserved after the handover listed the
        // running lanes would be settled at the exec instead of resumed, so refuse it here.
        if self.is_stopping() {
            return Err(Self::stopping_refusal());
        }
        self.orch.borrow_mut().amend_row(&lane, |row| {
            row.playbook = playbook;
            row.deliverable = deliverable;
        });
        // The lane's calls reach the index under the name the spawning `task` call journals them as.
        let lane_index = match (&concurrency, &agent) {
            (Some((session, _)), Some(agent)) => Some(format!("{session}#{agent}")),
            _ => None,
        };
        let board_parent = board.unwrap_or_else(|| lane.clone());
        if let Some(lead) = &parent
            && let Err(message) =
                frank_lanes::board::shared().record_lead(&board_parent, &lane, lead)
        {
            eprintln!("frank-daemon: lane {lane} board lead: {message}");
        }
        let source_root = self.source_root(&cwd);
        // A local verifier that gets its own tree starts it at the commit its brief names, and is refused
        // when that commit is unavailable. Not a `pin`, which would change placement and the review claim.
        // A revive of a verifier that ran in its parent's checkout stays there.
        let row_shares_checkout = self.orch.borrow().lane(&lane).is_some_and(|row| row.shares_checkout);
        // A revived reader that had a tree of its own gets one at the commit it stood at.
        let reader_head = self
            .resumed(resume.as_deref())
            .reader_tree(&self.workspace_root)
            .map(|(_, head)| head)
            .filter(|_| pin.is_none() && !write);
        let named_base = reader_head.or(review_head.filter(|head| {
            !head.is_empty()
                && seat == live.settings().get::<LanesSettings>().verifier_seat
                && (isolated || revived_from.is_some())
                && !shared
                && !row_shares_checkout
                && pin.is_none()
                && worktree_owner.is_none()
        }));
        // A full sha is already what git would answer, and one the checkout lacks passes as written
        // for allocation to fetch; only an abbreviation needs git.
        let named_base = match named_base {
            Some(head) if !(matches!(head.len(), 40 | 64) && head.bytes().all(|byte| byte.is_ascii_hexdigit())) => {
                let (dir, rev) = (cwd.clone(), head.clone());
                let full = tokio::task::spawn_blocking(move || frank_archive::session_archive::full_sha_in(&dir, &rev))
                    .await
                    .map_err(|error| SpawnFailure {
                        code: None,
                        message: error.to_string(),
                        refused: false,
                    })?;
                Some(full.unwrap_or(head))
            }
            named => named,
        };
        // Whether the spawn itself asked for a tree of the lane's own. A scheduled fire and a refill launch
        // set `isolated` themselves, so outside a repository they run where they are, as they did.
        let asked_own_tree = isolated
            && !(parent.is_none()
                && matches!(
                    self.recorded_trigger(&lane),
                    Some(LaneTrigger::Schedule | LaneTrigger::Pool)
                ));
        let resumed = self.resumed(resume.as_deref());
        let request = LaneWorkspaceRequest {
            isolated: isolated
                || named_base.is_some()
                || (write && !shared && !resumed.shared_lane(&self.workspace_root))
                || pin.is_some()
                || resumed.worktree_lane.is_some(),
            source: cwd.clone(),
            lane_id: lane.clone(),
            revived_from: revived_from.clone(),
            capability: if write {
                LaneCapability::Write
            } else {
                LaneCapability::ReadOnly
            },
            root: self.workspace_root.clone(),
            source_root,
            base: named_base
                .clone()
                .or_else(|| pin.as_ref().map(|pin| pin.base.clone()))
                .or_else(|| base_tip.map(|(_, _, tip)| tip)),
            settle: crate::lane_workspace::Settle::of(live.settings().get::<LanesSettings>()),
            fetch_timeout: self.fetch_timeout(),
            checkout_workers: self.settings.get::<LanesSettings>().checkout_workers,
        };
        // A write lane revived from a worktree lane reopens that lane's worktree on its branch. Allocating
        // would cut a new branch under the new id from the origin's tip instead.
        let worktree_origin = match (&revived_from, request.capability) {
            (Some(from), LaneCapability::Write) if resumed.worktree_lane.is_some() => {
                Some(from.clone())
            }
            _ => None,
        };
        let allocated = match worktree_origin {
            Some(origin_id) => self.allocate_revived(&lane, request, origin_id).await,
            None => tokio::task::spawn_blocking(move || LaneWorkspace::allocate_request(request)).await,
        };
        let workspace = match allocated {
            // Outside a repository a write lane is allocated in the checkout, which is not what it asked for.
            Ok(Ok(workspace)) if asked_own_tree && !workspace.has_worktree() => {
                return Err(SpawnFailure::allocation(&AllocError::ParentNotRepo(cwd)));
            }
            Ok(Ok(workspace)) => Some(workspace),
            // A reader that asked for no tree of its own, in a directory that is no repository, runs there.
            Ok(Err(AllocError::ParentNotRepo(_)))
                if !write && !asked_own_tree && pin.is_none() && named_base.is_none() =>
            {
                None
            }
            Ok(Err(error)) => return Err(SpawnFailure::allocation(&error)),
            Err(error) => {
                return Err(SpawnFailure {
                    code: None,
                    message: format!("lane workspace allocation did not finish: {error}"),
                    refused: false,
                });
            }
        };
        // The brief says where a write lane edits only now that the tree is allocated: a skeleton
        // cannot tell a lane's own worktree from a parent lane's, whose branch the lane would also
        // see. A read-only lane's skeleton already says it changes nothing.
        let section = if rendered && write {
            let review_seat = live.settings().get::<LanesSettings>().review_seat.clone();
            let lane_dir = workspace.as_ref().map_or(cwd.as_path(), |workspace| workspace.cwd());
            let project = self.project_landing(lane_dir).await;
            Some(self.lane_section(&lane, agent.as_deref(), &cwd, workspace.as_ref(), &review_seat, project))
        } else {
            None
        };
        // The last wait before the run's task exists. The two checks below come after it: an await between
        // them and the launch would let a cancel that lands there start the lane anyway.
        let (workspace, facts) = tokio::task::spawn_blocking(self.start_facts(&lane, workspace, write, section))
            .await
            .map_err(|error| SpawnFailure {
                code: None,
                message: format!("reading the lane's start commit and settings and writing its git settings did not finish: {error}"),
                refused: false,
            })?;
        // A stop that began during the allocation missed the check above, and the handover may already list
        // the running lanes without this one: refuse it before it goes live.
        if self.is_stopping() {
            return Err(Self::stopping_refusal());
        }
        // A cancel or a pause that settled this lane while it was admitted has already ended it: it starts
        // nothing. The workspace drops here and retires its worktree, and the refusal lets the caller release
        // its unit or re-queue its revive, rather than count the lane as started.
        if !self.is_running(&lane) {
            return Err(self.settled_refusal(&lane));
        }
        if write && let Some(workspace) = workspace.as_ref().filter(|workspace| workspace.has_worktree()) {
            self.worktrees.borrow_mut().insert(lane.clone(), workspace.cwd().to_path_buf());
            // What `record_head` records, from the tip read above: the row says the branch the daemon just made,
            // rather than waiting for the lane's first shell call.
            if let Some((branch, tip)) = facts.branch_tip { self.orch.borrow_mut().set_head(&lane, Some(branch), tip); }
            let start_head = workspace.start_sha().filter(|_| self.orch.borrow().lane(&lane).is_some_and(|row| row.start_head.is_none()));
            if let Some(start) = start_head { self.orch.borrow_mut().set_start_head(&lane, start.to_owned()); }
        }
        // The row's start head is what tells a revive that the reader had a tree. `set_start_head` keeps one
        // the row already has.
        if let Some(head) = facts.read_head { self.orch.borrow_mut().set_start_head(&lane, head); }
        let shell = self.lane_shell_with(&lane, workspace.as_ref(), write, &seat, priority.as_deref(), facts.git_config);
        // A revive whose saved work conflicted at allocation tells the lane in its first message:
        // conflict markers in the tree, the saved commit still on its wip ref.
        let task = match workspace
            .as_ref()
            .and_then(|workspace| workspace.wip_note())
        {
            Some(note) => format!("{note}\n\n{task}"),
            None => task,
        };
        // A read-only lane in a checkout behind its remote is told so.
        let task = match workspace
            .as_ref()
            .and_then(|workspace| workspace.behind_note())
        {
            Some(note) => format!("{note}\n\n{task}"),
            None => task,
        };
        let task = match facts.section {
            Some(section) => {
                let section = section?;
                // The section's job only reads the mark. A placed lane gets its own mark here, since
                // `mail_for` below marks none when `msg.enabled` is off.
                self.placed_here(&lane, agent.as_deref());
                format!("{task}\n\n{section}")
            }
            None => task,
        };
        let run_cwd = workspace
            .as_ref()
            .map_or_else(|| cwd.clone(), |workspace| workspace.cwd().to_path_buf());
        // Placed pinned briefs keep the mapped cwd (carrying the mapped subdirectory inside the
        // worktree, and preserved on resume), so cwd-relative inputs like `make -f Makefile` and
        // `./check.sh` keep working. Placed agent briefs carry repo-root markers resolved to the
        // absolute worktree root here (and saved resolved in the queued start); direct pins name
        // absolute paths in the mapped checkout, rewritten into `run_cwd`.
        let admitted_context = context.clone();
        let (task, context) = if pin.is_some()
            && let Some(tree) = workspace.as_ref().filter(|tree| tree.has_worktree()).and_then(LaneWorkspace::worktree)
        {
            if agent.is_some() {
                let resolve = |text| super::remote::from_repo_root(text, &tree, &run_cwd);
                (resolve(task), context.map(resolve))
            } else {
                let rewrite = |text| super::remote::in_worktree(text, &cwd, &run_cwd);
                (rewrite(task), context.map(rewrite))
            }
        } else {
            (task, context)
        };
        // An unpinned revive can inherit durable context written before markers were resolved at
        // admission; resolve those markers against its worktree (or repo root) without touching task.
        let (task, context) = if pin.is_none() && revived_from.is_some() && context.is_some() {
            let root = workspace
                .as_ref()
                .filter(|tree| tree.has_worktree())
                .and_then(LaneWorkspace::worktree)
                .or_else(|| {
                    let root = frank_rpc::project::project_root(&run_cwd);
                    root.join(".git").exists().then_some(root)
                });
            match (root, context) {
                (Some(root), Some(context)) => {
                    (task, Some(super::remote::from_repo_root(context, &root, &run_cwd)))
                }
                (_, context) => (task, context),
            }
        } else {
            (task, context)
        };
        if context.is_some() && admitted_context.as_deref() != context.as_deref() {
            self.orch.borrow().record_context(&lane, context.as_deref());
        }
        // `spawn_facts::brief_lines` named the source checkout before allocation; a placed brief's
        // `repo:` fact translates to `.`. Update only that fact, never a caller's literal relative
        // target such as `repo: org/other` or `repo: ./org/other`.
        let mut task = task;
        if rendered && agent.is_some() && workspace.as_ref().is_some_and(|tree| tree.has_worktree())
            && let Some((_, facts)) = task.rsplit_once("\ndeliverable: ")
            && let Some((_, line)) = facts.split_once('\n')
            && let Some(value) = line.strip_prefix("repo: ")
            && let Some(repo) = value.lines().next()
            && (repo == cwd.to_string_lossy() || (pin.is_some() && repo == "."))
        {
            let start = task.len() - value.len();
            task.replace_range(start..start + repo.len(), &run_cwd.to_string_lossy());
        }
        let model = self
            .orch
            .borrow()
            .lane(&lane)
            .and_then(|row| row.model.clone());
        let chain = self
            .orch
            .borrow()
            .lane(&lane)
            .map(|row| row.chain.clone())
            .unwrap_or_default();
        let mail = self
            .mail_for(&lane, &seat, model.as_deref(), &cwd, agent, parent, &label)
            .map(|mail| Self::report_sink(mail, report_to.as_deref()));
        let cancel = CancellationToken::new();
        let (report, _) = watch::channel::<Option<LaneReport>>(None);
        // A lane brought home from its mirror keeps the report its parent already waits on, and the
        // steers sent while it was admitted here.
        let (report, pending) = self
            .live
            .borrow_mut()
            .remove(&lane)
            .map_or_else(|| (report, Vec::new()), |mirror| (mirror.report, mirror.pending));
        self.live.borrow_mut().insert(
            lane.clone(),
            Live {
                cancel: cancel.clone(),
                chat: None,
                pending,
                steer_host: Some((run_cwd.clone(), profile.clone(), trust)),
                report,
                held: false,
                hold: None,
                step: None,
            },
        );
        self.counts
            .borrow_mut()
            .insert(lane.clone(), Counts::default());
        let (concurrency, group) = self.group_slots(concurrency, continued).unzip();
        let lane_folder = workspace
            .as_ref()
            .and_then(|workspace| workspace.lane_dir())
            .map(|dir| dir.to_path_buf());
        let job = Job {
            lane: lane.clone(),
            task,
            seat,
            model: launch,
            chain,
            thinking,
            approval_mode,
            approval_target,
            cwd: run_cwd,
            lane_folder,
            workspace,
            cancel,
            shell,
            mail,
            concurrency,
            queued_at_ms,
            lane_index,
            transcripts,
            resume,
            rerun_waits: false,
            board_parent,
            context,
            profile,
            trust,
            tools,
            jobs_journal: Some(self.journal_path(&lane)),
            // The row holds the caps admission clamped to what the ancestors have left. The
            // argument is only what the caller asked for, so a child that asks for more than its
            // parent has left still runs under the row.
            budget: lane_caps(
                self.orch
                    .borrow()
                    .lane(&lane)
                    .map_or(budget, |row| row.budget),
            ),
            ready: None,
            delegation,
        };
        let mut job = job;
        // Past every refusal that follows allocation (stopping, settled-while-admitted): the
        // applied saved work has its lane now, so the source wip ref can be consumed. A refusal
        // above dropped the workspace without this, leaving the ref for the retry.
        let consumed = job.workspace.as_mut().and_then(LaneWorkspace::consume_applied_wip);
        // Saved before the run starts, which may wait for a slot with nothing else on disk.
        self.store_queued(
            &lane,
            &queued::Queued {
                group,
                start: queued::QueuedStart::Local(Box::new(queued::LocalStart {
                    task: job.task.clone(),
                    thinking: job.thinking,
                    queued_at_ms: job.queued_at_ms,
                    transcripts: job.transcripts.clone(),
                    resume: job.resume.clone(),
                    board_parent: job.board_parent.clone(),
                    context: job.context.clone(),
                    delegation: job.delegation,
                    lane_index: job.lane_index.clone(),
                })),
            },
        );
        // One for the run and one for the answer. Neither is awaited before the run's task exists: the live
        // entry is in, so a caller dropped at an await here would leave a running lane with no run.
        let (saved_for_run, saved_for_answer) = (lane_files::written(), lane_files::written());
        let lane_run = job.lane.clone();
        let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("spawn_lane_run", frank_proc::process_groups::owned(
            self.lane_scope(),
            lane_run,
            async move {
                // Before the run, so the delete is over before this lane's own save reads the ref.
                if let Some(consumed) = consumed {
                    let _ = consumed.await;
                }
                saved_for_run.await;
                runtime.run(job).await;
            },
        ));
        saved_for_answer.await;
        Ok(lane)
    }

    /// The wire spawn path, shared by the `spawn_lane` op and the schedule fires: admit the request and
    /// return its lane's row, once a lane placed on a peer has started there or here.
    pub async fn spawn_request(
        self: &Rc<Self>,
        request: SpawnLaneRequest,
        disk_floor_exempt: bool,
    ) -> Result<LaneRow, SpawnFailure> {
        let lane = self.spawn_wire(request, disk_floor_exempt).await?;
        if lane.remote.is_some() {
            self.await_started(&lane.lane).await
        } else {
            Ok(lane)
        }
    }

    /// The wire form of [`spawn_lane`]: a budget from the request, and the lane's row back. The
    /// request's target resolves here, on the daemon that runs the lane: a `Repo` target becomes
    /// this machine's checkout of that repository, pinned to the commit it names.
    pub async fn spawn_wire(
        self: &Rc<Self>,
        request: SpawnLaneRequest,
        disk_floor_exempt: bool,
    ) -> Result<LaneRow, SpawnFailure> {
        let budget = Budget {
            max_requests: request.budget.max_requests,
            max_input_tokens: request.budget.max_input_tokens,
            max_output_tokens: request.budget.max_output_tokens,
            // A spawn that names `usdMicros: 0` means "no price cap"; Some(0) was enforced as a zero
            // cap, so reviewer/verifier children died at once with "cost ran out" (07:31Z, lanes
            // 109338-109352). Same rule as `lane_budget` in runtime.rs.
            max_usd_micros: request.budget.max_usd_micros.filter(|v| *v > 0),
            max_wall: request.budget.max_wall_secs.map(Duration::from_secs),
            max_account_usage: request.budget.max_account_usage,
        };
        // A spawn under a key the daemon has seen returns that lane and starts nothing, whatever its
        // target. A resume has no key: it revives the lane that ran under the same one.
        let resumes = matches!(
            &request.target,
            LaneTarget::Local {
                resume: Some(_),
                ..
            } | LaneTarget::Repo {
                resume: Some(_),
                ..
            }
        );
        // The explicit `key` replays on every target. An `agent` replays only a repo or machine
        // spawn: a local task child's agent id repeats across a daemon restart, so it would replay a
        // settled lane from before the restart. An empty key names no spawn.
        let agent_key = match &request.target {
            LaneTarget::Repo { .. } | LaneTarget::Machine { .. } => request.agent.as_deref(),
            _ => None,
        };
        let replay_key = if resumes {
            None
        } else {
            spawn_key(
                request
                    .concurrency
                    .as_ref()
                    .map(|(session, _)| session.as_str()),
                request
                    .key
                    .as_deref()
                    .filter(|key| !key.is_empty())
                    .or(agent_key.filter(|key| !key.is_empty())),
            )
        };
        let existing = replay_key.as_ref().and_then(|key| {
            self.orch
                .borrow()
                .lane_by_key(key)
                .map(|lane| lane.id.clone())
        });
        if let Some(lane) = existing {
            // The first spawn may still be admitting: wait for that admission to end, then for its saved start
            // to be on disk, so this replay never answers before the lane it names can be revived.
            self.admitted(&lane).await;
            lane_files::written().await;
            return self
                .row(&lane)
                .await
                .or_else(|| self.archived_row(&lane))
                .ok_or_else(|| format!("lane {lane} is missing").into());
        }
        let mut machine = None;
        let (cwd, transcripts, resume, pin) = match request.target {
            LaneTarget::Machine {
                machine: name,
                cwd,
                transcripts,
            } => {
                machine = Some(name);
                (cwd, transcripts, None, None)
            }
            LaneTarget::Local {
                cwd,
                transcripts,
                resume,
            } => (cwd, transcripts, resume, None),
            LaneTarget::Repo { repo, base, resume } => {
                // The `[repos]` map comes from the live generation's global settings layer, so a
                // mapping added after this daemon started counts without a restart; while a settings
                // file does not load, the map last parsed answers.
                let generation = self.live_generation().await.map_err(|error| SpawnFailure {
                    code: None,
                    message: error,
                    refused: false,
                })?;
                let checkout = generation
                    .setup
                    .global_only
                    .settings
                    .get::<ReposSettings>()
                    .checkout(&repo)
                    .ok_or_else(|| SpawnFailure {
                        code: Some(ErrorCode::RepoUnmapped),
                        message: format!(
                            "repository {repo} is not mapped on host {}: add it to [repos]",
                            self.host()
                        ),
                        refused: false,
                    })?
                    .to_path_buf();
                let transcripts = self.project_sessions(&checkout)?;
                let resume = match resume {
                    Some(id) => Some(
                        frank_session::session::SessionManager::find_by_id(&transcripts, &id)
                            .ok_or_else(|| {
                                format!("no session {id} in {}", transcripts.display())
                            })?,
                    ),
                    None => None,
                };
                (checkout, Some(transcripts), resume, Some(Pinned { base }))
            }
        };
        if let Some(level) = &request.priority {
            frank_settings::priority::check_level(&self.settings, level)?;
        }
        // The task tool's repeat refusal, weighed here so a wire spawn refuses a repeat of a
        // running, READY or landed lane in the resolved repository before admitting one.
        let role = request.role.clone().unwrap_or_default();
        let write = request.write;
        let agent_dir = self.agent_dir().to_path_buf();
        let settings = self.settings().clone();
        let repo = cwd.clone();
        let (read_settings, daemon) = self.last_settings_source();
        let text = request.task.clone();
        let goal = request.goal.clone();
        let owner = request.parent.clone();
        let now = i64::try_from(now_ms()).unwrap_or(i64::MAX);
        let refusal = tokio::task::spawn_blocking(move || {
            let last = super::last_good::last_in(&read_settings, Some(&daemon), &repo);
            // `gate.cargoRunner` is the repository's own; the daemon's settings are the global layer.
            let cargo_runner = if write {
                let setup = or_last(frank_runtime::runtime::setup::Setup::read_in(repo.clone(), None), &repo, last.as_deref())
                    .map_err(|error| std::io::Error::other(format!("reading the project's settings: {error:#}")))?;
                setup.loaded.settings.get::<GateSettings>().cargo_runner.clone()
            } else {
                String::new()
            };
            frank_tools_lanes::tools::task::brief_check_repeat::wire_repeat_refusal(
                &agent_dir,
                &settings,
                &repo,
                &role,
                write,
                &text,
                goal.as_deref(),
                owner.as_deref(),
                now,
                &cargo_runner,
            )
        })
        .await;
        match refusal {
            Ok(Ok(Some(line))) => {
                return Err(SpawnFailure {
                    code: None,
                    message: format!("spawn refused: {line}"),
                    refused: true,
                });
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                return Err(SpawnFailure {
                    code: None,
                    message: format!("spawn refused: writer repeat check failed: {error}"),
                    refused: true,
                });
            }
            Err(error) => {
                return Err(SpawnFailure {
                    code: None,
                    message: format!("spawn refused: writer repeat check failed: {error}"),
                    refused: true,
                });
            }
        }
        // A goal renders into the brief when the lane is admitted. A request without one carries its text already: a client's rendered brief, or a bare task, which runs as it is.
        let (task, verbatim) = match request.goal {
            Some(goal) => (goal, false),
            None => (request.task, true),
        };
        let spawn = LaneSpawn {
            task,
            verbatim,
            role: request.role,
            parent: request.parent,
            label: request.label.unwrap_or_default(),
            report_to: request.report_to,
            trust: request.trust,
            queued_at_ms: request.queued_at_ms,
            model: request.model,
            model_grants: request.model_grants,
            role_routes: request.role_routes,
            // A wire spawn carries the chain its placer resolved into the lane's row.
            chain: request.chain,
            thinking: request.thinking,
            approval_mode: request.approval_mode,
            priority: request.priority,
            write: request.write,
            cwd: Some(cwd),
            agent: request.agent,
            concurrency: request.concurrency,
            transcripts,
            resume,
            board: None,
            profile: request.profile,
            machine,
            context: request.context,
            delegable: request.delegable,
            width: request.width,
            width_cap: request.width_cap,
            reviewers: request.reviewers,
            delegation: request.delegation,
            isolated: request.isolated,
            shared: request.shared,
            gate_handoff: request.gate_handoff,
            result_check: request.result_check,
            approval_target: request.approval_target,
            tools: request.tools,
            // The caps travel as `budget` above, the value admission stores, and the chat reads
            // them back off the row. Only the price cap as sent is carried here: `enroll` must tell
            // `0` (no price cap) from unset, and `budget` above holds `None` for both.
            budget: SpawnBudget {
                usd_micros: request.budget.max_usd_micros,
                ..SpawnBudget::default()
            },
            review_head: request.review_head,
            revive: request.revive,
            hub_cwd: request.hub_cwd,
        };
        let cpu = self.cpu_sample.get();
        let owned_key = if let Some(key) = replay_key.clone() {
            match self.hold_key(&key).await {
                HeldKey::Lane(id) => {
                    return self
                        .row(&id)
                        .await
                        .or_else(|| self.archived_row(&id))
                        .ok_or_else(|| format!("lane {id} is missing").into());
                }
                HeldKey::Owner => Some(key),
            }
        } else {
            None
        };
        let tags = (request.experiment.is_some() || request.arm.is_some() || request.plan.is_some())
            .then(|| crate::orch::SpawnTags { experiment: request.experiment, arm: request.arm, plan: request.plan });
        let admitted = self
            .admit(spawn, budget, pin, cpu, owned_key.clone(), tags, disk_floor_exempt, request.trigger, request.starter.as_deref())
            .await;
        if let Some(key) = &owned_key {
            if let Ok(lane) = &admitted {
                self.orch.borrow_mut().set_key(lane, key.clone());
            }
            self.finish_key(key, admitted.as_deref().ok());
        }
        let lane = admitted?;
        self.row(&lane)
            .await
            .ok_or_else(|| format!("lane {lane} is missing right after it spawned").into())
    }
}

/// `task` without the playbook block the `task` tool's `sent_body` put at its start, or all of `task`
/// when it does not start with one. A body with its own `</playbook>` line leaves the rest in.
fn without_playbook_block(task: &str) -> &str {
    task.strip_prefix("playbook: ")
        .and_then(|rest| rest.split_once('\n'))
        .and_then(|(_, rest)| rest.strip_prefix("The full text of playbooks/"))
        .and_then(|rest| rest.split_once('\n'))
        .and_then(|(_, rest)| rest.strip_prefix("<playbook>\n"))
        .and_then(|body| body.split_once("\n</playbook>\n"))
        .map_or(task, |(_, after)| after)
}
