//! The `agent://<id>` path of the `write` tool: a live child's lane takes the text as a steer,
//! and a finished child is revived from its saved session and keeps its id.

use frank_settings::factory::FactorySettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::task::TaskSettings;
use frank_settings::tools::ToolsSettings;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;

use anyhow::{Result, anyhow, bail};
use frank_loader::{Seat, Seats};
use frank_session::session::SessionManager;
use frank_session::session::lane_report::REVIEW_ROUND;
use frank_session::session::store::flush_transcript_writer;
use frank_session::session::store_caps::resolve_transcript;
use frank_types::{LaneState, Usage};

use crate::msg::AgentState;
use frank_lanes::children::{
    ChildHandle, ChildId, ChildMessenger, ChildResult, ChildRow, ChildStatus, LaneReport, LaneSpawn,
    LaneSpawnError, LaneSpawner, Revive, Reviver,
};

use super::Subagents;
use super::adopt::Ending;
use super::agents;
use super::cancel;
use super::child::failed;
use super::names::{check_spawn, unknown_agent_message};

/// Whether `lane`, whose row write failed, never ran: the daemon settled it Failed because its reservation
/// was not stored. Ask only after `persisted` returned that error, which waits for the reservation's result.
pub(super) async fn never_ran(spawner: &dyn LaneSpawner, lane: &str) -> bool {
    // `follow` answers at once for a settled lane and would wait on a running one.
    spawner.progress(lane).is_some_and(|seen| seen.state == LaneState::Failed)
        && spawner
            .follow(lane)
            .await
            .is_ok_and(|report| report.error.is_some_and(|error| error.starts_with("lane store write failed")))
}

/// What a finished child left behind for its revive: the session file the new lane resumes, and the
/// lane the child last ran on, which the daemon checks as the revive's source.
struct SavedSource<'a> {
    transcript: Option<PathBuf>,
    prior_lane: Option<&'a str>,
    /// The model the child's lane was launched on, so the revive runs on it and not the seat default.
    /// Only what a task item named rides here; it goes out as the spawn's `model`.
    model: Option<&'a str>,
    /// The model the child's last run ended on when no model was named: the workers-line or
    /// seat-resolved model it actually ran on. It rides as the spawn's preferred first `chain`
    /// entry, never as `model`, so the daemon records no launch model and the lane keeps its
    /// provider-fallback eligibility.
    ended_with: Option<&'a str>,
    /// The priority the child's settled brief carried, so the revive exports it again.
    /// `None` when the source holds no brief, and the seat row decides instead.
    brief: Option<&'a str>,
    /// Whether the child's last run settled completed, with its report.
    settled: bool,
}

