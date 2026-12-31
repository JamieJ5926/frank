use super::*;
use crate::lanes::activity::Slots;
use crate::orch::registry::Lane;
use crate::registry::Registry;
use frank_panel_wire::{LaneActivity, LaneInfo, SessionRowView};
use super::load::Load;
use std::collections::HashSet;

/// One lane the panel document last carried, reused while its record and `key` are unchanged.
pub(super) struct PanelLane {
    key: PanelKey,
    info: Arc<LaneInfo>,
}

/// The inputs of a settled local lane's `LaneInfo` that are not read off the record the stamp
/// covers and are not compared against the kept `LaneInfo` itself.
#[derive(PartialEq)]
struct PanelKey {
    stamp: Option<u64>,
    successor: Option<String>,
    parent_successor: Option<String>,
    /// The disk probe `Lane::revivable_in`, taken on every publish.
    revivable: bool,
    settled_report_bytes: usize,
    request_progress: bool,
    /// Whether the launcher's children ledger says the lane's result reached it.
    delivered: bool,
}

/// Whether a refusal is one of the answers `not_running` gives: the lane is settled, archived or not
/// known, so no run is left to stop. Read from the text, which every build of a peer sends.
pub(super) fn holds_no_run(refusal: &str) -> bool {
    refusal.ends_with(frank_types::LANE_NOT_RUNNING)
        || refusal.ends_with(frank_types::LANE_ARCHIVED)
        || refusal.starts_with(frank_types::LANE_UNKNOWN)
}

/// Raises `lane`'s peaks to `load`.
fn record_peak(
    peaks: &mut BTreeMap<String, frank_rpc::protocol::LaneProcs>,
    lane: String,
    load: Load,
) {
    let seen = peaks.entry(lane).or_default();
    seen.cpu_secs = seen.cpu_secs.max(load.secs);
    seen.peak_rss = seen.peak_rss.max(load.rss_kib / 1024);
    seen.compile_cpu_secs = seen.compile_cpu_secs.max(load.compile_secs);
    seen.compile_peak_rss = seen.compile_peak_rss.max(load.compile_rss_kib / 1024);
}

impl LaneRuntime {
    /// The build-slot records a roster read sees: the live holds in the slot dir and the waiting tickets
    /// in its queue. A missing dir reads none. The files are read off the daemon thread.
    pub(crate) async fn slots(&self) -> Slots {
        let slot_dir = self.slot_dir();
        let queue_dir = self.slot_queue_dir();
        on_own_thread("frank-lanes-slots", move || Slots::read(slot_dir.as_deref(), queue_dir.as_deref()))
            .await
            .unwrap_or_default()
    }

    /// The daemon's lane and tree forecast rows for `Op::Status`, read from the roster, the archive
    /// and the spend accounting the daemon holds.
    pub fn forecast(&self) -> Vec<frank_rpc::protocol::ForecastRow> {
        self.orch.borrow().forecast_rows()
    }

    /// The level each lane with a live chat runs at now, keyed by lane id. A lane's record keeps the
    /// level its last turn wrote, so a level changed mid-run reaches a roster row only through here.
    fn live_thinking(&self) -> BTreeMap<String, Option<String>> {
        self.live
            .borrow()
            .iter()
            .filter_map(|(lane, live)| {
                let chat = live.chat.as_ref()?;
                Some((lane.clone(), effective_thinking(chat)))
            })
            .collect()
    }

    pub(super) fn not_running(&self, lane: &str) -> String {
        if self.orch.borrow().lane(lane).is_some() {
            format!("lane {lane} {}", frank_types::LANE_NOT_RUNNING)
        } else {
            self.missing_lane(lane)
        }
    }

    /// The answer for a lane id the roster does not hold: the archive's wording when the archive
    /// has the lane, the unknown-lane wording otherwise.
    pub(super) fn missing_lane(&self, lane: &str) -> String {
        let orch = self.orch.borrow();
        if orch.lane(lane).is_none() && orch.archived(lane).is_some() {
            format!("lane {lane} {}", frank_types::LANE_ARCHIVED)
        } else {
            format!("{}{lane}", frank_types::LANE_UNKNOWN)
        }
    }

