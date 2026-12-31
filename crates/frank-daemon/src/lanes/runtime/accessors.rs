//! Construction, state getters, and the queries the orchestrator, refill and wire ops read.

use super::*;
use crate::lanes::activity::Slots;
use crate::lanes::refill_switch::RefillSwitch;
use crate::lanes::report_file::{self, ReportFile};
use crate::orch::registry::Lane;
use crate::orch::resolve::reload_if_moved;
use frank_session::session::store::read_header;
use std::time::Instant;

mod lane_budget;
mod seat_follow;
pub(crate) mod stale_batch;
pub(crate) mod stale_batch_close; // pool close for landed stale batches

impl LaneRuntime {
    /// The seat names this daemon's agent dir loads, for the status a placing daemon reads.
    pub fn seat_names(&self) -> Vec<String> {
        self.orch.borrow().seat_names()
    }

    /// The approval mode this daemon's held generation loads, for `Op::Status`.
    pub fn placed_settings(&self) -> Option<frank_types::ApprovalMode> {
        self.orch.borrow().placed_settings()
    }

    /// The anthropic account labels this daemon's held generation loads, for `Op::Status`.
    pub fn anthropic_accounts(&self) -> Vec<String> {
        self.orch.borrow().anthropic_accounts()
    }

    /// One seat-list refresh: the input stamp is read and, when it moved, the config is reloaded on a
    /// blocking thread, and the new generation is installed here. Nothing on the event loop reads files.
    /// Then running unpinned lanes follow a seat whose model changed (`follow_seats`).
    /// One refresh runs at a time; a tick during one does nothing. A reload that moved the settings is
    /// recorded in the settings change log on the same blocking thread (`settings_watch`).
    pub(crate) fn refresh_seat_names(self: &Rc<Self>, watch: &Arc<crate::lanes::settings_watch::Watch>) {
        if self.seat_refresh_busy.replace(true) {
            return;
        }
        let Some((source, held, stamps)) = self.orch.borrow().seat_refresh_source() else {
            self.seat_refresh_busy.set(false);
            return;
        };
        let rt = Rc::clone(self);
        let read = Arc::clone(&self.read_settings);
        let watch = Arc::clone(watch);
        crate::slow_step::spawn_named("accessors_seat_refresh", async move {
            let worker = Arc::clone(&source);
            let reloaded = tokio::task::spawn_blocking(move || {
                super::last_good::reread_moved(&read);
                let reloaded = reload_if_moved(&worker, held, &stamps);
                if let Some((next, _)) = &reloaded {
                    watch.record_reload(&worker, next);
                }
                reloaded
            })
            .await;
            match reloaded {
                Ok(Some((next, now))) => rt.orch.borrow().install_seats(&source, next, now),
                Ok(None) => {}
                Err(error) => eprintln!("frank-daemon: seat refresh failed: {error}"),
            }
            rt.follow_seats().await;
            rt.seat_refresh_busy.set(false);
        });
    }

    /// The generation the seat resolver holds, which the ssh forwards reconcile against. `None` for a
    /// resolver built with `new`.
    pub fn held_generation(&self) -> Option<Arc<Generation>> {
        self.orch
            .borrow()
            .seat_refresh_source()
            .map(|(generation, _, _)| generation)
    }

    /// The lanes root: the dir each lane's `<id>` dir and its `wt/` worktree sit under.
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// The caps a steer is held to before a lane's chat exists, and a held steer during a compaction.
    pub fn steer_caps(&self) -> SteerCaps {
        self.steer_caps
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        orch: Orch,
        workspace_root: PathBuf,
        settings: Settings,
        generation: Arc<Generation>,
        generation_stamp: InputStamp,
        agent_dir: PathBuf,
        daemon_dir: PathBuf,
        jobs_dir: PathBuf,
    ) -> Rc<Self> {
        let daemon = settings.get::<DaemonSettings>();
        let steer_caps = SteerCaps {
            max_count: daemon.max_queued_steers,
            max_bytes: daemon.max_queued_steer_bytes,
            max_image_bytes: daemon.max_queued_steer_image_bytes,
        };
        let schedules = Schedules::load(
            daemon_dir.join(crate::schedule::FILE),
            daemon.schedule_min_interval_secs.saturating_mul(1000),
        );
        let generation_cache =
            std::sync::Mutex::new((Arc::clone(&generation), generation_stamp));
        let read_settings = super::last_good::read_settings(&generation.setup);
        Rc::new(Self {
            settings,
            steer_caps,
            refill_switch: RefillSwitch::new(Arc::clone(&generation)),
            generation,
            generation_cache,
            agent_dir,
            hubs: RefCell::new(BTreeMap::new()),
            orch: orch.shared(),
            live: RefCell::new(BTreeMap::new()),
            counts: RefCell::new(BTreeMap::new()),
            peaks: RefCell::new(BTreeMap::new()),
            panel_cache: RefCell::new(BTreeMap::new()),
            task_born: RefCell::new(BTreeMap::new()),
            task_limits: RefCell::new(BTreeMap::new()),
            provider_limits: RefCell::new(BTreeMap::new()),
            lane_moved: tokio::sync::Notify::new(),
            admission_waits: RefCell::new(BTreeMap::new()),
            restored_places: RefCell::new(BTreeMap::new()),
            first_resumed_turns: RefCell::new(BTreeSet::new()),
            resume_queue: RefCell::new(BTreeMap::new()),
            launch_holds: RefCell::new(BTreeMap::new()),
            previous_ran: super::resume_handover::previous_ran(&daemon_dir),
            started_ms: frank_types::now_ms(),
            daemon_socket: frank_rpc::daemon::DaemonPaths::new(daemon_dir.clone()).socket(),
            daemon_dir,
            jobs_dir,
            worktrees: RefCell::new(BTreeMap::new()),
            stopping: Cell::new(false),
            stop_cleared: tokio::sync::Notify::new(),
            refill_armed: Cell::new(false),
            seat_refresh_busy: Cell::new(false),
            refill_pass: Cell::new(super::refill::Pass::Idle),
            refill_pause_day: Cell::new(None),
            schedules,
            refill_verdict: RefCell::new(None),
            daily_warned: RefCell::new(BTreeSet::new()),
            brief_skipped: RefCell::new(BTreeSet::new()),
            daily_spend: super::refill::SpendCache::default(),
            usage: RefCell::new(BTreeMap::new()),
            windows: RefCell::new(BTreeMap::new()),
            usage_base: RefCell::new(BTreeMap::new()),
            hosts: RefCell::new(HashMap::new()),
            host_sweep_at: Cell::new(std::time::Instant::now()),
            read_settings,
            host_loads: RefCell::new(HashMap::new()),
            ssh_polls: crate::ssh_polls::SshPolls::default(),
            peer_rosters: remote::PeerPolls::default(),
            refusals: RefCell::new(remote::Refusals::default()),
            placing: remote::Placing::default(),
            short_batches: RefCell::new(Vec::new()),
            admitting: RefCell::new(BTreeMap::new()),
            run_here: RefCell::new(BTreeMap::new()),
            reserving: RefCell::default(),
            short_batch_seq: Cell::new(0),
            next_hold: Cell::new(0),
            process_table: Arc::new(Mutex::new(None)),
            cpu_sample: Cell::new(None),
            throttle: RefCell::default(),
            key_claims: RefCell::new(BTreeMap::new()),
            sessions: std::cell::OnceCell::new(),
            session_ids: RefCell::new(HashMap::new()),
            outage: Rc::new(outage::Outages::default()),
            disk_short: Cell::new(false),
            workspace_root,
        })
    }