impl Subagents {
    /// Starts the lane that resumes `child`'s saved `transcript` on `seat` with `text`, and attaches
    /// that lane to the child. A revive and a reviewer's verdict steer both start their lane here.
    /// `Err` holds the message the child's row settles with; `LaneSpawnError::Unknown` means a lane
    /// may have started all the same.
    pub(super) fn spawn_revive(
        &self,
        child: &ChildId,
        seat: &Seat,
        text: &str,
        transcript: &Path,
        prior_lane: Option<&str>,
        model: Option<&str>,
        ended_with: Option<&str>,
        priority: Option<&str>,
    ) -> Result<String, LaneSpawnError> {
        let spawner = self.lane_spawner().ok_or_else(|| {
            "no lane spawner: this mode does not run children on the daemon".to_owned()
        })?;
        let host = self.source.current();
        let settings = host.settings();
        // Every revive (a steer, a rework round, a verdict retry) passes the same switched-off and
        // spawn-list check a fresh spawn does.
        check_spawn(
            self.spawn_policy.borrow().as_ref(),
            &self.spawner_seat.borrow(),
            self.delegation(),
            seat,
            &settings.get::<ToolsSettings>().reader_roles,
            &settings.get::<LanesSettings>().review_seat,
            &settings.enabled_agents,
            settings.get::<FactorySettings>().enabled,
        )?;
        let defaults = host
            .resolve_tool_names(&settings.default_tools)
            .map_err(|error| format!("{error:#}"))?;
        let id = child.as_str();
        let ceiling = self.ceiling();
        // The same answer a fresh spawn gets, so a `write(research/**)` seat revives with no new
        // worktree or branch.
        let write = super::brief_check::seat_scope(
            host.catalog(),
            Some(seat),
            &defaults,
            &settings.get::<ToolsSettings>().reader_roles,
            ceiling.as_deref(),
        ) == super::brief_check::Scope::Writer;
        // A revived reviewer/verifier still reviews the head its saved session's brief named, so
        // the roster row carries it (as `start_child` records it at first launch); without it a
        // second session's running check cannot see this lane and launches a duplicate review.
        let review_head = if super::spawn_text::reviews_or_verifies(
            &seat.name,
            &settings.get::<LanesSettings>().review_seat,
        ) {
            super::brief_check::effective_brief(Some(transcript), None).and_then(|text| {
                frank_archive::session_archive::head_sha_of(&text)
                    .ok()
                    .flatten()
            })
        } else {
            None
        };
        let spawned = spawner
            .spawn(LaneSpawn {
                task: text.to_owned(),
                verbatim: true,
                delegation: Some(self.delegation()),
                gate_handoff: self.child_gate_handoff(),
                result_check: false,
                approval_target: self.approval_target(),
                role: Some(seat.name.clone()),
                parent: None,
                label: id.to_owned(),
                report_to: None,
                trust: None,
                // This revive path has no queue instant to forward.
                queued_at_ms: None,
                model: model.map(str::to_owned),
                model_grants: BTreeMap::new(),
                role_routes: BTreeMap::new(),
                // A named model owns the spawn alone; an ended-with model only heads the
                // route, so the lane records no launch model and stays fallback-eligible. The rest
                // of the seat's resolved route follows it: a chain of the ended-with model alone
                // would replace the seat route, leaving no fallback when it is down (F2).
                chain: ended_with
                    .map(|model| {
                        let mut chain = vec![model.to_owned()];
                        for id in self.launch_models(&*host, seat) {
                            if !chain.contains(&id) {
                                chain.push(id);
                            }
                        }
                        chain
                    })
                    .unwrap_or_default(),
                thinking: None,
                approval_mode: self.approval_mode(),
                priority: priority.map(str::to_owned),
                write,
                isolated: false,
                shared: false,
                cwd: Some(host.cwd().to_path_buf()),
                hub_cwd: Some(host.cwd().to_path_buf()),
                agent: Some(id.to_owned()),
                concurrency: self.journal.borrow().as_ref().map(|session| {
                    (
                        session.borrow().header().id.clone(),
                        settings.get::<TaskSettings>().max_concurrency,
                    )
                }),
                transcripts: self.children_dir(),
                resume: Some(transcript.to_path_buf()),
                board: self
                    .board
                    .borrow()
                    .as_ref()
                    .map(|mount| mount.parent.clone()),
                profile: host.profile_override().map(str::to_owned),
                machine: None,
                context: None,
                delegable: None,
                width: None,
                width_cap: None,
                reviewers: None,
                tools: ceiling.map(|names| {
                    names
                        .into_iter()
                        .map(|name| name.as_str().to_owned())
                        .collect()
                }),
                budget: frank_lanes::children::SpawnBudget::default(),
                // The lane the child last ran on is the source the daemon checks; a child with none
                // recorded is revived unchecked, as before.
                review_head,
                revive: prior_lane.map(|from| Revive::new(from.to_owned(), Reviver::Task)),
            })?;
        self.children.attach_lane(child, &spawned.lane);
        self.note(frank_archive::child_ledger::Record::Start {
            id: id.to_owned(),
            lane: spawned.lane.clone(),
            seat: seat.name.clone(),
            model: model.map(str::to_owned),
            label: self.named_label_raw(id),
            at: agents::now_ms(),
        });
        Ok(spawned.lane)
    }