    /// The registry's session rows, each session's running children counted from the roster in memory.
    /// A lane counts under its parent, and one with no parent under the session whose `task` call started it.
    /// It builds no lane row. The lease reads for each row's `build` run after this, on their own thread
    /// in the `Sessions` arm (crates/frank-daemon/src/server.rs), not on the blocking pool, so lanes that
    /// fill the pool as they start or end cannot delay it.
    pub fn session_rows(&self, registry: &Registry) -> Vec<SessionRowView> {
        let orch = self.orch.borrow();
        let roster = orch.roster();
        registry.sessions(roster.iter().map(|lane| (lane.parent.as_deref().or(lane.session.as_deref()), lane.state)))
    }

    /// Every lane in admission order, as the wire rows, with the `delivered` mark read off the
    /// ledgers. The disk reads a list needs (the pending process settings edit, the build slots, the
    /// running lanes' process loads and the delivered ledgers) all run on one thread: while lanes
    /// end in a burst, the one runtime thread serves a thousand settle tasks, so an answer that
    /// hands work off once waits for that thread once instead of once per read.
    pub(crate) async fn list_rows(
        &self,
        sessions: &[agent_tree::Session],
        apply: Arc<crate::panel_reads::ProcessSettings>,
        ledgers: BTreeSet<PathBuf>,
    ) -> (Vec<LaneRow>, HashSet<String>) {
        let running = self
            .orch
            .borrow()
            .roster()
            .iter()
            .any(|lane| lane.state == LaneState::Running && lane.remote.is_none());
        let slot_dir = self.slot_dir();
        let queue_dir = self.slot_queue_dir();
        let compile = self.settings.get::<LanesSettings>().compile_commands.clone();
        let poll_secs = self.settings.get::<frank_settings::panel::PanelSettings>().process_poll_secs;
        let cache = Arc::clone(&self.process_table);
        let (slots, sums, delivered) = on_own_thread("frank-lanes-read", move || {
            apply.apply_edits();
            let slots = Slots::read(slot_dir.as_deref(), queue_dir.as_deref());
            let sums = if running {
                lane_loads(
                    &frank_proc::process_groups::group_owners(),
                    &process_table_cached(&cache, poll_secs),
                    &compile,
                )
            } else {
                BTreeMap::new()
            };
            let delivered = crate::panel_reads::delivered_lanes(&ledgers);
            (slots, sums, delivered)
        })
        .await
        .unwrap_or_default();
        let rows = self.rows_with(sessions, &slots, &sums);
        (rows, delivered)
    }

    /// Every lane in admission order, as the wire rows.
    pub async fn rows(&self, sessions: &[agent_tree::Session]) -> Vec<LaneRow> {
        let slots = self.slots().await;
        let running = self
            .orch
            .borrow()
            .roster()
            .iter()
            .any(|lane| lane.state == LaneState::Running && lane.remote.is_none());
        let sums = self.sample_loads(running).await;
        self.rows_with(sessions, &slots, &sums)
    }

    /// The process loads of the lanes, when `running` says a local lane is running. A remote lane's
    /// children run on the peer daemon, so the local ps sees none of them and the row keeps the
    /// dashes. The read runs off the daemon thread: ps on that thread would stop every session, the
    /// way git is kept off it.
    async fn sample_loads(&self, running: bool) -> BTreeMap<String, Load> {
        if !running {
            return BTreeMap::new();
        }
        let compile = self
            .settings
            .get::<LanesSettings>()
            .compile_commands
            .clone();
        let poll_secs = self
            .settings
            .get::<frank_settings::panel::PanelSettings>()
            .process_poll_secs;
        let cache = Arc::clone(&self.process_table);
        on_own_thread("frank-lanes-loads", move || {
            lane_loads(
                &frank_proc::process_groups::group_owners(),
                &process_table_cached(&cache, poll_secs),
                &compile,
            )
        })
        .await
        .unwrap_or_default()
    }