    /// One config generation per (cwd, profile, trust) across this daemon's lanes. The settings, theme,
    /// model catalog, seats and skills a spawn reads are the same for every lane in a project, so
    /// the first lane loads them and the rest reuse the host state instead of re-reading and
    /// re-parsing it per spawn (an earlier issue). `input_stamp` over the cached setup's input
    /// files is compared per spawn, so an edited seat, model row, skill or settings file
    /// rebuilds the generation for the next spawn and nothing stale is served.
    pub(super) fn host_shared(
        &self,
        cwd: &Path,
        profile: Option<&str>,
        trust: Option<bool>,
    ) -> anyhow::Result<Arc<Shared>> {
        let key = (cwd.to_path_buf(), profile.map(str::to_owned), trust);
        if let Some(shared) = self.cached_host(&key) {
            return Ok(shared);
        }
        let (source, daemon) = self.last_settings_source();
        let (last, asked) = super::last_good::last_checked(&source, Some(&daemon), cwd);
        let (stamp, shared, read) = load_host(&key, last.as_deref())?;
        // Only an untrusted read is kept for a later start's fallback: a trusted project's settings must not
        // stand in for an untrusted load of the same folder.
        if let (Some(read), None) = (read, trust) {
            super::last_good::keep_read(&self.read_settings, cwd, read, asked);
        }
        self.hosts.borrow_mut().insert(key, (stamp, Arc::clone(&shared), Instant::now()));
        Ok(shared)
    }

    /// `host_shared` for a lane on the runtime thread. A miss reads and parses the config files on a
    /// blocking thread, so the thread that answers clients does not stall on a cold load. Lanes
    /// that miss the same key together wait on that one load; no lane waits for another key's load.
    pub(super) async fn host_shared_off_thread(
        &self,
        cwd: &Path,
        profile: Option<&str>,
        trust: Option<bool>,
    ) -> anyhow::Result<(InputStamp, Arc<Shared>)> {
        let key = (cwd.to_path_buf(), profile.map(str::to_owned), trust);
        loop {
            if let Some(hit) = self.cached_host_off_thread(&key).await? {
                return Ok(hit);
            }
            let Some(pending) = self.host_loads.borrow().get(&key).cloned() else {
                break;
            };
            pending.notified().await;
        }
        let pending = PendingHostLoad {
            loads: &self.host_loads,
            key: key.clone(),
            done: Rc::new(tokio::sync::Notify::new()),
        };
        self.host_loads
            .borrow_mut()
            .insert(key.clone(), Rc::clone(&pending.done));
        let loading = key.clone();
        let (read_settings, daemon) = self.last_settings_source();
        let loaded = tokio::task::spawn_blocking(move || {
            // The checkout walk and the keep sweep stat files, so both run here, not on the runtime thread.
            let (last, asked) = super::last_good::last_checked(&read_settings, Some(&daemon), &loading.0);
            let (stamp, shared, read) = load_host(&loading, last.as_deref())?;
            // Only an untrusted read is kept for a later start's fallback (see `host_shared`).
            if let (Some(read), None) = (read, loading.2) {
                super::last_good::keep_read(&read_settings, &loading.0, read, asked);
            }
            anyhow::Ok((stamp, shared))
        })
        .await;
        drop(pending);
        let (stamp, shared) = loaded??;
        self.hosts.borrow_mut().insert(key, (stamp, Arc::clone(&shared), Instant::now()));
        Ok((stamp, shared))
    }