    /// Revives a finished child: a new lane on the same seat runs the child's own saved session, so
    /// the new run carries the history it had, and its result reaches the parent like any `task`
    /// result. The child keeps its id.
    fn revive_child(
        &self,
        owner: Option<&ChildId>,
        id: &str,
        seat_name: &str,
        saved: SavedSource<'_>,
        text: &str,
        disk_seats: Option<&Seats>,
    ) -> Result<Option<String>> {
        let SavedSource {
            transcript,
            prior_lane,
            model,
            ended_with,
            brief,
            settled,
        } = saved;
        // A child whose lane never ran left no session: its brief starts it, with the message after it.
        let asked = transcript.is_none().then(|| self.asked.borrow().get(id).cloned()).flatten();
        // A child refused before its start has no seat on its row yet.
        let seat_name = asked.as_ref().and_then(|asked| asked.role.as_deref()).unwrap_or(seat_name);
        if seat_name.is_empty() {
            bail!("{id} has no seat recorded, so it cannot be revived; start a new child");
        }
        // `message_child` reads the seats off the runtime thread and calls again.
        let Some(disk_seats) = disk_seats else {
            return Ok(None);
        };
        let host = self.source.current();
        let settings = host.settings();
        let seat = disk_seats
            .seats
            .iter()
            .find(|seat| seat.name == seat_name)
            .ok_or_else(|| {
                let spawnable = self.spawnable_seats(
                    disk_seats,
                    &settings.get::<ToolsSettings>().reader_roles,
                    &settings.get::<LanesSettings>().review_seat,
                    &settings.enabled_agents,
                    settings.get::<FactorySettings>().enabled,
                );
                anyhow!("{}", unknown_agent_message(seat_name, disk_seats, &spawnable))
            })?;
        if let Some(asked) = asked.clone() {
            return self.start_again(owner, id, seat, asked, text).map(Some);
        }
        let transcript = transcript.ok_or_else(|| {
            anyhow!("{id} has no saved session, so it cannot be revived; start a new child")
        })?;
        let spawner = self.lane_spawner().ok_or_else(|| {
            anyhow!("no lane spawner: this mode does not run children on the daemon")
        })?;
        // A parent's message to a reviewer that settled with a report starts a new review. Every other
        // revival continues the review it interrupted, so only this one is marked.
        if settled && seat.name == settings.get::<LanesSettings>().review_seat && resolve_transcript(&transcript).is_some() {
            SessionManager::open(&transcript)?.append_custom(REVIEW_ROUND, "")?;
            flush_transcript_writer();
        }
        let handle = self.children.reopen(owner, id)?;
        let priority = self.revive_priority_for(brief, seat_name);
        let lane = match self.spawn_revive(&handle.id, seat, text, &transcript, prior_lane, model, ended_with, priority.as_deref()) {
            Ok(lane) => lane,
            Err(error) => {
                // A revive that never got a lane settles the child failed, so its row does not
                // stay running with nothing behind it.
                let mut result = self.unstarted_result(&handle.id, seat, text, error.message());
                result.transcript = Some(transcript);
                self.note_end(&result);
                let message = result.output.clone();
                self.children.settle(&handle.id, result);
                bail!("{id} could not be revived: {message}");
            }
        };
        self.follow_revived(owner, seat, text, &handle, lane, Some(transcript), spawner);
        Ok(Some(format!("Revived {id} from its saved session")))
    }

    /// Spawns the lane a child that never ran was asked for.
    fn start_again(
        &self,
        owner: Option<&ChildId>,
        id: &str,
        seat: &Seat,
        mut asked: LaneSpawn,
        text: &str,
    ) -> Result<String> {
        let spawner = self.lane_spawner().ok_or_else(|| {
            anyhow!("no lane spawner: this mode does not run children on the daemon")
        })?;
        asked.task = format!("{}\n\n{text}", asked.task);
        asked.queued_at_ms = Some(agents::now_ms() as i64);
        let model = asked.model.clone();
        let handle = self.children.reopen(owner, id)?;
        let spawned = match spawner.spawn(asked) {
            Ok(spawned) => spawned,
            Err(error) => {
                let result = self.unstarted_result(&handle.id, seat, text, error.message());
                self.children.settle(&handle.id, result);
                bail!("{id} could not be started: {}", error.message());
            }
        };
        self.children.attach_lane(&handle.id, &spawned.lane);
        self.note(frank_archive::child_ledger::Record::Start {
            id: id.to_owned(),
            lane: spawned.lane.clone(),
            seat: seat.name.clone(),
            model,
            label: self.named_label_raw(id),
            at: agents::now_ms(),
        });
        self.follow_revived(owner, seat, text, &handle, spawned.lane, None, spawner);
        Ok(format!("Started {id} with its brief and this message"))
    }