    /// [`LaneRuntime::list_rows`] with the disk reads already taken: the roster's rows from the build
    /// slots `slots` and the process loads `sums`, with the peers' lanes after them.
    fn rows_with(
        &self,
        sessions: &[agent_tree::Session],
        slots: &Slots,
        sums: &BTreeMap<String, Load>,
    ) -> Vec<LaneRow> {
        let (mut rows, review_heads) = {
            let orch = self.orch.borrow();
            let counts = self.counts.borrow();
            let live_thinking = self.live_thinking();
            (
                agent_tree::rows(
                    &orch,
                    &counts,
                    &live_thinking,
                    sessions,
                    slots,
                    self.host(),
                    self.settings.get::<LanesSettings>().stall_secs,
                    self.settings.get::<LanesSettings>().big_request_bytes,
                    &self.workspace_root,
                ),
                orch.roster()
                    .into_iter()
                    .map(|lane| (lane.id.clone(), lane.review_head.clone()))
                    .collect::<std::collections::HashMap<String, String>>(),
            )
        };
        let lanes_running = rows
            .iter()
            .filter(|r| r.state == LaneState::Running && r.remote.is_none())
            .count();
        let footprint = frank_proc::process_groups::phys_footprint(std::process::id());
        let share = footprint.map(|bytes| bytes / lanes_running.max(1) as u64);
        let live = self.live.borrow();
        let mut peaks = self.peaks.borrow_mut();
        for row in &mut rows {
            row.review_head = review_heads.get(&row.lane).cloned().unwrap_or_default();
            row.throttled = row.state == LaneState::Running && self.is_throttled(&row.lane);
            if row.state == LaneState::Running {
                if row.remote.is_none() {
                    row.step = self.step_at(&row.lane);
                    let load = sums.get(&row.lane).copied().unwrap_or_default();
                    row.cpu = Some(load.cpu);
                    row.rss = Some(load.rss_kib / 1024);
                    row.in_daemon = live
                        .get(&row.lane)
                        .and_then(|live| live.chat.as_ref())
                        .map(|chat| chat.resident_bytes());
                    row.daemon_footprint = share;
                    record_peak(&mut peaks, row.lane.clone(), load);
                }
            } else {
                row.calls = self.collected_calls(&self.orch.borrow(), &row.lane);
            }
            row.procs = peaks.get(&row.lane).copied();
        }
        // The peers' lanes join this daemon's roster: each peer's top-level running lanes, and a
        // placed lane's children, which run on its peer and are listed under its row.
        rows.extend(self.peer_lanes());
        rows.extend(self.peer_children());
        rows
    }

    /// The folders whose children ledger can name a settled roster lane: the one its transcript sits in, which is
    /// its launcher session's, and its parent lane's own.
    pub(crate) fn ledger_dirs(&self) -> BTreeSet<PathBuf> {
        let orch = self.orch.borrow();
        let mut dirs = BTreeSet::new();
        for row in orch.roster() {
            let lane: &Lane = &row;
            if !lane.state.is_settled() {
                continue;
            }
            dirs.extend(lane.transcript.as_deref().and_then(Path::parent).map(Path::to_path_buf));
            dirs.extend(
                lane.parent
                    .as_deref()
                    .and_then(|parent| orch.lane(parent)?.transcript.as_deref())
                    .map(|transcript| transcript.with_extension("")),
            );
        }
        dirs
    }