    /// The cached entry of `key`, without checking its stamp. An isolated lane's worktree is its own
    /// cwd and is deleted when the lane retires, so its entry dies here instead of leaking its generation.
    fn cached_entry(&self, key: &HostKey) -> Option<(InputStamp, Arc<Shared>, Instant)> {
        let mut hosts = self.hosts.borrow_mut();
        hosts.retain(|(path, _, _), _| path.is_dir());
        hosts.get(key).cloned()
    }

    /// The cached generation of `key` when its input files still stand as read; re-walked once per poll.
    pub(super) fn cached_host(&self, key: &HostKey) -> Option<Arc<Shared>> {
        let (stamp, shared, checked) = self.cached_entry(key)?;
        if checked.elapsed() < self.settings.reload().poll {
            return Some(shared);
        }
        self.hosts.borrow_mut().get_mut(key)?.2 = Instant::now();
        if input_stamp(&shared.generation().setup) == stamp {
            return Some(shared);
        }
        self.hosts.borrow_mut().remove(key);
        None
    }

    /// `cached_host` for a lane on the runtime thread. The stat sweep of the cache and the input stamp
    /// walk run on a blocking thread, so a cached spawn does not stall the thread that answers clients
    ///. A stale entry is removed only while it is still the one checked.
    pub(super) async fn cached_host_off_thread(
        &self,
        key: &HostKey,
    ) -> anyhow::Result<Option<(InputStamp, Arc<Shared>)>> {
        let poll = self.settings.reload().poll;
        let sweep = self.host_sweep_at.get().elapsed() >= poll;
        let (keys, entry, due) = {
            let mut hosts = self.hosts.borrow_mut();
            let keys = if sweep {
                hosts.keys().cloned().collect::<Vec<HostKey>>()
            } else {
                Vec::new()
            };
            let entry = hosts.get(key).cloned();
            let due = entry.as_ref().is_some_and(|(_, _, checked)| checked.elapsed() >= poll);
            // Claim the walk before awaiting so a spawn that starts meanwhile sees a fresh entry.
            if let Some(held) = hosts.get_mut(key).filter(|_| due) {
                held.2 = Instant::now();
            }
            (keys, entry, due)
        };
        if sweep {
            self.host_sweep_at.set(Instant::now());
        }
        // A fresh entry with no sweep due answers here: no blocking task, no await, so a burst of lanes
        // settling at once does not fill the blocking pool with cache lookups.
        if !sweep && !due {
            return Ok(entry.map(|(stamp, shared, _)| (stamp, shared)));
        }
        let probe = entry.clone();
        let (dead, fresh) = tokio::task::spawn_blocking(move || {
            let dead: Vec<HostKey> = keys
                .into_iter()
                .filter(|(path, _, _)| !path.is_dir())
                .collect();
            let fresh = probe
                .map(|(stamp, host, _)| !due || input_stamp(&host.generation().setup) == stamp);
            (dead, fresh)
        })
        .await?;
        let mut hosts = self.hosts.borrow_mut();
        for gone in &dead {
            hosts.remove(gone);
        }
        let Some((stamp, shared, _)) = entry else {
            return Ok(None);
        };
        if !hosts.get(key).is_some_and(|held| Arc::ptr_eq(&held.1, &shared)) {
            return Ok(None);
        }
        if fresh == Some(true) {
            return Ok(Some((stamp, shared)));
        }
        hosts.remove(key);
        Ok(None)
    }

    /// Drop the host generation a lane loaded for its own worktree once the lane has ended. A cwd
    /// under the lanes root is a lane's worktree: once no live lane runs there, nobody else can ask
    /// for that (cwd, profile) key, and a revive or a later start loads the generation from disk
    /// again on demand. A lane in its project's or its parent's checkout keeps its entry, which the
    /// next spawn there reuses.
    pub(super) fn release_lane_host(&self, live: &Live) {
        let Some((cwd, _, _)) = live.steer_host.as_ref() else { return };
        if !cwd.starts_with(&self.workspace_root) {
            return;
        }
        if self.live.borrow().values().any(|other| other.steer_host.as_ref().is_some_and(|(path, _, _)| path == cwd)) {
            return;
        }
        self.hosts.borrow_mut().retain(|(path, _, _), _| path != cwd);
        self.forget_read(cwd);
    }

    /// A settle's report file, read from the lane's host generation (the cache spawn reads), so a `lanes.reportDir`
    /// set on a running daemon counts. Inside `reload().poll` the settle reuses the cached host and walks no inputs; past it, the settle re-checks them once. A load error saves nothing.
    pub(crate) async fn settle_report(&self, lane: &str, text: Option<&str>) -> Option<ReportFile> {
        let text = text.filter(|text| !text.trim().is_empty())?;
        let (cwd, profile, trust) = { let orch = self.orch.borrow(); let row = orch.lane(lane)?; (row.cwd.clone().or_else(|| row.project.clone())?, row.profile.clone(), row.trust) };
        let (_, shared) = self.host_shared_off_thread(&cwd, profile.as_deref(), trust).await.map_err(|error| eprintln!("frank-daemon: lane {lane} report file: the settings did not load: {error:#}")).ok()?;
        report_file::report_file(&self.orch.borrow(), shared.generation().settings(), &self.agent_dir, lane, text)
    }

    /// The lanes waiting on their group's admission semaphore and when each wait began.
    pub fn admission_waits(&self) -> Vec<(String, u64)> {
        self.admission_waits
            .borrow()
            .iter()
            .map(|(lane, since)| (lane.clone(), *since))
            .collect()
    }