    fn unstarted_result(&self, id: &ChildId, seat: &Seat, text: &str, message: &str) -> ChildResult {
        let (status, output, error) = failed(message.to_owned());
        ChildResult {
            index: 0,
            id: id.clone(),
            name: None,
            agent: seat.name.clone(),
            task: text.to_owned(),
            model: String::new(),
            status,
            output,
            data: None,
            error,
            duration_ms: 0,
            turns: 0,
            tool_count: 0,
            usage: Usage::default(),
            transcript: None,
            lane: None,
            action: None,
            tokens: None,
            brief: None,
        }
    }

    /// Lists a child whose new lane the daemon took as running and settles its next result.
    fn follow_revived(
        &self,
        owner: Option<&ChildId>,
        seat: &Seat,
        text: &str,
        handle: &ChildHandle,
        lane: String,
        transcript: Option<PathBuf>,
        spawner: Rc<dyn LaneSpawner>,
    ) {
        let id = handle.id.as_str();
        self.children.mark_started(&handle.id);
        let hub = self.hub();
        if let Some(hub) = &hub {
            let root = hub.root();
            let parent = owner.map_or(root.as_str(), ChildId::as_str);
            hub.open_agent(id, Some(parent), id);
            hub.bind_agent(id, &seat.name, "");
            hub.set_state(id, AgentState::Running);
            hub.set_activity(id, "working");
        }
        let ending = Ending {
            child: handle.id.clone(),
            lane: lane.clone(),
            seat: seat.name.clone(),
            task: text.to_owned(),
            transcript,
            began_ms: agents::now_ms(),
            ended_ms: None,
        };
        let settling = self.settling(hub);
        let cancel = handle.cancel.clone();
        let session = self
            .journal
            .borrow()
            .as_ref()
            .map(|journal| journal.borrow().header().id.clone());
        tokio::task::spawn_local(async move {
            let followed = cancel::follow(spawner.as_ref(), &lane, session.as_deref(), &cancel).await;
            settling.finish(ending, followed).await;
        });
    }

    /// Steer `lane` on the daemon. The daemon is the truth for steer-vs-revive: it either holds the
    /// lane as running or it does not. `Ok(None)` when there is no lane or no spawner, or the daemon
    /// reports no running lane by that name (`not_running` in the daemon's lane runtime), so the caller
    /// revives instead. Any other refusal is an error.
    pub(crate) fn steer_live(&self, id: &str, lane: Option<&str>, text: &str) -> Result<Option<String>> {
        let Some(lane) = lane else {
            return Ok(None);
        };
        let Some(spawner) = self.lane_spawner() else {
            return Ok(None);
        };
        match spawner.send(lane, text) {
            Ok(()) => Ok(Some(format!("Message sent to {id}"))),
            Err(error)
                if error.ends_with(frank_types::LANE_NOT_RUNNING)
                    || error.ends_with(frank_types::LANE_ARCHIVED)
                    || error.starts_with(frank_types::LANE_UNKNOWN) =>
            {
                Ok(None)
            }
            Err(error) => Err(anyhow!("{id}: {error}")),
        }
    }

    /// Follows a child whose row is settled but whose lane the daemon still holds: the steer
    /// above woke it, so its next result settles into this registry like any `task` result.
    fn follow_woken(&self, owner: Option<&ChildId>, id: &str, row: &ChildRow) -> Result<()> {
        let Some(lane) = row.lane.as_deref() else {
            return Ok(());
        };
        let Some(spawner) = self.lane_spawner() else {
            return Ok(());
        };
        let handle = self.children.reopen(owner, id)?;
        self.children.attach_lane(&handle.id, lane);
        self.children.mark_started(&handle.id);
        let ending = Ending {
            child: handle.id.clone(),
            lane: lane.to_owned(),
            seat: row.seat.clone(),
            task: String::new(),
            transcript: None,
            began_ms: agents::now_ms(),
            ended_ms: None,
        };
        let settling = self.settling(None);
        let cancel = handle.cancel.clone();
        let spawner = Rc::clone(&spawner);
        let lane = lane.to_owned();
        let session = self
            .journal
            .borrow()
            .as_ref()
            .map(|journal| journal.borrow().header().id.clone());
        tokio::task::spawn_local(async move {
            let followed = cancel::follow(spawner.as_ref(), &lane, session.as_deref(), &cancel).await;
            settling.finish(ending, followed).await;
        });
        Ok(())
    }