    /// Every listed lane as the panel document carries it, in `rows` order: the roster, then the
    /// peers' lanes. A settled local lane whose inputs are unchanged since it was last built is
    /// not built again, and its row is shared with the one kept, not copied. `delivered` names the lanes
    /// whose result reached their launcher; only a settled one is marked. Also keeps the running
    /// lanes' peaks, as `rows` does.
    pub(crate) async fn panel_lanes(
        &self,
        sessions: &[agent_tree::Session],
        slots: &Slots,
        delivered: &HashSet<String>,
    ) -> Vec<Arc<LaneInfo>> {
        let settled_report_bytes = self.settled_report_bytes();
        let request_progress = self.settings.get::<LanesSettings>().request_progress;
        let excerpt_chars = self
            .settings
            .get::<frank_settings::msg::MsgSettings>()
            .pointer_excerpt_chars;
        let info = |rows: &[LaneRow]| {
            crate::feed::lane_infos(rows, settled_report_bytes, excerpt_chars, request_progress, &[])
        };
        // Every entry is stored in the block that read its record, so none carries a stamp newer
        // than what it was built from, whatever changes during the await below.
        let (mut lanes, running) = {
            let orch = self.orch.borrow();
            let counts = self.counts.borrow();
            let live_thinking = self.live_thinking();
            let builder = agent_tree::RowBuilder::new(
                &orch,
                &counts,
                &live_thinking,
                sessions,
                slots,
                self.host(),
                self.settings.get::<LanesSettings>().stall_secs,
                self.settings.get::<LanesSettings>().big_request_bytes,
                &self.workspace_root,
            );
            let mut cache = self.panel_cache.borrow_mut();
            cache.retain(|lane, _| orch.lane(lane).is_some());
            let mut running = Vec::new();
            let mut lanes = Vec::new();
            for row in orch.roster() {
                let lane: &Lane = &row;
                let runs_here = lane.state == LaneState::Running && lane.remote.is_none();
                if runs_here {
                    running.push(lane.id.clone());
                }
                let delivered = lane.state.is_settled() && delivered.contains(&lane.id);
                // A running or mirror lane, or one still showing a reply or an open request,
                // changes with no write to its record.
                let settled = lane.state.is_settled()
                    && lane.remote.is_none()
                    && counts.get(&lane.id).is_none_or(|counts| {
                        counts.live.no_blocks() && counts.inflight.snapshot().is_none()
                    });
                if !settled {
                    let mut row = builder.build(lane);
                    if runs_here {
                        row.step = self.step_at(&lane.id);
                    }
                    lanes.extend(info(&[row]).into_iter().map(|mut built| {
                        built.delivered = delivered;
                        Arc::new(built)
                    }));
                    continue;
                }
                let key = PanelKey {
                    stamp: orch.stamp(&lane.id),
                    successor: builder.successors.get(&lane.id).cloned(),
                    parent_successor: lane
                        .parent
                        .as_deref()
                        .and_then(|parent| builder.successors.get(parent))
                        .cloned(),
                    revivable: lane.revivable_in(&self.workspace_root),
                    settled_report_bytes,
                    request_progress,
                    delivered,
                };
                if let Some(kept) = cache.get(&lane.id)
                    && kept.key == key
                    && kept.info.thinking
                        == *live_thinking.get(&lane.id).unwrap_or(&lane.thinking)
                    && kept.info.last_tool.as_ref()
                        == counts
                            .get(&lane.id)
                            .and_then(|counts| counts.last_tool.as_ref())
                    && kept.info.session_cwd.as_deref()
                        == agent_tree::row_session(lane, sessions)
                            .1
                            .map(|session| session.cwd.to_string_lossy())
                            .as_deref()
                    // A lane that names no project has it read off the disk.
                    && (lane.project.is_some()
                        || kept.info.project.as_deref()
                            == lane
                                .cwd
                                .as_deref()
                                .map(frank_rpc::project::project_root)
                                .as_deref()
                                .map(Path::to_string_lossy)
                                .as_deref())
                {
                    lanes.push(Arc::clone(&kept.info));
                    continue;
                }
                if let Some(mut built) = info(&[builder.build(lane)]).pop() {
                    built.delivered = delivered;
                    let built = Arc::new(built);
                    // The meter can open a request between the check above and the build.
                    if built.streaming.is_none() && built.request.is_none() {
                        let kept = PanelLane { key, info: Arc::clone(&built) };
                        cache.insert(lane.id.clone(), kept);
                    }
                    lanes.push(built);
                }
            }
            (lanes, running)
        };
        let sums = self.sample_loads(!running.is_empty()).await;
        {
            let mut peaks = self.peaks.borrow_mut();
            for lane in running {
                let load = sums.get(&lane).copied().unwrap_or_default();
                if let Some(info) = lanes.iter_mut().find(|info| info.id == lane) {
                    // A running lane's row is never cached, so this is its only holder.
                    let info = Arc::make_mut(info);
                    info.cpu = Some(load.cpu.round() as u32);
                    info.rss = Some(load.rss_kib / 1024);
                }
                record_peak(&mut peaks, lane, load);
            }
        }
        let mut peers = self.peer_lanes();
        peers.extend(self.peer_children());
        lanes.extend(info(&peers).into_iter().map(Arc::new));
        lanes
    }