    /// The `queue` directory inside `gate.slotDir`, where `tools/build-slot.sh` keeps one ticket per
    /// waiting build. `gate.slotDir` resolves as the Gates tab resolves it. `None` when the path
    /// starts with `~` and no home directory is known.
    pub fn slot_queue_dir(&self) -> Option<PathBuf> {
        Some(self.slot_dir()?.join("queue"))
    }

    /// The `gate.slotDir` directory itself, resolved the way the gate's own resolver resolves
    /// it, where `tools/build-slot.sh` claims its slot directories.
    pub(crate) fn slot_dir(&self) -> Option<PathBuf> {
        frank_settings::gate::slot_dir(&self.settings, &self.agent_dir).ok()
    }

    /// The `gate.root` directory, where `tools/land-branch.sh` keeps `land.lock` and
    /// `install.lock`.
    pub(crate) fn gate_root(&self) -> Option<PathBuf> {
        frank_settings::gate::root(&self.settings, &self.agent_dir).ok()
    }

    /// The runtime for a daemon whose config was loaded into `generation`. Lanes persist to
    /// `store/lanes.tsv`. Lane workspaces default to `agent_dir/lanes`. A relative
    /// `lanes.workspaceDir` is taken under `agent_dir`; an absolute one replaces it.
    pub fn load(
        generation: &Generation,
        stamp: InputStamp,
        store: &Path,
        jobs: &Path,
        agent_dir: &Path,
        cwd: &Path,
    ) -> anyhow::Result<Rc<Self>> {
        let settings = generation.settings();
        let lanes = &settings.get::<LanesSettings>();
        let limits = LaneLimits {
            max_depth: lanes.max_depth,
            max_total: lanes.max_total,
            keep_settled: lanes.keep_settled,
            keep_result_secs: lanes.keep_result_days.saturating_mul(86_400),
            casualty_keep_secs: lanes.casualty_keep_secs,
            worktree_keep_secs: lanes.worktree_keep_hours.saturating_mul(3600),
            compact_above_bytes: lanes.compact_above_bytes,
        };
        let resolver = Resolver::live(generation, stamp)?;
        let retro_tree = match frank_update::update::worktree_dir(
            &generation.setup.global_only.settings,
            agent_dir,
        ) {
            Ok(tree) => Some(tree),
            Err(error) => {
                eprintln!("frank-daemon: lane retro script cannot resolve its worktree: {error:#}");
                None
            }
        };
        let workspace_root = if lanes.workspace_dir.is_empty() {
            agent_dir.join("lanes")
        } else {
            agent_dir.join(&lanes.workspace_dir)
        };
        let orch = Orch::load(
            limits,
            // Lanes in flight are capped by `lanes.maxTotal` alone: the admission permit and the
            // tree count read the same number.
            lanes.max_total,
            store.to_path_buf(),
            cwd.to_path_buf(),
            retro_tree,
            resolver,
        );
        // A split root daemon (`daemon.lanesDir` set) leaves both start sweeps to the lane daemon,
        // as its timer and serve loop do.
        if !generation.setup.global_only.settings.get::<DaemonSettings>().lanes_elsewhere() {
            // A lane dir an earlier daemon renamed and was stopped before it finished deleting.
            sweep_retired(&workspace_root);
            // Idle lane targets a daemon start left behind. The serve loop repeats the pass
            // ([`LaneRuntime::sweep_lane_targets`]). The rows are the roster as loaded, so a lane
            // the restart settles while the sweep walks keeps its target.
            spawn_lane_target_sweep(
                workspace_root.clone(),
                store.to_path_buf(),
                orch.roster().into_iter().map(std::borrow::Cow::into_owned).collect(),
                lanes.lane_target_max_gb,
            );
        }
        let global = &generation.setup.global_only.settings;
        let mut lane_settings = settings.clone();
        *lane_settings.get_mut::<MachinesSettings>() = global.get::<MachinesSettings>().clone();
        *lane_settings.get_mut::<RemoteSettings>() = *global.get::<RemoteSettings>();
        *lane_settings.get_mut::<ReposSettings>() = global.get::<ReposSettings>().clone();
        *lane_settings.get_mut::<GateSettings>() = global.get::<GateSettings>().clone();
        // Every daemon.* key is project_settable: false. The notifier command, its timeout and the
        // heartbeat read this copy, so they must come from the global layer as well.
        *lane_settings.get_mut::<DaemonSettings>() = global.get::<DaemonSettings>().clone();
        // judge.atSettle is project_settable: false (new process), so the settle judge reads the
        // global layer's value, not a trusted start project's.
        lane_settings.get_mut::<JudgeSettings>().at_settle =
            global.get::<JudgeSettings>().at_settle;
        Ok(Self::new(
            orch,
            workspace_root,
            lane_settings,
            Arc::new(generation.clone()),
            stamp,
            agent_dir.to_path_buf(),
            store.to_path_buf(),
            jobs.to_path_buf(),
        ))
    }