    /// The one rework round a reviewer's FAIL gives an implementer: `spawn_revive` on the child's own
    /// saved `transcript`, with the findings the landing refusal carried, so the child fixes what was
    /// found on the work it already did instead of the unit being dropped. `finished` is the child's
    /// result text: the refusal the landing hold appended is read from it, and the round's outcome is
    /// appended to it.
    ///
    /// The bound is one round per lane, and it is the `review-rework` marker beside the transcript's
    /// child ledger: the marker is written before the lane starts, and a refusal that comes back a
    /// second time finds it and starts no round, the same for a rework that is itself refused. A
    /// refused start gives the round back; a lost reply or timeout keeps it spent, since the lane may
    /// be running.
    pub(super) async fn rework_after_review(
        &self,
        finished: &mut String,
        child: &ChildId,
        seat: &Seat,
        report: Option<&LaneReport>,
        prior_lane: Option<&str>,
    ) {
        let Some((word, findings)) = super::land::held_review_verdict_of(finished) else {
            return;
        };
        let Some(transcript) = report.and_then(|report| report.transcript.as_deref()) else {
            return;
        };
        let model = report.and_then(|report| report.model.as_deref());
        let priority_brief = self
            .children
            .row(child.as_str())
            .and_then(|row| row.phase.result().and_then(|result| result.brief.clone()));
        let write_mark = self.lane_spawner().map_or(0, |spawner| spawner.write_mark());
        let mut round = self.rework_round(child, seat, &word, &findings, transcript, prior_lane, model, priority_brief.as_deref());
        // The round is named only once its lane's row is stored.
        if let Ok(lane) = &round
            && let Some(spawner) = self.lane_spawner()
            && let Err(message) = spawner.persisted(write_mark, std::slice::from_ref(lane)).await
        {
            // A lane that never ran gives its round back, like any refused start.
            round = Err(if never_ran(spawner.as_ref(), lane).await {
                super::land::give_back_rework_round(transcript);
                format!("lane {lane} failed to launch and never ran: {message}")
            } else {
                format!("lane {lane} is running, but {message}")
            });
        }
        finished.push_str("\n\n");
        finished.push_str(&match round {
            Ok(revived) => format!(
                "rework round {revived}: the implementer resumes its own session on the findings"
            ),
            Err(why) => format!("no rework round: {why}"),
        });
    }

    /// `rework_after_review`'s guarded start: the marker check, the marker write, then `spawn_revive`.
    /// `Err` is why no round started, or that its start was not confirmed; only a refused start gives
    /// the marker back.
    #[allow(clippy::too_many_arguments)]
    fn rework_round(
        &self,
        child: &ChildId,
        seat: &Seat,
        word: &str,
        findings: &str,
        transcript: &Path,
        prior_lane: Option<&str>,
        model: Option<&str>,
        brief: Option<&str>,
    ) -> Result<String, String> {
        super::land::take_rework_round(transcript, findings)?;
        let text = super::land::rework_text_for(word, findings);
        let priority = self.revive_priority_for(brief, &seat.name);
        // The rework's `report.model` is the model the run actually ran on, named or resolved;
        // it goes out as `model` exactly as before, with no chain head.
        self.spawn_revive(child, seat, &text, transcript, prior_lane, model, None, priority.as_deref())
            .map_err(|error| {
                if matches!(error, LaneSpawnError::Failed(_) | LaneSpawnError::BadRecord(_)) {
                    super::land::give_back_rework_round(transcript);
                }
                error.message().to_owned()
            })
    }