    /// The model calls a finished lane and the `task` children under it made. A descendant's calls
    /// carry its id path below `lane` in `Call::lane` (`kid` or `kid.grandkid`), so the session
    /// that called `task` journals them as `<session>#<lane's id>.<path>`.
    pub(super) fn collected_calls(&self, orch: &Orch, lane: &str) -> Vec<frank_types::Call> {
        let counts = self.counts.borrow();
        let ids = self.task_born.borrow();
        let mut calls = counts
            .get(lane)
            .map(|counts| counts.calls.clone())
            .unwrap_or_default();
        let id_of = |child: &str| ids.get(child).cloned().unwrap_or_else(|| child.to_owned());
        let mut pending: Vec<(String, String)> = orch
            .children_of(lane)
            .into_iter()
            .map(|child| (id_of(&child.id), child.id.clone()))
            .collect();
        pending.reverse();
        while let Some((path, child)) = pending.pop() {
            if let Some(found) = counts.get(&child) {
                calls.extend(found.calls.iter().cloned().map(|mut call| {
                    call.lane = Some(path.clone());
                    call
                }));
            }
            let mut below: Vec<(String, String)> = orch
                .children_of(&child)
                .into_iter()
                .map(|grand| (format!("{path}.{}", id_of(&grand.id)), grand.id.clone()))
                .collect();
            below.reverse();
            pending.extend(below);
        }
        calls
    }

    /// One lane's wire row, the way `rows` builds it. Only a lane that has stopped carries calls,
    /// so only then are its descendants read. Only a running lane has an activity, so only then are
    /// the build slots read; a lane the roster retires during that read answers from the archive.
    pub async fn row(&self, lane: &str) -> Option<LaneRow> {
        let running = self.orch.borrow().lane(lane)?.state == LaneState::Running;
        let slots = if running {
            self.slots().await
        } else {
            Slots::default()
        };
        let mut row = {
            let orch = self.orch.borrow();
            let counts = self.counts.borrow();
            let Some(found) = orch.lane(lane) else {
                return self.archived_row(lane);
            };
            // `agent_tree::row` reads only this lane's entry of `live_thinking`.
            let live_thinking: BTreeMap<_, _> = self
                .live
                .borrow()
                .get(lane)
                .and_then(|live| live.chat.as_ref())
                .map(|chat| (lane.to_owned(), effective_thinking(chat)))
                .into_iter()
                .collect();
            let mut row = agent_tree::row(
                found,
                counts.get(lane),
                &live_thinking,
                self.host(),
                self.settings.get::<LanesSettings>().stall_secs,
                self.settings.get::<LanesSettings>().big_request_bytes,
                true,
                &slots,
                &self.workspace_root,
                orch.spawn_tags(lane),
            );
            row.held = orch.held(lane);
            let successors = orch.successors();
            agent_tree::supersede(&successors, found, &mut row);
            row.review_head = found.review_head.clone();
            row.live = counts
                .get(lane)
                .map(|counts| counts.live.snapshot(counts.turns))
                .filter(|live| !live.is_empty());
            let stall_secs = self.settings.get::<LanesSettings>().stall_secs;
            if let Some(child) =
                agent_tree::blocked_wait_of(&orch, &counts, &successors, found, stall_secs)
            {
                agent_tree::mark_blocked(&child, &mut row);
            }
            row
        };
        if row.state == LaneState::Running {
            row.step = self.step_at(lane);
        } else {
            row.calls = self.collected_calls(&self.orch.borrow(), lane);
        }
        Some(row)
    }