    /// Bounds the lane targets again while the daemon runs (`lanes.laneTargetMaxGb`). A lane held
    /// for its child's wake run keeps its output as a running one does. No lane start waits for the
    /// pass and no pass is skipped for one: the pass claims a lane dir only while it deletes in it, and a starting or revived lane's
    /// row is stored in `lanes.tsv`, which the pass reads again before each removal, before the lane
    /// is placed.
    pub(crate) fn sweep_lane_targets(&self) {
        let (store, rows) = {
            let orch = self.orch.borrow();
            let mut rows: Vec<Lane> = orch.roster().into_iter().map(std::borrow::Cow::into_owned).collect();
            for lane in rows.iter_mut().filter(|lane| orch.held(&lane.id)) {
                lane.state = LaneState::Running;
            }
            (orch.store_dir().to_path_buf(), rows)
        };
        let max_gb = self.settings.get::<LanesSettings>().lane_target_max_gb;
        spawn_lane_target_sweep(self.workspace_root.clone(), store, rows, max_gb);
    }

    /// The journal of `lane`'s background jobs.
    pub(super) fn journal_path(&self, lane: &str) -> PathBuf {
        self.jobs_dir.join(format!("{lane}.json"))
    }

    /// The journal of a chat session's background jobs, in the `jobs/sessions` subfolder. The lanes'
    /// sweep of `jobs/*.json` leaves that folder alone, and the group reaper reads it too.
    pub(crate) fn session_journal_path(&self, session: &str) -> PathBuf {
        self.jobs_dir
            .join(SESSION_JOBS_DIR)
            .join(format!("{session}.json"))
    }

    /// The folder of every chat session's job journal, which the start sweep reads.
    pub(crate) fn session_jobs_dir(&self) -> PathBuf {
        self.jobs_dir.join(SESSION_JOBS_DIR)
    }

    /// The running `persist` services of this daemon's lane and chat session journals. An ended lane
    /// has no registry, so the journals are what names them. With `stop`, named `OWNER/NAME`, kills that
    /// one's process group and returns it alone.
    pub(crate) fn persist_services(&self, stop: Option<&str>) -> Result<Vec<ServiceRow>, String> {
        let mut running = persist_services(&self.jobs_dir);
        running.extend(persist_services(&self.session_jobs_dir()));
        if let Some(wanted) = stop {
            running.retain(|service| {
                wanted.split_once('/') == Some((service.owner.as_str(), service.name.as_str()))
            });
            let Some(service) = running.first() else {
                return Err(format!(
                    "no running persist service {wanted}; `frank lane services` lists them"
                ));
            };
            service.stop();
        }
        Ok(running
            .into_iter()
            .map(|service| ServiceRow {
                owner: service.owner,
                name: service.name,
                pgid: service.pgid,
                command: service.command,
            })
            .collect())
    }

    /// This daemon's machine name: `machine.name`, or `local` when it is unset, as the devices
    /// panel names the local row.
    pub(crate) fn host(&self) -> &str {
        let machine = self
            .settings
            .get::<frank_settings::devices::MachineSettings>();
        match machine.name.as_str() {
            "" => frank_settings::devices::LOCAL_ID,
            name => name,
        }
    }

    /// Refuse new lanes from here on. A drain calls this before it waits, so the lanes it waits on
    /// are the ones already admitted rather than a set a spawn can still grow.
    pub fn begin_stop(&self) {
        self.stopping.set(true);
    }

    /// Term stale batches + persist `cancelled` rows. Real exits only (shutdown,
    /// committed handover); a refused handover reopens via `clear_stop` and must not kill.
    pub fn stop_stale_batches_now(&self) {
        stale_batch::stop_stale_batches();
    }

    /// Whether a detached stale batch is queued or running (the idle path holds the daemon).
    pub fn stale_batch_pending(&self) -> bool {
        stale_batch::has_pending_stale()
    }

    /// Close pool units a detached stale batch landed (refill's reconcile tick).
    pub fn close_stale_landed_units(
        &self,
        root: &Path,
        units: &[frank_orch::pool::Unit],
        audit: &frank_orch::pool::Audit,
    ) {
        stale_batch::close_stale_landed(self.daemon_dir(), root, units, audit);
    }

    /// Admit lanes again. A handover that could not write its lane list stays up, so the stop
    /// it took to snapshot the list must not stick.
    pub fn clear_stop(&self) {
        self.stopping.set(false);
        self.stop_cleared.notify_waiters();
        stale_batch::resume_stale_batches();
    }

    /// The flag that keeps one refill re-arm timer pending, guarded by `lanes::refill`.
    pub(crate) fn refill_armed(&self) -> &Cell<bool> {
        &self.refill_armed
    }

    /// The top-up pass state, guarded by `lanes::refill`.
    pub(crate) fn refill_pass(&self) -> &Cell<super::refill::Pass> {
        &self.refill_pass
    }

    /// The pending units already named as skipped for a missing brief, guarded by `lanes::refill`.
    pub(crate) fn brief_skipped(&self) -> &RefCell<BTreeSet<String>> {
        &self.brief_skipped
    }