    /// The priority a revive of `seat` exports: the settled child's `brief` re-parsed, else the seat's
    /// `task.seatPriority` row. Unknown brief levels fall back (see `revive_priority` in spawn.rs).
    pub(super) fn revive_priority_for(&self, brief: Option<&str>, seat: &str) -> Option<String> {
        let host = self.source.current();
        let settings = host.settings();
        super::spawn::revive_priority(settings, brief, settings.get::<TaskSettings>(), seat)
    }

    /// The model `id` was asked to run on, from its latest ledger start: only what a task item
    /// named, `None` when it named none. A `Start` record written from this stays a
    /// raw named-only record (see `adopt.rs`'s `follow_successor`), so a later read never
    /// mistakes the model a run ended on for the model it was named.
    pub(super) fn named_model_raw(&self, id: &str) -> Option<String> {
        self.children_dir()
            .into_iter()
            .flat_map(|dir| frank_archive::child_ledger::read(&dir))
            .find(|entry| entry.id == id)
            .and_then(|entry| entry.named_model.clone())
    }

    /// The explicit label `id` was given, from its latest ledger start: only what a task item
    /// named, `None` when it named none. Read beside `named_model_raw`, so a Start written from
    /// this keeps the label the ledger already holds.
    pub(super) fn named_label_raw(&self, id: &str) -> Option<String> {
        self.children_dir()
            .into_iter()
            .flat_map(|dir| frank_archive::child_ledger::read(&dir))
            .find(|entry| entry.id == id)
            .and_then(|entry| entry.label)
    }

    /// The model a revive of `id` launches on: what the task item named when it named one, else,
    /// split, what its last run ended with — `(named, ended_with)`, exactly one of them `Some`.
    /// The named half goes out as the spawn's `model`; the ended-with half only heads its `chain`
    /// (see `SavedSource`), so no launch model is recorded for a seat-resolved child.
    pub(super) fn revive_model(&self, id: &str) -> (Option<String>, Option<String>) {
        self.children_dir()
            .into_iter()
            .flat_map(|dir| frank_archive::child_ledger::read(&dir))
            .find(|entry| entry.id == id)
            .map(|entry| match entry.named_model {
                Some(named) => (Some(named), None),
                None => (None, entry.model.clone()),
            })
            .unwrap_or_default()
    }

    /// A ledger entry split the same way `revive_model` splits `id`'s: the named model it
    /// carries, else the model its run ended with, the other half `None`.
    pub(super) fn revive_model_of(
        entry: &frank_archive::child_ledger::ChildEntry,
    ) -> (Option<&str>, Option<&str>) {
        match entry.named_model.as_deref() {
            Some(named) => (Some(named), None),
            None => (None, entry.model.as_deref()),
        }
    }
}