    /// One retired lane's wire row from the archive, `listed` false: `frank lane show` answers for it.
    pub fn archived_row(&self, lane: &str) -> Option<LaneRow> {
        let orch = self.orch.borrow();
        let found = orch.archived(lane)?;
        let mut row = agent_tree::row(
            &found,
            None,
            // A retired lane has no live chat, so its record's level stands.
            &BTreeMap::new(),
            self.host(),
            self.settings.get::<LanesSettings>().stall_secs,
            self.settings.get::<LanesSettings>().big_request_bytes,
            false,
            // A retired lane is not running, so no build record is read for it.
            &Slots::default(),
            &self.workspace_root,
            orch.spawn_tags(lane),
        );
        row.review_head = found.review_head.clone();
        Some(row)
    }

    /// Drop the per-lane state of the lanes the roster retired since the last call: their counts,
    /// peaks, `task` ids and usage baselines, and their agent in each hub.
    pub(super) fn forget_retired(&self) {
        let retired = self.orch.borrow_mut().take_retired();
        if retired.is_empty() {
            return;
        }
        let hubs = self.mail_hubs(None).unwrap_or_default();
        for lane in &retired {
            self.counts.borrow_mut().remove(lane);
            self.peaks.borrow_mut().remove(lane);
            self.task_born.borrow_mut().remove(lane);
            self.usage_base.borrow_mut().remove(lane);
            for hub in &hubs {
                hub.forget_agent(lane);
            }
        }
    }

    /// `frank lane forget`: move one settled lane from the roster into the archive, whatever pins
    /// it, then drop its per-lane state as a retire does. A running lane is refused.
    pub async fn forget(&self, lane: &str) -> Result<(), String> {
        let (snapshot, written) = self.orch.borrow_mut().forget(lane)?;
        written.await?;
        self.orch.borrow_mut().finish_forget(lane, &snapshot)?;
        self.forget_retired();
        Ok(())
    }

    /// What a lane has done so far: the model it was admitted with and the counts its events have
    /// reached. `None` for a lane neither the roster nor the archive holds. `stalled` is the lane's own
    /// flag, not the blocked-wait mark `row` puts on a parent, so a `task` wait never returns a lane that
    /// is blocked on its own stalled children.
    pub fn progress(&self, lane: &str) -> Option<LaneProgress> {
        let successor = self.orch.borrow().successor_of(lane);
        let slots = self.read_slots();
        self.progress_with(lane, successor, &slots)
    }

    /// [`LaneRuntime::progress`] for each of `lanes`, in the order asked. The successors and the
    /// build-slot records are read once for all of them, not once per lane.
    pub fn progress_all(&self, lanes: &[&str]) -> Vec<Option<LaneProgress>> {
        let successors = self.orch.borrow().successors();
        let slots = self.read_slots();
        lanes
            .iter()
            .map(|lane| self.progress_with(*lane, successors.get(*lane).cloned(), &slots))
            .collect()
    }

    /// The build-slot records a progress read sees, read on the daemon thread like `agent_tree::row`'s
    /// slots so a `task` wait's activity word agrees with the lane list.
    fn read_slots(&self) -> Slots {
        Slots::read(self.slot_dir().as_deref(), self.slot_queue_dir().as_deref())
    }