    /// The orch core, for the refill pool's deny check through `Orch::resolve_seat`.
    pub(crate) fn orch(&self) -> std::cell::Ref<'_, Orch> {
        self.orch.borrow()
    }

    /// The daemon directory, where the pause marker lives.
    pub(crate) fn daemon_dir(&self) -> &Path {
        &self.daemon_dir
    }

    /// Put this daemon's start in the handover list it wrote.
    pub(crate) fn stamp_handover(&self) {
        super::resume_handover::stamp_started(&self.daemon_dir, self.started_ms);
    }

    /// The agent directory the runtime was loaded with.
    pub(crate) fn agent_dir(&self) -> &Path {
        &self.agent_dir
    }

    /// Identifies this daemon's lane ownership so lane stops never match another daemon's lanes.
    /// The path is canonical so equivalent spellings agree, and stable across a reload or restart
    /// with the same agent dir.
    pub(crate) fn lane_scope(&self) -> String {
        std::fs::canonicalize(&self.agent_dir)
            .unwrap_or_else(|_| self.agent_dir.clone())
            .to_string_lossy()
            .into_owned()
    }

    /// The local day the refill pool is paused on, guarded by `lanes::refill`.
    pub(crate) fn refill_pause_day(&self) -> &Cell<Option<NaiveDate>> {
        &self.refill_pause_day
    }

    /// `gate.landingsFile`, relative to the agent directory.
    pub(crate) fn landings_path(&self) -> Result<PathBuf, String> {
        let gate = self.settings.get::<GateSettings>();
        let file = frank_fs::path_utils::expand_path(&gate.landings_file)
            .map_err(|error| format!("{}: {error:#}", gate.landings_file))?;
        Ok(if file.is_relative() {
            self.agent_dir().join(file)
        } else {
            file
        })
    }

    /// The recurring lane schedules this daemon holds.
    pub(crate) fn schedules(&self) -> &Schedules {
        &self.schedules
    }

    /// `daemon.scheduleMinIntervalSecs` in milliseconds: the fewest between two fires of one schedule.
    pub(crate) fn schedule_min_interval_ms(&self) -> u64 {
        self.settings
            .get::<DaemonSettings>()
            .schedule_min_interval_secs
            .saturating_mul(1000)
    }

    /// `daemon.scheduleIdleSecs` in milliseconds: how long a schedule's lane may do nothing. 0 is no limit.
    pub(crate) fn schedule_idle_ms(&self) -> u64 {
        self.settings
            .get::<DaemonSettings>()
            .schedule_idle_secs
            .saturating_mul(1000)
    }

    /// `schedule::idle_since` for `lane`. `None` too for a lane with no chat here: it is starting, or it
    /// runs on another machine, where its open calls are not counted.
    pub(crate) fn idle_since(&self, lane: &str, slots: &Slots) -> Option<u64> {
        let live = self.live.borrow();
        let chat = live.get(lane)?.chat.as_ref()?;
        let waiting = chat.running_children() > 0
            || chat.jobs_plain_work().0 > 0
            || self.admission_waits.borrow().contains_key(lane)
            || self.outage.holds_calls(&chat.provider());
        let orch = self.orch.borrow();
        let counts = self.counts.borrow();
        crate::schedule::idle_since(orch.lane(lane)?, counts.get(lane)?, waiting, slots)
    }

    /// The refill pool's last launch verdict, written by `lanes::refill` and read by the panel feed.
    pub(crate) fn refill_verdict(&self) -> &RefCell<Option<Result<(), String>>> {
        &self.refill_verdict
    }

    /// The refill switch, re-read from the settings files at each top-up pass.
    pub(crate) fn refill_switch(&self) -> &RefillSwitch {
        &self.refill_switch
    }

    /// True while the refill pool holds a ready unit, so the idle exit waits for it to launch.
    pub(crate) fn refill_has_ready(&self) -> bool {
        super::refill::pool_has_ready(self)
    }

    /// How many running lanes live in this daemon, labelled or not: the pool's count.
    pub(crate) fn running_lane_count(&self) -> usize {
        let live = self.live.borrow();
        self.orch
            .borrow()
            .roster()
            .iter()
            .filter(|row| row.state == LaneState::Running && live.contains_key(&row.id))
            .count()
    }

    /// The lanes an outage parked for an automatic revive, guarded by `lanes::refill`'s pool count.
    pub(crate) fn parked_lanes(&self) -> Vec<String> {
        self.outage.parked_ids()
    }

    /// The running lanes that live in this daemon, as (lane id, label) pairs. A running unit whose
    /// label is in none of them has no lane.
    pub(crate) fn live_lanes(&self) -> Vec<(String, String)> {
        let live = self.live.borrow();
        self.orch
            .borrow()
            .roster()
            .into_iter()
            .filter(|row| row.state == LaneState::Running && live.contains_key(&row.id))
            .filter_map(|row| row.label.clone().map(|label| (row.id.clone(), label)))
            .collect()
    }

    /// Gives the runtime the daemon's sessions. The registry is opened on the runtime, so it comes after.
    pub(crate) fn set_sessions(&self, sessions: std::rc::Weak<crate::registry::Registry>) {
        let _ = self.sessions.set(sessions);
    }

    /// Takes the session file `file` from the daemon's idle chat on it, so a lane can build its chat
    /// there. `Err` says why it cannot: a running lane has the file, an open or a starting lane holds its
    /// reservation, a client has the session open, its turn still runs or it waits for a job or child, it
    /// holds queued messages (they stay on the session), or it still owes a turn or a child result from a
    /// daemon restart.
    pub(in crate::lanes) fn release_open_session(&self, file: &Path) -> Result<(), String> {
        // The lane's chat build installs over any manager in this process, a running lane's included.
        if let Some(lane) = self.running_row_holding(|held| same_file(held, file)) {
            return Err(format!("session file {} belongs to running lane {lane}; send it the message with `frank lane send {lane} <text>`, or retry after it ends", file.display()));
        }
        let Some(registry) = self.sessions.get().and_then(std::rc::Weak::upgrade) else {
            return Ok(());
        };
        let Some(_reservation) = registry.try_reserve_file(file) else {
            return Err(format!("session file {} is being opened by a client or a starting lane; quit that client or wait for the lane (`frank lane list`), then retry", file.display()));
        };
        let Some(entry) = registry.held_at_file(file) else {
            return Ok(());
        };
        if entry.attached() > 0 {
            return Err(format!("session {} is open in a client; quit that client, then retry", entry.id()));
        }
        if entry.chat().is_some_and(|chat| chat.wake_owed()) {
            return Err(format!("session {} still waits for a background job or child; open it and let that finish, then retry", entry.id()));
        }
        {
            let descriptor = entry.descriptor();
            let queued = descriptor.queued_steers.len() + descriptor.queued_follow_ups.len();
            if queued > 0 {
                let id = entry.id();
                return Err(format!("session {id} holds {queued} queued message(s); open it with `frank --session {id}`, send or remove them, quit that client, then retry"));
            }
            if !entry.loaded() && !entry.chat_out() && (descriptor.cut_turn || descriptor.children_owed) {
                return Err(format!("session {} still owes a turn or a child result from a daemon restart; open it, quit that client, then retry", entry.id()));
            }
        }
        if entry.chat_out() || (entry.loaded() && !entry.unload()) {
            return Err(format!("session {} is still running a turn; retry after it ends", entry.id()));
        }
        // A later open of the running lane's file is then refused like a never-opened one.
        registry.forget_unloaded_at_file(file);
        Ok(())
    }

    /// `release_open_session`, then the file's reservation, so no open builds a chat on the file while the
    /// lane awaits admission. Hold it until the lane's row names the file (a revive's `revived_from`, else
    /// its transcript). None without a registry.
    pub(in crate::lanes) fn claim_open_session(
        &self,
        file: &Path,
    ) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, String> {
        self.release_open_session(file)?;
        Ok(self
            .sessions
            .get()
            .and_then(std::rc::Weak::upgrade)
            .and_then(|registry| registry.try_reserve_file(file)))
    }

    /// The lane that saves to the session file `path`, if any. A lane's chat is not a registry
    /// session, so an open that names its transcript must be refused here, before a chat is built on it.
    /// A running lane holds its file from its row too: after a restart it is queued, then live, before
    /// its chat exists.
    pub fn lane_holding_file(&self, path: &Path) -> Option<String> {
        let chat = self.live.borrow().iter().find_map(|(lane, live)| {
            let file = live.chat.as_ref()?.session_file()?;
            same_file(&file, path).then(|| lane.clone())
        });
        chat.or_else(|| self.running_row_holding(|file| same_file(file, path)))
    }

    /// The running local lane whose row's session file `holds` accepts. A lane on another machine
    /// writes there, not here. A revived row has no transcript until its chat is built, so until then it
    /// holds the file of the lane it continues.
    fn running_row_holding(&self, holds: impl Fn(&Path) -> bool) -> Option<String> {
        let orch = self.orch.borrow();
        orch.roster()
            .into_iter()
            .find(|row| {
                if row.state != LaneState::Running || row.remote.is_some() {
                    return false;
                }
                match row.transcript.as_deref() {
                    Some(file) => holds(file),
                    None => row
                        .revived_from
                        .as_deref()
                        .and_then(|prior| orch.lane_or_archived(prior))
                        .is_some_and(|prior| prior.transcript.as_deref().is_some_and(&holds)),
                }
            })
            .map(|row| row.id.clone())
    }

    /// The lane whose session header id is `id` or starts with it, the match
    /// `SessionManager::find_by_id` makes for `--session <id>`. A prefix that another session also has
    /// is refused as a lane's, which is the conservative side. A transcript's header is read once and
    /// its id kept in `session_ids`; a failed read is not kept, so a transcript written later is found.
    pub fn lane_holding_id(&self, id: &str) -> Option<String> {
        if id.is_empty() {
            return None;
        }
        let chat = self.live.borrow().iter().find_map(|(lane, live)| {
            let held = live.chat.as_ref()?.session_id()?;
            held.starts_with(id).then(|| lane.clone())
        });
        chat.or_else(|| {
            self.running_row_holding(|file| {
                if let Some(held) = self.session_ids.borrow().get(file) {
                    return held.starts_with(id);
                }
                let Some(header) = read_header(file) else {
                    return false;
                };
                let matches = header.id.starts_with(id);
                self.session_ids
                    .borrow_mut()
                    .insert(file.to_path_buf(), header.id);
                matches
            })
        })
    }

    /// The day's spend cache, read and refreshed by `lanes::refill`.
    pub(crate) fn daily_spend(&self) -> &super::refill::SpendCache {
        &self.daily_spend
    }

    /// The generation the daemon loaded its config from.
    pub(crate) fn generation(&self) -> &Generation {
        &self.generation
    }

    /// The live generation: the one the daemon started with, unless an input file moved since it was
    /// read. Then the files reload on a blocking thread and that generation is retained with its stamp
    /// (both in `generation_cache`, under one lock), so an edited models.toml, accounts.toml or
    /// settings.toml counts without a restart and later readers see the same generation. A models or
    /// accounts surface that failed to load fails a credential check by surface name only; the file's
    /// own error text may quote a source line and never crosses the wire. Other surfaces kept do not
    /// refuse credentials. A settings file that does not load leaves the settings last parsed, those of
    /// the generation the seat refresh holds, and is logged once per change.
    pub(crate) async fn live_generation(&self) -> Result<Arc<Generation>, String> {
        let (base, held) = {
            let cache = self
                .generation_cache
                .lock()
                .map_err(|poisoned| poisoned.to_string())?;
            (cache.0.clone(), cache.1)
        };
        let start = Arc::clone(&base);
        let latest = self.held_generation();
        let reloaded = tokio::task::spawn_blocking(move || {
            let now = crate::orch::resolve::input_stamp_of(&base);
            // `now` walked the inputs once; ask for a reload only when they moved.
            if now == held {
                return None;
            }
            crate::orch::resolve::reload_if_moved_gen(&base, held, now).map(|(mut next, mut outcome)| {
                if outcome.kept_error_for("Settings").is_some() {
                    // The seat refresh may have parsed an edit this cache never read, so keep its settings.
                    if let Some(latest) = latest {
                        let (rebuilt, rebuilt_outcome) = frank_runtime::generation::reload(&latest);
                        (next, outcome) = (Arc::new(rebuilt), rebuilt_outcome);
                    }
                    let project = next.setup.cwd.join(&next.setup.app.project_config_dir).join(frank_settings::FILE);
                    if let Some(broken) = broken_settings(&next.setup.global_file, &project) {
                        note_broken_settings(&broken);
                    }
                }
                (next, now, outcome)
            })
        })
        .await
        .map_err(|error| error.to_string())?;
        let Some((next, now, outcome)) = reloaded else {
            return Ok({
                let cache = self
                    .generation_cache
                    .lock()
                    .map_err(|poisoned| poisoned.to_string())?;
                cache.0.clone()
            });
        };
        for surface in ["Models", "Accounts"] {
            if outcome.kept_error_for(surface).is_some() {
                let _ = now;
                return Err(format!(
                    "the {surface} file could not be loaded; fix that file on this machine and retry"
                ));
            }
        }
        let mut cache = self
            .generation_cache
            .lock()
            .map_err(|poisoned| poisoned.to_string())?;
        // An overlapping reload that published first holds a newer generation; this one is stale and
        // dropped, as `Resolver::install` drops a refresh whose source is no longer held.
        if Arc::ptr_eq(&cache.0, &start) && cache.1 == held {
            cache.0 = Arc::clone(&next);
            cache.1 = now;
            Ok(next)
        } else {
            Ok(Arc::clone(&cache.0))
        }
    }

    /// Whether the live catalog routes `model` through a key holder, without probing its socket.
    pub(crate) async fn is_relayed_model(&self, model: &str) -> bool {
        self.live_generation().await.is_ok_and(|generation| {
            generation.catalog.find(model).is_ok_and(|row| row.relay.is_some())
        })
    }

    /// The settings the runtime reads its lane config from.
    pub(crate) fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The repos a report sha the lane's own repository does not hold is resolved against, from
    /// `task.claimRepos` as this daemon's start loaded it. One path that cannot expand drops the
    /// whole list here, which reads the run's repository only, the pre-#402 check.
    pub(super) fn claim_repos(&self) -> Vec<PathBuf> {
        self.settings
            .get::<TaskSettings>()
            .claim_repo_paths(&self.agent_dir)
            .unwrap_or_default()
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.get()
    }

    /// Whether `lane` is still Running. Admission checks it after each await, since a cancel or a pause
    /// can settle a lane that has no live entry yet. The schedule tick uses it too.
    pub(crate) fn is_running(&self, lane: &str) -> bool {
        self.orch
            .borrow()
            .lane(lane)
            .is_some_and(|row| row.state == LaneState::Running)
    }

    /// The refusal of a lane with no live entry. A lane still in admission is starting, not running: a `not running`
    /// answer makes the task tool revive the child, which would run it twice, so the sender is told it is starting.
    pub(super) fn not_live(&self, lane: &str) -> String {
        if self.admitting.borrow().contains_key(lane) {
            format!(
                "lane {lane} is still starting; the message was not sent, send it once the lane runs"
            )
        } else {
            self.not_running(lane)
        }
    }

    /// The refusal of a lane a cancel or a pause settled before it started: it is `refused`, so a pool unit
    /// returns to pending and a revive is re-queued, and neither counts the lane as admitted.
    pub(super) fn settled_refusal(&self, lane: &str) -> SpawnFailure {
        let reason = self
            .orch
            .borrow()
            .lane(lane)
            .and_then(|row| row.error.clone());
        let message = match reason {
            Some(reason) => format!("lane {lane} was settled before it started: {reason}"),
            None => format!("lane {lane} was settled before it started"),
        };
        SpawnFailure {
            code: None,
            message,
            refused: true,
        }
    }

    /// The report watch of a lane running in this process; `None` for a lane not live here. The
    /// settle sends on it after the row is written.
    pub(super) fn report_watch(&self, lane: &str) -> Option<watch::Receiver<Option<LaneReport>>> {
        self.live
            .borrow()
            .get(lane)
            .map(|live| live.report.subscribe())
    }
}

/// One [`crate::lane_workspace::retire::sweep_lane_targets_bounded`] pass on a thread of its own, so
/// neither the start nor the serve loop waits on the walk. Does nothing while the last pass still runs.
fn spawn_lane_target_sweep(root: PathBuf, store: PathBuf, rows: Vec<Lane>, max_gb: u64) {
    static SWEEPING: AtomicBool = AtomicBool::new(false);
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            SWEEPING.store(false, Ordering::Release);
        }
    }
    if SWEEPING.swap(true, Ordering::AcqRel) {
        return;
    }
    // Dropped when the pass ends, when it panics, and when no thread starts.
    let done = Done;
    let _ = std::thread::Builder::new()
        .name("frank-lane-target-sweep".to_owned())
        .spawn(move || {
            let _done = done;
            let max_bytes = max_gb.saturating_mul(1024 * 1024 * 1024);
            crate::lane_workspace::retire::sweep_lane_targets_bounded(&root, &store, &rows, max_bytes, false);
        });
}