/// The `agent://<id>` path of the `write` tool: sends text to a child of this session. A live
/// child's lane takes it as a steer, and a finished one is revived from its saved session.
impl Subagents {
    /// One pass of `message_child`, with no await between the row read and the reopen. `None` means
    /// the child has to be revived and `disk_seats` was not given; nothing was sent or changed.
    fn message_once(
        &self,
        owner: Option<&ChildId>,
        id: &str,
        text: &str,
        disk_seats: Option<&Seats>,
    ) -> Result<Option<String>> {
        let row = self.children.addressed(owner, id)?;
        let Some(row) = row else {
            // A child this session's registry no longer holds, such as one a daemon restart
            // forgot, is read back from the ledger beside its session file.
            let entry = self
                .children_dir()
                .into_iter()
                .flat_map(|dir| frank_archive::child_ledger::read(&dir))
                .find(|entry| entry.id == id);
            return match entry {
                Some(entry) => {
                    // The registry is empty after a handover. The ledger names the lane, and it
                    // has no transcript until the lane ends, so reviving here refuses a child
                    // the daemon still has running. The daemon's lane state decides.
                    if let Some(sent) = self.steer_live(id, entry.lane.as_deref(), text)? {
                        return Ok(Some(sent));
                    }
                    // The steer above answers only for a live lane, so the lane ended; its row
                    // still holds the session file it wrote, which an End-less ledger row lacks.
                    // `hub list_agents` shows that row as finished with the daemon's transcript,
                    // so the revive reads the same source instead of refusing a child the row
                    // says can be revived.
                    let (named, ended_with) = Self::revive_model_of(&entry);
                    let (named, ended_with) =
                        (named.map(str::to_owned), ended_with.map(str::to_owned));
                    let transcript = entry.transcript.or_else(|| {
                        let spawner = self.lane_spawner()?;
                        let lane = entry.lane.as_deref()?;
                        spawner
                            .progress(lane)
                            .and_then(|progress| progress.transcript)
                    });
                    let saved = SavedSource {
                        settled: ChildStatus::from_word(&entry.status) == Some(ChildStatus::Completed),
                        transcript,
                        prior_lane: entry.lane.as_deref(),
                        model: named.as_deref(),
                        ended_with: ended_with.as_deref(),
                        brief: None,
                    };
                    self.revive_child(owner, id, &entry.seat, saved, text, disk_seats)
                }
                None => bail!("unknown child {id}"),
            };
        };
        if row.phase.result().is_some() {
            // A settled row can still name a lane the daemon holds: a poll error during a
            // handover settles a registry row the daemon resumed, and a child the hold kept
            // wakes on the steer. The daemon decides, the same way the ledger branch does: a
            // live lane steers and is followed again, only a lane the daemon no longer reports
            // running revives.
            if let Some(sent) = self.steer_live(id, row.lane.as_deref(), text)? {
                self.follow_woken(owner, id, &row)?;
                return Ok(Some(sent));
            }
            let result = row.phase.result();
            let transcript = result.and_then(|result| result.transcript.clone());
            let brief = result.and_then(|result| result.brief.clone());
            let (named, ended_with) = self.revive_model(id);
            let newest = row.lane.as_deref().map(|lane| self.newest_lane(lane));
            let saved = SavedSource {
                settled: result.is_some_and(|result| result.status == ChildStatus::Completed),
                transcript,
                prior_lane: newest.as_deref(),
                model: named.as_deref(),
                ended_with: ended_with.as_deref(),
                brief: brief.as_deref(),
            };
            return self.revive_child(owner, id, &row.seat, saved, text, disk_seats);
        }
        let lane = row
            .lane
            .ok_or_else(|| anyhow!("{id} has no lane yet: its spawn has not returned"))?;
        let lane = self.newest_lane(&lane);
        let spawner = self.lane_spawner().ok_or_else(|| {
            anyhow!("no lane spawner: this mode does not run children on the daemon")
        })?;
        match spawner.send(&lane, text) {
            Ok(()) => Ok(Some(format!("Message sent to {id}"))),
            // The lane may have ended between the row read and the send.
            Err(error) => match self.children.row(id).and_then(|row| {
                row.phase
                    .result()
                    .and_then(|result| result.transcript.clone())
            }) {
                Some(transcript) => {
                    let (named, ended_with) = self.revive_model(id);
                    let brief = self
                        .children
                        .row(id)
                        .and_then(|row| row.phase.result().and_then(|result| result.brief.clone()));
                    let saved = SavedSource {
                        settled: self.children.row(id).is_some_and(|row| {
                            row.phase.result().is_some_and(|result| result.status == ChildStatus::Completed)
                        }),
                        transcript: Some(transcript),
                        prior_lane: Some(lane.as_str()),
                        model: named.as_deref(),
                        ended_with: ended_with.as_deref(),
                        brief: brief.as_deref(),
                    };
                    self.revive_child(owner, id, &row.seat, saved, text, disk_seats)
                }
                None => Err(anyhow!("{id}: {error}")),
            },
        }
    }
}

impl ChildMessenger for Subagents {
    fn message_child<'a>(
        &'a self,
        owner: Option<&'a ChildId>,
        id: &'a str,
        text: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + 'a>> {
        Box::pin(async move {
            if let Some(sent) = self.message_once(owner, id, text, None)? {
                return Ok(sent);
            }
            let (disk_seats, _) = self.source.current().task_check_inputs().await;
            self.message_once(owner, id, text, Some(&disk_seats))?
                .ok_or_else(|| anyhow!("{id} could not be revived"))
        })
    }
}