    /// [`LaneRuntime::progress`] with the lane's successor and the slot records already read.
    fn progress_with(
        &self,
        lane: &str,
        successor: Option<String>,
        slots: &Slots,
    ) -> Option<LaneProgress> {
        let stall_secs = self.settings.get::<LanesSettings>().stall_secs;
        let (model, transcript, action, tokens, state, stalled) = {
            let orch = self.orch.borrow();
            let row = orch.lane_or_archived(lane)?;
            let stalled =
                agent_tree::is_own_stalled(&row, self.counts.borrow().get(lane), stall_secs);
            (
                row.model.clone(),
                row.transcript.clone(),
                row.action.clone(),
                row.tokens,
                row.state,
                stalled,
            )
        };
        let counts = self.counts.borrow();
        let counts = counts.get(lane);
        let reason = counts.and_then(|counts| counts.provider_wait.as_deref());
        // A mirror's host reports its activity through `peer_activity`, the same fallback `agent_tree::row`
        // uses, so a helper placed on a peer waiting on its own children is not rederived as working here.
        let activity = match crate::lanes::activity::derive(lane, state, counts, slots) {
            Some(working @ LaneActivity::Working { job: None }) => Some(
                counts
                    .and_then(|counts| counts.peer_activity.clone())
                    .unwrap_or(working),
            ),
            other => other,
        };
        let activity_word = activity.map(|activity| activity.word(reason).to_owned());
        let live_tool = counts.and_then(|counts| {
            counts.live_tool(counts.last_tool_id.as_deref(), counts.last_tool.as_ref())
        });
        Some(LaneProgress {
            model,
            turns: counts.map_or(0, |counts| counts.turns),
            tools: counts.map_or(0, |counts| counts.tools),
            last_tool: counts.and_then(|counts| counts.last_tool.clone()),
            transcript,
            action: Some(action).filter(|word| !word.is_empty()),
            tokens,
            state,
            stalled,
            inflight_since: counts
                .and_then(|counts| counts.inflight.snapshot().map(|s| s.since_ms))
                .or_else(|| counts.and_then(|counts| counts.peer_inflight_since)),
            tool_since: live_tool
                .as_ref()
                .map(|(since, _)| *since)
                .or_else(|| counts.and_then(|counts| counts.peer_tool_since)),
            active_tool: live_tool
                .and_then(|(_, tool)| tool)
                .or_else(|| counts.and_then(|counts| counts.peer_active_tool.clone())),
            activity_word,
            successor,
        })
    }

    /// The roster lanes still running that carry a review head, in admission order: the
    /// same-head same-model reviewer rows a launcher counts before spawning another. The
    /// roster's only live state is `Running` (a lane is reserved `Running`, admission
    /// included), so running, queued and pending lanes are exactly the `Running` ones.
    pub fn running_lanes(&self) -> Vec<RunningLane> {
        self.orch
            .borrow()
            .roster()
            .into_iter()
            .filter(|lane| lane.state == LaneState::Running && !lane.review_head.is_empty())
            .map(|lane| RunningLane {
                lane: lane.id.clone(),
                seat: lane.seat.clone(),
                model: lane.model.clone().unwrap_or_default(),
                review_head: lane.review_head.clone(),
            })
            .collect()
    }

    /// The background jobs of the lane chats this daemon runs; a mirrored lane's jobs are on its own machine.
    pub(crate) fn job_summaries(&self) -> Vec<frank_tools::jobs::JobSummary> {
        let live = self.live.borrow();
        live.values().filter_map(|live| live.chat.as_ref()).flat_map(|chat| chat.job_summaries()).collect()
    }

    /// The ids of the lanes whose parent is `parent`, in admission order.
    pub fn owned_by(&self, parent: &str) -> Vec<String> {
        self.orch
            .borrow()
            .known_rows()
            .filter(|lane| lane.parent.as_deref() == Some(parent))
            .map(|lane| lane.id.clone())
            .collect()
    }
}
