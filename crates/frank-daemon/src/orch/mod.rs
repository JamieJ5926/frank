//! Lane orchestration core: admission, lifecycle, budgets, and durable lane rows. Plain owned data,
//! one thread; every row transition is written to `<store>/lanes.tsv` so a restart reloads the lanes.

pub mod accounting;
mod archive;
pub mod budget;
pub mod permit;
pub mod registry;
pub mod report_line;
mod handoff;
pub mod resolve;
pub mod tree;
mod retro;
mod rows;
mod workflow;
mod restore;
mod starts;
mod tree_admit;
mod tree_budget;
mod today;
mod waiting;

pub use registry::{MailHome, MailOwed};
pub use starts::SpawnTags;

use std::borrow::Cow;
use std::future::Future;
use std::ops::Deref;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    cell::{OnceCell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime},
};

use crate::lanes::revive::is_credit_outage;
use accounting::{Accounting, Spend, TokenSplit};
use archive::{Archive, ArchivedRow};
use budget::Budget;
use retro::spawn_retro;
pub(crate) use retro::resume_retros;
pub(crate) use retro::retro_pending;
use rows::{
    SharedRows, append_row, append_row_logged, latest_rows, lock, new_shared, queue_fold,
    write_next_id,
};
use frank_fs::ordered_writer::{Ack, OrderedWriter};
use frank_lanes::children::{Reviver, RoleRoute, WidthCap, one_line};
use frank_panel_wire::LaneTier;
use frank_settings::lanes::LanesSettings;
use frank_types::{JudgeTally, WorkflowVerdict};
use permit::{PermitController, SpawnPermit};
use registry::{
    Claim, Contexts, IdleState, Lane, LaneState, Rearm, Registry, Remote, SpawnError, report_clip,
    report_field_is_body,
};
use frank_runtime::generation::{Generation, InputStamp, StampCache};
use resolve::{ResolveRequest, ResolvedLane, Resolver};
use today::Today;
use tree::{SessionTree, TreeError};

/// File under the store directory holding one row per lane transition.
const LANES_FILE: &str = "lanes.tsv";

/// The next id to hand out, so pruning lanes.tsv never lowers the counter.
const NEXT_ID_FILE: &str = "next-lane-id";

/// The one ordered writer every orch store write goes through, so `lanes.tsv`, the archive, the
/// sidecars and `next-lane-id` land in submission order.
fn orch_writer() -> &'static OrchWriter {
    static WRITER: OnceLock<OrchWriter> = OnceLock::new();
    WRITER.get_or_init(|| {
        OrchWriter(
            OrderedWriter::start("frank-orch-writer")
                .inspect_err(|error| {
                    eprintln!("frank-daemon: cannot start the orch writer thread: {error}");
                })
                .ok(),
        )
    })
}

/// The orch [`OrderedWriter`], or `None` when its thread could not start. A writer that never
/// started answers as one whose thread is gone, so each caller reports the write it lost.
struct OrchWriter(Option<OrderedWriter>);

impl OrchWriter {
    fn submit(&self, job: impl FnOnce() + Send + 'static) -> Result<(), ()> {
        self.0.as_ref().ok_or(())?.submit(job)
    }

    /// Queues `job` and returns its [`Ack`]. An orch writer that never started acks `None` at once.
    fn submit_acked<R: Send + 'static>(
        &self,
        job: impl FnOnce() -> R + Send + 'static,
    ) -> Ack<R> {
        match &self.0 {
            Some(writer) => writer.submit_acked(job),
            None => Ack::gone(),
        }
    }

    fn flush(&self) {
        if let Some(writer) = &self.0 {
            writer.flush();
        }
    }
}

/// Waits for every queued orch store write to finish, so a shutdown or an outside reader sees
/// every row already queued. Call before a process exit or a reload exec that runs no destructors.
pub fn flush_orch_writer() {
    orch_writer().flush();
}

/// The writes an admission or a forget queued, as one future: `Ok` once they have landed, or the
/// first write's error.
pub type Written = std::pin::Pin<Box<dyn Future<Output = Result<(), String>>>>;

/// Completes once every orch store write queued before this call has finished. A caller that must not
/// answer before its rows are on disk awaits it.
pub fn orch_written() -> impl Future<Output = ()> + 'static {
    let ack = orch_writer().submit_acked(|| ());
    async move {
        let _ = ack.await;
    }
}

/// A queued write's result: the write's own, or an error when the writer did not finish it.
fn written_result(result: Option<Result<(), String>>) -> Result<(), String> {
    result.unwrap_or_else(|| Err("orch writer did not finish the write".to_owned()))
}

/// `[lanes]` settings, as the daemon reads them from configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneLimits {
    pub max_depth: u16,
    pub max_total: usize,
    /// Settled lanes kept hot, the newest in admission order; 0 keeps no count cap and retires none.
    /// See [`Orch::retirable`].
    pub keep_settled: usize,
    /// Seconds a settled lane's row stays in the roster; 0 keeps none past the next prune. See [`expired_results`].
    pub keep_result_secs: u64,
    /// Seconds a restart casualty is held in the roster; see [`casualty_held`].
    pub casualty_keep_secs: u64,
    /// Seconds a settled lane's row stays hot after it settles (`lanes.worktreeKeepHours`); 0 pins none.
    pub worktree_keep_secs: u64,
    /// `lanes.tsv` size past which a running daemon folds it to one row per lane; 0 folds only at a
    /// start.
    pub compact_above_bytes: u64,
}

/// A spawn request. `budget` is the child's requested caps, clamped to the ancestors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reserve {
    pub seat: String,
    pub model: Option<String>,
    /// The model the seat resolves to under the spawn's profile, when the spawn named no
    /// model. Kept beside `model` so `launch_model` still records only a spawn-named model.
    pub profile_model: Option<String>,
    /// The route a placed lane walks: the spawn's model first, then the seat's rows the placing
    /// daemon resolved. Empty for every other lane, whose chat resolves its route from its seat.
    pub chain: Vec<String>,
    pub model_grants: BTreeMap<String, String>, pub parent: Option<String>,
    /// The routes of the machine that placed the lane's tree, kept on the row. See [`Lane::role_routes`].
    pub role_routes: BTreeMap<String, RoleRoute>,
    /// A `task` child runs its parent's seat, so a lane's own seat may recur under it. An operator's
    /// `--parent` spawn keeps the self-recursion refusal.
    pub allow_self_seat: bool,
    /// `lanes.maxTotal` as the live generation this spawn was judged on has it; 0 is unlimited.
    pub max_total: usize,
    /// The lane waits for room, so it takes no place or permit yet.
    pub waits: bool,
    pub budget: Budget,
    /// The directory the lane runs in, kept on the row so a daemon that comes up after a crash can
    /// continue the lane where it ran.
    pub cwd: Option<std::path::PathBuf>,
    /// The `task` caller's directory, kept on the row. See [`Lane::hub_cwd`].
    pub hub_cwd: Option<std::path::PathBuf>,
    /// Kept on the row. See [`Lane::mail_home`].
    pub mail_home: Option<MailHome>,
    /// True for a lane that may edit files, in its own worktree or its parent's checkout, kept on
    /// the row so a resumed lane keeps the capability it had.
    pub write: bool,
    /// The session whose `task` call spawned the lane, kept on the row so a resumed lane acts on
    /// that session's board and addresses its report there.
    pub session: Option<String>,
    /// The name the spawn gave the lane, kept on the row so `frank lane list` and a revive show it.
    pub label: Option<String>,
    /// The built-in tool names the spawning run was offered when it named a tool flag, kept on the
    /// row so a lane the daemon resumes after a restart is cut to them again.
    pub tool_ceiling: Option<Vec<String>>,
    /// The `context` the lane's `task` call shared, kept beside the rows so a resumed or revived
    /// lane gets it again. See [`Orch::context`].
    pub context: Option<String>,
    /// The lane this one revived, kept on the row. See [`Lane::revived_from`].
    pub revived_from: Option<String>,
    /// Who revived the lane, kept on the row. See [`Lane::revived_by`].
    pub revived_by: Option<Reviver>,
    /// The `task.width` cap the lane holds for its own children, kept on the row. See [`Lane::width_cap`].
    pub width_cap: Option<WidthCap>,
    /// The approval mode the spawn carries, kept on the row. `None` when none was carried.
    pub approval_mode: Option<frank_types::ApprovalMode>,
    /// The review head the spawn named, kept on the row. See [`Lane::review_head`].
    pub review_head: String, pub gate_handoff: bool,
    /// Whether the lane is a result check's box, kept on the row so a restart rebuilds it confined. See [`Lane::result_check`].
    pub result_check: bool,
    /// The owning chat's approval journal, kept on the row. See [`Lane::approval_target`].
    pub approval_target: Option<frank_lanes::children::ApprovalTarget>,
    /// The retry key of the spawn, so a repeat finds the lane and a concurrent spawn sees its requester.
    pub key: Option<String>,
    /// The lane shares its parent's checkout (`--shared`), so a restart resumes it there.
    pub shares_checkout: bool,
    /// The profile the spawn pinned.
    pub profile: Option<String>,
    /// The trust choice the spawn carried (`--approve` or `--no-approve`), kept on the row. See [`Lane::trust`].
    pub trust: Option<bool>,
    /// The priority level the spawn named.
    pub priority: Option<String>,
}

/// Why a lane was cancelled, named for who cancelled it. The lane's error carries the reason, so the
/// cancelled lane and the task result that reads it say who ended it.
pub const CANCELLED_BY_USER: &str = "Cancelled by a lane cancel request (`frank lane cancel`, the Agents tab's cancel key, or the parent's machine).";
pub const CANCELLED_BY_PARENT: &str =
    "Cancelled because its parent was cancelled, failed or closed.";
pub const CANCELLED_BY_DRAIN: &str =
    "Cancelled when the daemon stopped: a stop cancels every running lane as it begins.";

/// How a running lane ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneOutcome {
    Completed,
    Failed(String),
    /// The lane was cancelled; the string is the reason, one of the `CANCELLED_BY_*` texts.
    Cancelled(String),
    /// The seat's budget ran out; the string names the limit.
    Budget(String),
}

impl From<TreeError> for SpawnError {
    fn from(err: TreeError) -> Self {
        match err {
            TreeError::Duplicate(id) => SpawnError::Duplicate(id),
            TreeError::ParentGone(id) => SpawnError::ParentGone(id),
            TreeError::SelfRecursion(id) => SpawnError::SelfRecursion(id),
            TreeError::DepthExceeded { depth, max, .. } => SpawnError::DepthExceeded { depth, max },
            TreeError::TotalExceeded { max } => SpawnError::AtCapacity { cap: max },
        }
    }
}

/// The lane orchestration core.
pub struct Orch {
    tree: SessionTree,
    lanes: Registry,
    accounting: Accounting,
    subtree_spend: tree_budget::SubtreeSpend,
    permits: Arc<PermitController>,
    held: BTreeMap<String, SpawnPermit>,
    store: PathBuf,
    cwd: PathBuf,
    retro_tree: Option<PathBuf>,
    next_id: u64,
    /// Admission order: every live lane and each settled lane still hot (see [`Orch::retirable`]).
    order: Vec<String>,
    /// How many roster rows are `Running`.
    running: usize,
    /// Running rows that wait for room to start, which hold no place.
    waiting: BTreeSet<String>,
    /// The lanes this daemon settled today, the counts the panel and `frank status` show. See [`today::Today`].
    today: Today,
    /// Changes when a roster row, archive row or hold can affect workspace retention.
    state_version: u64,
    keep_settled: usize,
    keep_result_secs: u64,
    casualty_keep_secs: u64,
    worktree_keep_secs: u64,
    compact_above: u64,
    /// The lanes.tsv and archive sizes, fold state and stranded rows the writer's jobs update.
    shared: SharedRows,
    archive: Archive,
    /// The writes the last successful [`Orch::reserve`] queued, for [`Orch::take_written`].
    written: Option<Written>,
    retired: Vec<String>,
    /// Each lane's recorded gate mode from `handoff.tsv` (`handoff.rs`).
    handoff: BTreeMap<String, bool>,
    /// Each lane's start head from the `starts.tsv` sidecar, keyed by lane id: the source a materialized row's `start_head` is filled from, since the row itself does not carry it.
    starts: BTreeMap<String, String>,
    /// Each tagged lane's experiment, arm and plan from the `spawn-tags.tsv` sidecar, keyed by lane id.
    spawn_tags: BTreeMap<String, SpawnTags>,
    /// What started each lane, from the `triggers.tsv` sidecar, keyed by lane id.
    triggers: BTreeMap<String, frank_types::LaneTrigger>,
    /// Each lane's `task`-call context.
    contexts: Contexts,
    /// Settled lanes the runtime holds for a child's wake run; see [`Orch::set_hold`].
    holds: BTreeSet<String>,
    /// The `--report-to` line a caller set for the settle that follows; see [`Orch::set_report_line`].
    report_lines: BTreeMap<String, report_line::ReportLine>,
    credit_down: BTreeSet<String>,
    resolver: Resolver,
    pub(crate) revive_epoch: Arc<AtomicU64>,
    /// The last [`Orch::successors`] map. A writer of a field [`successor_map`] reads drops it unless the
    /// write cannot change the map ([`Orch::reserve`] of a lane that revives none and has no session
    /// file, [`Orch::set_transcript`] of a session file no row of the map holds), and so does every
    /// removal from the roster. [`Orch::restore`] only adds a row, which the length check catches. An
    /// archive write on the writer thread changes the stranded rows the roster lists, which the epoch
    /// catches.
    successor_cache: RefCell<Option<SuccessorCache>>,
    /// A lower bound, in Unix seconds, on [`settled_since`] of every settled roster row; `u64::MAX`
    /// when none can age. While a row that old would still be fresh, no row has expired and
    /// [`Orch::prune_settled`] skips [`expired_results`]. [`Orch::persist`], which every change of a
    /// settled row goes through, lowers it; 0 makes the next prune look at every row and recompute it.
    expiry_floor: u64,
    /// Set by [`Orch::shared`]; lets a settle store a late result on the loop.
    this: Weak<RefCell<Orch>>,
}

/// See `Orch::successor_cache`.
struct SuccessorCache {
    /// The `order.len()` and stranded epoch the map is current for.
    len: usize,
    epoch: u64,
    map: Rc<BTreeMap<String, String>>,
    /// [`transcript_key`] of every session file the map's rows hold. A key two paths share only drops
    /// the map once more than needed.
    transcripts: HashSet<u64>,
}

/// A session file's path as the successor cache remembers it, without a copy of the path.
fn transcript_key(transcript: &Path) -> u64 {
    BuildHasherDefault::<DefaultHasher>::default().hash_one(transcript)
}

impl Orch {
    /// An empty core. `daemon_permits` is the
    /// daemon-wide concurrency ceiling that every running lane holds one unit of.
    pub fn new(
        limits: LaneLimits,
        daemon_permits: usize,
        store: PathBuf,
        cwd: PathBuf,
        retro_tree: Option<PathBuf>,
        resolver: Resolver,
    ) -> Self {
        let shared = new_shared();
        Self {
            tree: SessionTree::new(limits.max_depth, limits.max_total),
            lanes: Registry::default(),
            accounting: Accounting::new(),
            subtree_spend: Default::default(),
            permits: PermitController::new(daemon_permits),
            held: BTreeMap::new(),
            archive: Archive::empty(&store, Arc::clone(&shared)),
            contexts: Contexts::new(&store),
            store,
            cwd,
            retro_tree,
            next_id: 1,
            order: Vec::new(),
            running: 0,
            waiting: BTreeSet::new(),
            today: Today::default(),
            state_version: 0,
            keep_settled: limits.keep_settled,
            keep_result_secs: limits.keep_result_secs,
            casualty_keep_secs: limits.casualty_keep_secs,
            worktree_keep_secs: limits.worktree_keep_secs,
            compact_above: limits.compact_above_bytes,
            shared,
            written: None,
            retired: Vec::new(),
            handoff: BTreeMap::new(),
            starts: BTreeMap::new(),
            spawn_tags: BTreeMap::new(),
            triggers: BTreeMap::new(),
            holds: BTreeSet::new(),
            report_lines: BTreeMap::new(),
            credit_down: BTreeSet::new(),
            resolver,
            revive_epoch: Arc::new(AtomicU64::new(0)),
            successor_cache: RefCell::default(),
            expiry_floor: 0,
            this: Weak::new(),
        }
    }

    /// The core as the daemon loop shares it, holding a weak handle to itself.
    pub fn shared(mut self) -> Rc<RefCell<Orch>> {
        Rc::new_cyclic(move |this| {
            self.this = this.clone();
            RefCell::new(self)
        })
    }

    /// Rebuild from `<store>/lanes.tsv`. A lane that was `Running` at shutdown comes back
    /// `Running`, holding no permit until the start resumes or settles it.
    pub fn load(
        limits: LaneLimits,
        daemon_permits: usize,
        store: PathBuf,
        cwd: PathBuf,
        retro_tree: Option<PathBuf>,
        resolver: Resolver,
    ) -> Self {
        // Wait for any write an earlier orchestrator in this process queued, so the reads below
        // see it before the store is rebuilt.
        orch_writer().flush();
        let path = store.join(LANES_FILE);
        if let Some(generation) = resolver.generation() {
            let settings = generation.settings();
            let lanes = settings.get::<LanesSettings>();
            if lanes.retro_auto
                && !generation
                    .setup
                    .global_only
                    .settings
                    .get::<frank_settings::daemon::DaemonSettings>()
                    .lanes_elsewhere()
            {
                let ledger = frank_settings::gate::derived_value(settings, "lanes.retroLedger");
                resume_retros(lanes, &ledger, &path, &cwd, retro_tree.as_deref());
            }
        }
        let shared = new_shared();
        let mut archive = Archive::open(&store, Arc::clone(&shared));
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
            Err(err) => {
                eprintln!("frank-daemon: cannot read {}: {err}", path.display());
                lock(&shared).load_failed = true;
                String::new()
            }
        };
        let landed = fs::metadata(&path).map_or(0, |meta| meta.len());
        {
            let mut state = lock(&shared);
            state.landed = landed;
            state.folded = landed;
        }
        let (mut order, mut latest, unread, decoded) = latest_rows(&path, &text);
        let handoff = handoff::load_handoff(&store);
        let starts = starts::load_starts(&store);
        let spawn_tags = starts::load_spawn_tags(&store);
        let triggers = starts::load_triggers(&store);
        let keep_secs = limits.casualty_keep_secs.max(limits.worktree_keep_secs);
        let now = SystemTime::now();
        let doomed = expired_results(
            &order,
            |id| latest.get(id),
            limits.keep_result_secs,
            now,
            None,
            |lane| casualty_held(lane, now, keep_secs),
        );
        // An expired row goes to the archive before it leaves the roster, as `prune_settled` does. The archive
        // reads its last line per lane, so this row answers `frank lane show` even when the archive holds an
        // older line for the same lane (a revive continued it under its own id). A failed append keeps the rows.
        let rows: Vec<&Lane> = doomed.iter().filter_map(|id| latest.get(id)).collect();
        archive.append_logged(&rows);
        order.retain(|id| !doomed.contains(id));
        for id in &doomed {
            latest.remove(id);
        }
        // One decoded row per lane from here on. Appends stay appends; only a start folds the
        // file, and only when a lane has more than one decoded row or a decoded row still holds
        // a report body. A row this build cannot decode is copied through, so the fold does not
        // delete a lane a later build can read. A crash mid-write leaves the old file whole.
        let has_body = text.lines().any(|line| {
            Lane::decode(line).is_some()
                && line.split('\t').nth(10).is_some_and(report_field_is_body)
        });
        lock(&shared).unread = unread;
        if has_body || decoded > latest.len() {
            let roster: Vec<(String, Arc<Lane>)> = order
                .iter()
                .filter_map(|id| latest.get(id).map(|lane| (id.clone(), Arc::new(lane.clone()))))
                .collect();
            queue_fold(path.clone(), &shared, roster, None);
        }

        let next_path = store.join(NEXT_ID_FILE);
        let stored = match fs::read_to_string(&next_path) {
            Ok(text) => match text.trim().parse::<u64>() {
                Ok(next) => Some(next),
                Err(err) => {
                    eprintln!("frank-daemon: cannot read {}: {err}", next_path.display());
                    None
                }
            },
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => {
                eprintln!("frank-daemon: cannot read {}: {err}", next_path.display());
                None
            }
        };
        let from_rows = latest
            .keys()
            .filter_map(|id| id.strip_prefix("lane-")?.parse::<u64>().ok())
            .max()
            .map_or(1, |highest| highest.saturating_add(1));

        let mut orch = Self::new(limits, daemon_permits, store, cwd, retro_tree, resolver);
        orch.next_id = from_rows.max(stored.unwrap_or(0)); orch.starts = starts;
        orch.spawn_tags = spawn_tags;
        orch.triggers = triggers;

        for id in order {
            let Some(mut lane) = latest.remove(&id) else {
                continue;
            };
            lane.start_head = orch.starts.get(&lane.id).cloned();
            let running = lane.state == LaneState::Running;
            // The tree counts the cap, so only a lane that is still live goes back into it. A
            // terminal lane keeps its row and its place in the roster, and holds no slot.
            if running {
                let registered = match lane.parent.as_deref() {
                    Some(parent) => {
                        // A task child may share its parent's seat. The spawn or revive that wrote this row
                        // already applied the self-seat rule, so load does not apply it again.
                        match orch.tree.register_child(&id, parent, &lane.seat, true) {
                            // The parent settled while this lane still runs, so the tree no longer holds it.
                            Err(TreeError::ParentGone(_)) => orch
                                .tree
                                .register_orphan(&id, &lane.seat, parent, lane.depth),
                            admitted => admitted,
                        }
                    }
                    None => orch.tree.register(&id, &lane.seat, None),
                };
                if let Err(err) = registered {
                    eprintln!("frank-daemon: lane {id} holds no slot on load: {err}");
                }
            }
            orch.accounting.ensure(&id);
            orch.accounting.record_restored(
                &id,
                lane.tokens.unwrap_or(0),
                TokenSplit::from_counts(lane.input_tokens, lane.output_tokens, lane.cached_tokens),
            );
            orch.accounting
                .record_cost(&id, lane.cost_micros.unwrap_or(0));
            let at = orch.order.len();
            orch.insert_row(at, lane);
        }
        orch.handoff = handoff; // recorded trusted; only a lane with no line derives
        { let mut by_id: BTreeMap<String, Lane> = BTreeMap::new();
          for id in orch.order.clone() { if let Some(l) = orch.lanes.remove(&id) { by_id.insert(id, l); } }
          handoff::fill_handoff(&orch.order.clone(), &mut by_id, &orch.handoff, &|s| orch.resolver.seat_delegation(s));
          for lane in by_id.into_values() { orch.lanes.insert(lane); } }
        orch.shared = shared;
        orch.archive = archive;
        orch.state_version += 1;
        orch.rebuild_spend();
        orch.retire_settled(None);
        orch.today = Today::seeded(orch.known_rows(), SystemTime::now());
        orch
    }

    /// The seat resolved against the live settings, which re-read before each resolve, the way a
    /// spawn resolves it. `Ok(None)` when the seat is not loaded.
    pub(crate) fn resolve_seat(&self, seat: &str) -> Result<Option<ResolvedLane>, SpawnError> {
        self.resolver.resolve(&ResolveRequest {
            seat: seat.to_owned(),
            model: None,
        })
    }

    /// The seat's model rows with `@role` entries expanded, for the outage admission gate.
    pub(crate) fn seat_rows(&self, seat: &str) -> Vec<String> {
        self.resolver.seat_rows(seat)
    }

    /// The names of the seats this daemon's agent dir loads, the list a placing daemon checks a seat against.
    pub(crate) fn seat_names(&self) -> Vec<String> {
        self.resolver.seat_names()
    }

    /// The approval mode this daemon's held generation loads, for `Op::Status`.
    pub(crate) fn placed_settings(&self) -> Option<frank_types::ApprovalMode> {
        self.resolver.placed_settings()
    }

    /// The anthropic account labels this daemon's held generation loads, for `Op::Status`.
    pub(crate) fn anthropic_accounts(&self) -> Vec<String> {
        self.resolver.anthropic_accounts()
    }

    /// The live generation a seat-list refresh checks, with its stamp. `None` for a fixed resolver.
    pub(crate) fn seat_refresh_source(&self) -> Option<(Arc<Generation>, InputStamp, Arc<StampCache>)> {
        self.resolver.live_source()
    }

    /// The generation the next `reserve` resolves its seat against, reloaded first when an input file moved; `None` for a fixed resolver.
    pub(crate) fn live_generation(&self) -> Option<Arc<Generation>> {
        self.resolver.generation()
    }

    /// Installs a generation a seat-list refresh rebuilt from `source`.
    pub(crate) fn install_seats(&self, source: &Arc<Generation>, next: Arc<Generation>, stamp: InputStamp) {
        self.resolver.install(source, next, stamp);
    }

    /// The id the next [`Orch::reserve`] with this `taken` mints.
    pub fn next_lane_id(&self, taken: &BTreeSet<String>) -> String {
        format!("lane-{}", self.next_seq(taken))
    }

    /// The number of the next lane id: the counter, past every id `taken` holds.
    fn next_seq(&self, taken: &BTreeSet<String>) -> u64 {
        let mut candidate = self.next_id;
        while taken.contains(&format!("lane-{candidate}")) {
            candidate += 1;
        }
        candidate
    }

    /// Admit a lane. Takes one daemon permit and returns the new lane id. `taken` holds the ids whose
    /// `frank/lane/<id>` branch already exists in the repository the lane starts in; the id skips past them.
    pub fn reserve(
        &mut self,
        request: Reserve,
        taken: &BTreeSet<String>,
    ) -> Result<String, SpawnError> {
        // The model the spawn named, kept beside the resolver's pick on the row.
        let launch_model = request.model.clone();
        let resolved = match self.resolver.resolve(&ResolveRequest {
            seat: request.seat.clone(),
            model: request.model.or(request.profile_model),
        }) {
            Ok(Some(resolved)) => resolved,
            Ok(None) => {
                let reason = self.resolver.skip_reason(&request.seat);
                return Err(SpawnError::UnknownSeat(request.seat.clone(), reason));
            }
            Err(error) => return Err(error),
        };
        self.set_max_total(request.max_total);
        // A lane that waits for room takes its permit when a worker claims it.
        let permit = (!request.waits)
            .then(|| self.permits.try_acquire(1))
            .transpose()
            .map_err(|_| SpawnError::AtCapacity {
                cap: self.permits.limit(),
            })?;
        if request.waits {
            self.set_max_total(0);
        }
        let candidate = self.next_seq(taken);
        let id = format!("lane-{candidate}");
        let tree_lane = self.admit_tree_lane(
            &id,
            &resolved.seat,
            request.parent.as_deref(),
            request.allow_self_seat,
            request.revived_by,
            request.revived_from.as_deref(),
        );
        self.set_max_total(request.max_total);
        let tree_lane = tree_lane?;
        let next = candidate + 1;
        let next_written = write_next_id(&self.store, &self.shared, &id, next);
        self.next_id = next;
        let depth = self.tree.depth_of(&id).unwrap_or(tree_lane.depth);
        // A parent this daemon does not know gives a worker.
        let parent_tier = request.parent.as_deref().map(|parent| {
            self.lane_or_archived(parent)
                .map_or(LaneTier::Worker, |lane| lane.tier)
        });
        let tier = LaneTier::of(self.resolver.seat_delegation(&resolved.seat), parent_tier);
        // A revive keeps what `frank lane budget` set on the lane it continues.
        let set_budget = request
            .revived_from
            .as_deref()
            .and_then(|from| self.lane_or_archived(from))
            .map(|from| from.set_budget.clone())
            .unwrap_or_default();
        let lane = Lane {
            id: id.clone(),
            label: request.label.clone(),
            state: LaneState::Running,
            seat: resolved.seat,
            model: Some(resolved.model),
            chain: request.chain,
            seat_named: Vec::new(),
            thinking: None,
            tokens: None,
            input_tokens: None,
            output_tokens: None,
            cached_tokens: None,
            cost_micros: None,
            action: "starting".to_owned(),
            placed: String::new(),
            error: None,
            report: None,
            budget: self.child_budget(request.parent.as_deref(), request.budget),
            parent: request.parent,
            transcript: None,
            depth,
            active: false,
            idle: IdleState::Untracked,
            key: request.key,
            branch: None,
            head: None,
            start_head: None,
            project: request.cwd.as_deref().map(frank_rpc::project::project_root),
            cwd: request.cwd,
            hub_cwd: request.hub_cwd,
            mail_home: request.mail_home,
            write: request.write,
            shares_checkout: request.shares_checkout,
            session: request.session,
            remote: None,
            workflow: None,
            judge: None,
            settles: 0,
            tool_ceiling: request.tool_ceiling,
            revived_from: request.revived_from,
            revived_by: request.revived_by,
            launch_model,
            model_grants: request.model_grants,
            role_routes: request.role_routes,
            mail_owed: None,
            set_budget,
            report_to: None,
            width_cap: request.width_cap,
            casualty_at: None,
            settled_at: None,
            started_at: Some(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |since| since.as_secs())),
            playbook: None,
            deliverable: None,
            priority: request.priority,
            profile: request.profile,
            trust: request.trust,
            approval_mode: request.approval_mode,
            review_head: request.review_head, tier, gate_handoff: request.gate_handoff, result_check: request.result_check, approval_target: request.approval_target, extra_fields: Vec::new(),
        };
        // Queued ahead of the row, so a stored row's context is stored too, and a lane with none
        // never reads the file of an older lane that had its id.
        self.contexts.record(&lane.id, request.context.filter(|context| !context.is_empty()));
        let row_written = append_row(&self.store, &self.shared, &lane);
        let written: Written = Box::pin(async move {
            let next = written_result(next_written.await);
            let row = written_result(row_written.await);
            next.and(row)
        });
        self.written = Some(written);
        // Record the mode in the sidecar (set-once, both ways; a crash before it derives).
        handoff::record_handoff(&self.store, &mut self.handoff, &id, request.gate_handoff);
        self.accounting.ensure(&id);
        self.accounting.record_dispatch(&id);
        // A newest lane that revives none and has no session file continues no row and has no successor,
        // so a current map stays. One already behind the roster is dropped, not brought up to date.
        let cache = self.successor_cache.get_mut();
        match cache {
            Some(kept)
                if kept.len == self.order.len()
                    && lane.revived_from.is_none()
                    && lane.transcript.is_none() =>
            {
                kept.len += 1
            }
            _ => *cache = None,
        }
        self.insert_row(self.order.len(), lane);
        self.admit_spend(&id);
        if let Some(permit) = permit {
            self.held.insert(id.clone(), permit);
        } else {
            self.mark_waiting(&id);
        }
        Ok(id)
    }

    /// The lane store write failure sequence now. A caller takes it before its spawn and passes it to
    /// [`Orch::persisted_since`].
    pub fn write_mark(&self) -> u64 {
        lock(&self.shared).failure_seq
    }

    /// [`Orch::persisted_since`] for a change made without yielding, such as a cancel and its cascade:
    /// every write numbered between `mark` and this call is the caller's, whichever lane it names.
    pub fn persisted_span(&self, mark: u64) -> impl Future<Output = Result<(), String>> + 'static {
        let shared = Arc::clone(&self.shared);
        let end = self.write_mark();
        let ack = orch_writer().submit_acked(|| ());
        async move {
            let _ = ack.await;
            match lock(&shared).failures.values().find(|(seq, _)| *seq > mark && *seq <= end) {
                Some((_, message)) => Err(format!("lane store write failed: {message}")),
                None => Ok(()),
            }
        }
    }

    /// Resolves once the queued lane store writes have finished: `Err` when a write of one of `lanes`
    /// failed after `mark`. A failure of another lane does not fail the caller.
    pub fn persisted_since(&self, mark: u64, lanes: &[String]) -> impl Future<Output = Result<(), String>> + 'static + use<> {
        let shared = Arc::clone(&self.shared);
        let lanes = lanes.to_vec();
        let ack = orch_writer().submit_acked(|| ());
        async move {
            let _ = ack.await;
            let state = lock(&shared);
            for lane in &lanes {
                if let Some((seq, message)) = state.failures.get(lane)
                    && *seq > mark
                {
                    return Err(format!("lane store write failed: {message}"));
                }
            }
            Ok(())
        }
    }

    /// The writes the last successful [`Orch::reserve`] queued: its next id and its row. Await it before
    /// the admission is acknowledged, so the ack never runs ahead of the row's write.
    pub fn take_written(&mut self) -> Written {
        match self.written.take() {
            Some(written) => written,
            None => Box::pin(async { Ok(()) }),
        }
    }

    /// Give a running lane its worker. A suspended or revived lane takes a permit again first.
    pub fn claim(&mut self, lane: &str) -> Claim {
        let Some(entry) = self.lanes.get(lane) else {
            return Claim::Unknown;
        };
        if entry.active {
            return Claim::Busy;
        }
        if entry.state != LaneState::Running {
            return Claim::Terminal;
        }
        if !self.held.contains_key(lane) {
            match self.permits.try_acquire(1) {
                Ok(permit) => {
                    self.held.insert(lane.to_owned(), permit);
                }
                Err(_) => return Claim::AtCapacity,
            }
        }
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.active = true;
            entry.idle = IdleState::Untracked;
            entry.action = "running".to_owned();
        }
        self.persist(lane);
        Claim::Granted
    }

    /// Take the permit of a lane a restart left `Running` with no worker, so the lane runs again
    /// under its own id. The row never left `Running`, so its place in the tree is kept. Refused
    /// for a lane that is not `Running`, that already holds a permit, or that is another
    /// machine's.
    pub fn revive_unstarted(&mut self, lane: &str) -> bool {
        let Some(entry) = self.lanes.get(lane) else {
            return false;
        };
        if entry.state != LaneState::Running
            || entry.remote.is_some()
            || self.held.contains_key(lane)
        {
            return false;
        }
        let Ok(permit) = self.permits.try_acquire(1) else {
            return false;
        };
        self.held.insert(lane.to_owned(), permit);
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.action = "resuming".to_owned();
        }
        self.persist(lane);
        true
    }

    /// Re-arm a terminal lane for another run, taking a fresh permit.
    pub fn rearm(&mut self, lane: &str) -> Rearm {
        let (parent, seat, depth) = match self.lanes.get(lane) {
            Some(entry) if entry.active => return Rearm::Busy,
            Some(entry) if entry.state == LaneState::Running => return Rearm::NotTerminal,
            Some(entry) => (entry.parent.clone(), entry.seat.clone(), entry.depth),
            None => return Rearm::Unknown,
        };
        if let Some(live) = self.resolver.generation() {
            self.set_max_total(live.settings().get::<LanesSettings>().max_total);
        }
        let permit = match self.permits.try_acquire(1) {
            Ok(permit) => permit,
            Err(_) => return Rearm::AtCapacity,
        };
        // The tree counts the live-lane cap, so the re-armed lane takes its slot again. A parent
        // that already left the tree keeps its link: the lane is an orphan under the parent id its
        // row names, at the depth the row stores, so cancel(parent) still reaches it. Any other
        // refusal, such as the depth or total ceiling, leaves the lane as it was: it does not run.
        let slot = match parent.as_deref() {
            // A `task` child may share its parent's seat, so the same rule the spawn checks
            // applies on re-arm.
            Some(parent) => match self.tree.register_child(lane, parent, &seat, true) {
                Err(TreeError::ParentGone(_)) => {
                    self.tree.register_orphan(lane, &seat, parent, depth)
                }
                admitted => admitted,
            },
            None => self.tree.register(lane, &seat, None),
        };
        if let Err(err) = slot {
            return Rearm::TreeRefused(SpawnError::from(err));
        }
        *self.successor_cache.get_mut() = None;
        self.today.take_back(lane);
        if let Some(entry) = self.set_state(lane, LaneState::Running) {
            entry.report = None;
            entry.error = None;
            entry.idle = IdleState::Untracked;
            entry.action = "starting".to_owned();
            entry.workflow = None;
            entry.settled_at = None;
            entry.mail_owed = None;
        }
        self.held.insert(lane.to_owned(), permit);
        self.persist(lane);
        Rearm::Rearmed
    }

    /// Records that a revive is rearming a settled lane. Called before the rearm, so a reader that
    /// took an epoch earlier sees the revive through [`Orch::seen_revive_epoch`].
    pub fn mark_revive_epoch(&self) {
        self.revive_epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether a revive has run since `epoch` was read from `revive_epoch`.
    pub fn seen_revive_epoch(&self, epoch: u64) -> bool {
        self.revive_epoch.load(Ordering::Relaxed) > epoch
    }

    /// Stamp a running lane as a restart casualty with the current time, so `lanes.casualtyKeepSecs`
    /// counts from this restart. Called before the settle that ends the lane, so that settle prunes
    /// with the stamp in place.
    pub fn mark_casualty(&mut self, lane: &str) {
        let Some(entry) = self.lanes.get_mut(lane) else {
            return;
        };
        entry.casualty_at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .map(|since| since.as_secs());
        self.persist(lane);
    }

    /// Mark `lane` as owing its report mail. A running lane's mark is stored by the settle that
    /// follows, in the same row write; a settled lane's is stored at once.
    pub fn owe_mail(&mut self, lane: &str, owed: MailOwed) {
        let Some(entry) = self.lanes.get_mut(lane) else {
            return;
        };
        entry.mail_owed = Some(owed);
        if entry.state != LaneState::Running {
            self.persist(lane);
        }
    }

    /// Clear `lane`'s mark once its report mail is in the recipient's inbox.
    pub fn mail_sent(&mut self, lane: &str) {
        if self.lanes.get_mut(lane).and_then(|entry| entry.mail_owed.take()).is_some() {
            self.persist(lane);
        }
    }

    /// The report mail settled roster lanes still owe, by lane id.
    pub fn owed_mail(&self) -> Vec<(String, MailOwed)> {
        self.roster()
            .into_iter()
            .filter(|lane| lane.state != LaneState::Running)
            .filter_map(|lane| Some((lane.id.clone(), lane.mail_owed.clone()?)))
            .collect()
    }

    /// End a running lane. Idempotent: a lane that already ended is left as it was.
    pub fn settle(&mut self, lane: &str, outcome: LaneOutcome, report: Option<&str>) {
        let line = self.report_lines.remove(lane);
        let Some(entry) = self.lanes.get(lane) else {
            return;
        };
        if entry.state != LaneState::Running {
            // A late failure must not leave a null error on the row.
            if entry.state == LaneState::Failed
                && entry.error.as_deref().is_none_or(|text| text.trim().is_empty())
            {
                if let Some(entry) = self.lanes.get_mut(lane) {
                    entry.error = Some(one_line(""));
                }
                self.persist(lane);
            }
            return;
        }
        let generation = self.resolver.generation();
        let (state, error) = match outcome {
            LaneOutcome::Completed => {
                self.accounting.record_completion(lane);
                (LaneState::Completed, None)
            }
            LaneOutcome::Failed(message) => {
                self.accounting.record_error(lane);
                (LaneState::Failed, Some(one_line(&message)))
            }
            LaneOutcome::Cancelled(reason) => (LaneState::Cancelled, Some(one_line(&reason))),
            LaneOutcome::Budget(message) => (LaneState::Budget, Some(one_line(&message))),
        };
        let action = if state == LaneState::Cancelled {
            "cancelled"
        } else {
            "settled"
        };
        // A settled lane with no session file stops standing in as the row a later lane continues from
        // (`successor_map`); one with a session file is in the map before and after its settle, so the
        // map is kept for the lanes still settling.
        if self.lanes.get(lane).is_some_and(|entry| entry.transcript.is_none()) {
            *self.successor_cache.get_mut() = None;
        }
        let settled = SystemTime::now();
        // What the workflow check reads, owned: it runs off the loop.
        let mut checked = None;
        if let Some(entry) = self.set_state(lane, state) {
            entry.settles += 1;
            checked = Some((entry.seat.clone(), entry.transcript.clone(), entry.settles));
            entry.error = error;
            entry.report = report_clip(report);
            entry.action = action.to_owned();
            entry.active = false;
            entry.idle = IdleState::Untracked;
            entry.settled_at = settled
                .duration_since(SystemTime::UNIX_EPOCH)
                .ok()
                .map(|since| since.as_secs());
        }
        self.today.settled(lane, state, settled);
        self.held.remove(lane);
        // Its slot is back the moment it ends: the tree's count is the live-lane cap.
        self.tree.unregister(lane);
        self.persist(lane);
        // Before the prune, which can drop the row that names the target.
        self.write_report_line(lane, line, report);
        self.prune_settled(lane);
        if let Some(generation) = generation {
            let settings = generation.settings();
            let lanes = settings.get::<LanesSettings>();
            let has_transcript = self
                .lanes
                .get(lane)
                .is_some_and(|entry| entry.transcript.is_some());
            if lanes.retro_auto && has_transcript {
                let ledger = frank_settings::gate::derived_value(settings, "lanes.retroLedger");
                // The script reads lanes.tsv, so the retro runs as a writer job, after this settle's row is written.
                let retro = (
                    lanes.clone(),
                    ledger,
                    lane.to_owned(),
                    self.store.join(LANES_FILE),
                    self.cwd.clone(),
                    self.retro_tree.clone(),
                );
                let submitted = orch_writer().submit(move || {
                    let (lanes, ledger, lane, lanes_file, cwd, tree) = retro;
                    spawn_retro(&lanes, &ledger, &lane, &lanes_file, &cwd, tree.as_deref());
                });
                if submitted.is_err() {
                    eprintln!("frank-daemon: lane retro for {lane} skipped: orch writer thread is gone");
                }
            }
            if let Some((seat, transcript, settle)) = checked {
                let this = self.this.clone();
                let lane = lane.to_owned();
                crate::slow_step::spawn_named("lane_workflow_check", async move {
                    let checking = tokio::task::spawn_blocking(move || {
                        workflow::verdict(&seat, transcript.as_deref(), &generation)
                    });
                    match checking.await {
                        Ok(verdict) => {
                            if let Some(orch) = this.upgrade() {
                                orch.borrow_mut().record_workflow(&lane, settle, verdict);
                            }
                        }
                        Err(error) => {
                            eprintln!("frank-daemon: lane workflow check for {lane} failed: {error}");
                        }
                    }
                });
            }
        }
    }

    /// Drops the tally a settle judge left for an earlier report, so a new run's report is judged
    /// afresh. A carried wake does not call it, so its tally stays.
    pub fn clear_judge(&mut self, lane: &str) {
        let Some(entry) = self.lanes.get_mut(lane) else {
            return;
        };
        entry.judge = None;
        self.persist(lane);
    }

    /// Records the settle judge's tally on `lane`. The judge scores after the settle has already
    /// ended the lane, so a Running lane here was re-armed since that settle: the tally scores a
    /// run it no longer describes, and is dropped. So is a tally for an earlier settle than
    /// `settle`, the count `Lane::settles` held when the judge was spawned: a judge window can
    /// outlast a revive's settle.
    pub fn record_judge(&mut self, lane: &str, settle: u32, tally: JudgeTally) {
        let Some(entry) = self.lanes.get_mut(lane) else {
            return;
        };
        if entry.state == LaneState::Running || entry.settles != settle {
            return;
        }
        entry.judge = Some(tally);
        self.persist(lane);
    }

    /// Records the workflow check's verdict on `lane`, dropped under the same rule as
    /// [`Orch::record_judge`]: the lane runs again, or settled again after settle `settle`.
    pub fn record_workflow(&mut self, lane: &str, settle: u32, verdict: WorkflowVerdict) {
        let Some(entry) = self.lanes.get_mut(lane) else {
            return;
        };
        if entry.state == LaneState::Running || entry.settles != settle {
            return;
        }
        entry.workflow = Some(verdict);
        self.persist(lane);
    }

    /// The refusal for a cancel of `lane` from `session` when the lane's recorded session is another one.
    /// A lane with no recorded session, or a cancel with no requesting session, is never refused.
    pub fn owner_refusal(&self, lane: &str, session: Option<&str>) -> Option<String> {
        let requester = session?;
        let owner = self.lanes.get(lane)?.session.as_deref()?;
        (owner != requester).then(|| {
            format!("lane {lane} belongs to session {owner}; cancel refused from {requester}")
        })
    }

    /// Cancel `lane` and every lane under it, deepest first, each settled with `reason`. Returns the
    /// lanes this call settled, so the caller can stop their workers. A cancel from `session` is
    /// refused, with the lane left running, when another session owns `lane`.
    /// Settled lanes leave the tree, so the walk reads the rows.
    pub fn cancel(
        &mut self,
        lane: &str,
        reason: &str,
        session: Option<&str>,
    ) -> Result<Vec<String>, String> {
        if let Some(refusal) = self.owner_refusal(lane, session) {
            return Err(refusal);
        }
        let mut ids = vec![lane.to_owned()];
        let mut index = 0;
        while index < ids.len() {
            let parent = ids[index].clone();
            for child in self.children_of(&parent) {
                if !ids.contains(&child.id) {
                    ids.push(child.id.clone());
                }
            }
            index += 1;
        }
        let mut stopped = Vec::new();
        for id in ids.into_iter().rev() {
            let running = self
                .lanes
                .get(&id)
                .is_some_and(|entry| entry.state == LaneState::Running);
            if running {
                self.settle(&id, LaneOutcome::Cancelled(reason.to_owned()), None);
                stopped.push(id);
            }
        }
        Ok(stopped)
    }

    /// Change the model a lane runs on.
    pub fn set_model(&mut self, lane: &str, model: String) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.model = Some(model);
        }
        self.persist(lane);
    }

    /// Moves a lane to `model` without pinning it: the row's model follows, and any launch pin is cleared, so
    /// the lane follows its seat again. `restore_pin` undoes it.
    pub fn unpin_model(&mut self, lane: &str, model: String) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.model = Some(model);
            entry.launch_model = None;
        }
        self.persist(lane);
    }

    /// Pin a running lane to `model` at `thinking` in one row write: the row's model, the model its
    /// resume, wake and revival launch with, and its level, so a crash before the live chat switches
    /// still resumes on the new model. The chain of a lane that carries routes stands for its seat's rows,
    /// so the pin replaces it: the lane resumes on `model` alone, as one that carries no chain does.
    pub fn pin_model(&mut self, lane: &str, model: String, thinking: Option<String>) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.launch_model = Some(model.clone());
            entry.model = Some(model);
            entry.thinking = thinking;
            if !entry.role_routes.is_empty() {
                entry.chain.clear();
            }
        }
        self.persist(lane);
    }

    /// Restore the row `pin_model` overwrote from the values it held before the pin, `launch_model` and
    /// `chain` included, so a refused swap leaves the lane row exactly as it was. `pin_model` always writes
    /// `Some(model)` into `launch_model`; restoring reinstates the prior `None` when the spawn left
    /// the lane to its seat.
    pub fn restore_pin(
        &mut self,
        lane: &str,
        launch_model: Option<String>,
        chain: Vec<String>,
        model: Option<String>,
        thinking: Option<String>,
    ) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.launch_model = launch_model;
            entry.chain = chain;
            entry.model = model;
            entry.thinking = thinking;
        }
        self.persist(lane);
    }

    /// Record the effective thinking level a lane's chat runs at, or `None` when its model has no
    /// reasoning.
    pub fn set_thinking(&mut self, lane: &str, thinking: Option<String>) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.thinking = thinking;
        }
        self.persist(lane);
    }

    /// Rewrite the error text a settled lane's row carries, so a lane a provider outage paused
    /// names the outage instead of the transport error the pause grew from.
    pub fn set_error(&mut self, lane: &str, error: String) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.error = Some(one_line(&error));
        }
        self.persist(lane);
    }

    /// Rewrite the error a settled lane's row carries with the whole failure on one line: its
    /// trimmed non-empty lines joined with a space, with no length cut, so a git `fatal:` line
    /// survives alongside the first line `settle` kept.
    pub fn set_error_full(&mut self, lane: &str, error: String) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.error = Some(
                error
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
        self.persist(lane);
    }

    /// Record the session file a lane's chat saves to.
    pub fn set_transcript(&mut self, lane: &str, transcript: PathBuf) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            if entry.transcript.as_ref() != Some(&transcript) {
                self.state_version += 1;
                // A first session file that no row holds, on a lane that revives none, links no rows.
                let cache = self.successor_cache.get_mut();
                let unchanged = entry.transcript.is_none()
                    && entry.revived_from.is_none()
                    && cache
                        .as_mut()
                        .is_some_and(|kept| kept.transcripts.insert(transcript_key(&transcript)));
                if !unchanged {
                    *cache = None;
                }
            }
            entry.transcript = Some(transcript);
        }
        self.persist(lane);
    }

    /// Set the action note a settled lane's row shows in `frank lane list`, in place of `settled`.
    pub fn set_action(&mut self, lane: &str, action: String) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.action = action;
        }
        self.persist(lane);
    }

    /// A queued lane leaves the revive queue: its action stops reading `revive queued`, and a lane whose
    /// revive never ran (`unrevived`) stops naming the outage it waited on in its error. Every
    /// exit from the queue goes through here, so the row never keeps a wait with nothing to wake it.
    pub fn unqueue(&mut self, lane: &str, unrevived: bool) {
        let Some(entry) = self.lanes.get_mut(lane) else {
            return;
        };
        if unrevived
            && let Some(text) = crate::lanes::revive::unrevived_error(entry.error.as_deref())
        {
            entry.error = Some(text.to_owned());
        }
        entry.action = "settled".to_owned();
        self.persist(lane);
    }

    /// A lane an outage holds for its revive, cancelled by its client: it ends cancelled, with the reason
    /// as its error, so its row no longer names the outage it waited on and a placed lane's mirror stops
    /// following it. A lane that is not failed is left to `cancel`.
    pub fn cancel_parked(&mut self, lane: &str, reason: &str) {
        if self.lanes.get(lane).is_none_or(|entry| entry.state != LaneState::Failed) {
            return;
        }
        *self.successor_cache.get_mut() = None;
        self.today.take_back(lane);
        let Some(entry) = self.set_state(lane, LaneState::Cancelled) else {
            return;
        };
        entry.error = Some(one_line(reason));
        entry.action = "cancelled".to_owned();
        self.persist(lane);
    }

    /// Record where the lane runs and why, the `placed` text its spawn decided.
    pub fn set_placed(&mut self, lane: &str, placed: String) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.placed = placed;
        }
        self.persist(lane);
    }

    /// Record the main checkout a machine lane's source belongs to. A local lane gets its project at
    /// reserve, from its cwd.
    pub fn set_project(&mut self, lane: &str, project: PathBuf) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.project = Some(project);
        }
        self.persist(lane);
    }

    /// Clear the local checkout of a machine lane: it runs on the peer, so its row keeps no cwd. A local
    /// lane's cwd is set at reserve, and a machine lane is reserved before its placement is known.
    pub fn clear_cwd(&mut self, lane: &str) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.cwd = None;
        }
        self.persist(lane);
    }

    /// The `context` `lane` was admitted with, `None` when its spawn gave none or a daemon that
    /// did not keep it admitted the lane.
    pub fn context(&self, lane: &str) -> Option<String> {
        self.contexts.get(lane)
    }

    /// Replace a lane's stored context once the receiver resolved its repo-root markers.
    pub fn record_context(&self, lane: &str, context: Option<&str>) {
        let context = context.map(str::to_owned).filter(|text| !text.is_empty());
        if self.context(lane) != context {
            self.contexts.record(lane, context);
        }
    }

    /// Change several fields of a lane's row in one write.
    pub fn amend_row(&mut self, lane: &str, edit: impl FnOnce(&mut Lane)) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            self.state_version += 1;
            edit(entry);
        }
        self.persist(lane);
    }

    /// Moves `child` under `new_parent`. `amend_row` cannot: `Registry::insert` is what unindexes the old
    /// parent and indexes the new one. `false` when no lane `child` is held.
    pub fn reparent(&mut self, child: &str, new_parent: &str) -> bool {
        let Some(row) = self.lanes.get(child) else {
            return false;
        };
        let mut row = row.clone();
        row.parent = Some(new_parent.to_owned());
        self.lanes.insert(row);
        self.persist(child);
        true
    }

    /// Record the retry key of the spawn that started a lane, so a repeat of that spawn finds it.
    pub fn set_key(&mut self, lane: &str, key: String) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.key = Some(key);
        }
        self.persist(lane);
    }

    /// Record the `--report-to` target of a lane just reserved.
    pub fn set_report_to(&mut self, lane: &str, target: String) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.report_to = Some(target);
        }
        self.persist(lane);
    }

    pub fn held(&self, lane: &str) -> bool { self.holds.contains(lane) }
    /// The runtime holds a settled lane for its child's wake run; the archive must keep it.
    pub fn set_hold(&mut self, lane: &str, held: bool) {
        let changed = if held {
            self.holds.insert(lane.to_owned())
        } else {
            self.holds.remove(lane)
        };
        if changed {
            self.state_version += 1;
        }
    }

    /// Forget the key of a lane, so a spawn under that key no longer replays it.
    pub fn clear_key(&mut self, lane: &str) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.key = None;
        }
        self.persist(lane);
    }

    /// Record the branch a write lane commits to and the commit it is at.
    pub fn set_head(&mut self, lane: &str, branch: Option<String>, head: String) {
        let Some(entry) = self.lanes.get_mut(lane) else {
            return;
        };
        let changed = (branch.is_some() && entry.branch != branch)
            || entry.head.as_deref() != Some(head.as_str());
        if !changed {
            return;
        }
        if branch.is_some() {
            entry.branch = branch;
        }
        entry.head = Some(head);
        self.persist(lane);
    }

    /// Record the branch a write lane commits to, keeping the commit the row already names.
    pub fn set_branch(&mut self, lane: &str, branch: String) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.branch = Some(branch);
        }
        self.persist(lane);
    }

    /// Make `lane` a mirror of a lane another machine runs, or update the mirror. The lane's worker
    /// is outside the daemon, so it holds no permit of this daemon.
    pub fn set_remote(&mut self, lane: &str, remote: Remote, action: String) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            // [`successor_map`] reads only whether the row is local.
            if entry.remote.is_none() {
                *self.successor_cache.get_mut() = None;
            }
            entry.remote = Some(remote);
            entry.action = action;
        }
        self.held.remove(lane);
        self.persist(lane);
    }

    /// End the mirror of a lane its machine did not take: the row is local again, in `cwd`, with the
    /// approval mode its spawn named.
    pub fn bring_home(&mut self, lane: &str, cwd: PathBuf, mode: Option<frank_types::ApprovalMode>) {
        if let Some(entry) = self.lanes.get_mut(lane) {
            *self.successor_cache.get_mut() = None;
            entry.remote = None;
            entry.cwd = Some(cwd);
            entry.approval_mode = mode;
            entry.action = "starting".to_owned();
        }
        self.persist(lane);
    }

    /// The lane that carries retry key `key`: the latest admitted lane that carries it. A lane past
    /// `lanes.keepSettled` has left the roster, so a retry still finds its archived row.
    pub fn lane_by_key(&self, key: &str) -> Option<Lane> {
        self.order
            .iter()
            .rev()
            .filter_map(|id| self.lanes.get(id))
            .find(|lane| lane.key.as_deref() == Some(key))
            .cloned()
            .or_else(|| self.archive.lane_by_key(key))
    }

    /// Record spend. A `Spend` with no price leaves the lane's price as it was.
    pub fn spend(&mut self, lane: &str, spent: Spend) {
        if self.record_spend(lane, spent) {
            self.persist(lane);
        }
    }

    /// Record spend on the lane's row and leave the store for the lane's settle: a running lane's
    /// tokens and price grow with every model call, and rewriting every lane's row per call would
    /// cost more than the panel's live column is worth. The settle persists the row it ends with.
    pub fn spend_live(&mut self, lane: &str, spent: Spend) {
        self.record_spend(lane, spent);
    }

    /// Store every running local lane's row. A restart or reload hands those lanes to the next
    /// daemon without a settle, and the next daemon reads their tokens and price from the store,
    /// so what [`Self::spend_live`] holds only in memory must be written before this one exits.
    pub fn persist_running_rows(&self) {
        self.order
            .iter()
            .filter_map(|id| self.lanes.get(id))
            .filter(|lane| lane.state == LaneState::Running && lane.remote.is_none())
            .for_each(|lane| append_row_logged(&self.store, &self.shared, lane));
    }

    /// Replace a peer-run lane's token totals with the peer's running totals, so the row shows the
    /// peer's figure rather than a sum of its earlier reports. Like `spend_live`, it leaves the store
    /// for the lane's settle.
    pub fn set_totals(&mut self, lane: &str, tokens: u64, split: Option<TokenSplit>) {
        if self.lanes.get(lane).is_none() {
            return;
        }
        self.accounting.replace_totals(lane, tokens, split);
        self.copy_counters(lane, false);
    }

    /// Replace a peer-run lane's price with the peer's running total (plus the legs before it). Like
    /// `set_totals`, it leaves the store for the lane's settle; it copies the price onto the row so
    /// the subtree sum an ancestor's cap reads includes a running placed lane's spend.
    pub fn set_cost(&mut self, lane: &str, cost_micros: u64) {
        if self.lanes.get(lane).is_none() {
            return;
        }
        self.accounting.replace_cost(lane, cost_micros);
        self.copy_counters(lane, true);
    }

    /// True when the lane is known, so the caller knows the row was there to change.
    fn record_spend(&mut self, lane: &str, spent: Spend) -> bool {
        if self.lanes.get(lane).is_none() {
            return false;
        }
        self.accounting.record_spend(lane, &spent);
        self.copy_counters(lane, spent.cost_micros.is_some());
        true
    }

    /// Copy the lane's counters onto its row; the price only when `with_cost`.
    fn copy_counters(&mut self, lane: &str, with_cost: bool) {
        let counters = self.accounting.get(lane);
        if let Some(entry) = self.lanes.get_mut(lane) {
            entry.tokens = Some(counters.tokens);
            entry.input_tokens = counters.input_tokens;
            entry.output_tokens = counters.output_tokens;
            entry.cached_tokens = counters.cached_tokens;
            if with_cost {
                entry.cost_micros = Some(counters.cost_micros);
            }
        }
        if with_cost {
            self.reprice_spend(lane);
        }
    }

    /// The roster in admission order: every live lane, the settled lanes whose row is fresh under
    /// `lanes.keepResultDays`, and the held restart casualties. See [`expired_results`]. A lane whose
    /// archive write failed is still listed, from the archive, until a later archive write lands it.
    pub fn roster(&self) -> Vec<Cow<'_, Lane>> {
        let stranded: BTreeSet<String> = lock(&self.shared)
            .stranded
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        let mut roster: Vec<Cow<'_, Lane>> = self
            .order
            .iter()
            .filter_map(|id| self.lanes.get(id))
            .map(Cow::Borrowed)
            .collect();
        roster.extend(
            stranded
                .iter()
                .filter(|id| self.lanes.get(id.as_str()).is_none())
                .filter_map(|id| self.archive.get(id))
                .map(Cow::Owned),
        );
        roster.sort_by_cached_key(|lane| lane_seq(&lane.id));
        roster
    }

    /// Puts `row` in the registry and its id at `at` in `order`.
    fn insert_row(&mut self, at: usize, row: Lane) {
        self.state_version += 1;
        self.order.insert(at, row.id.clone());
        self.running += usize::from(row.state == LaneState::Running);
        self.lanes.insert(row);
    }

    /// Takes a row out of the registry. The caller drops its id from `order`.
    fn remove_row(&mut self, lane: &str) {
        self.state_version += 1;
        self.stop_waiting(lane);
        if self.lanes.remove(lane).is_some_and(|row| row.state == LaneState::Running) {
            self.running -= 1;
        }
    }

    /// Writes a row's `state` and returns the row for the caller's other field writes.
    fn set_state(&mut self, lane: &str, state: LaneState) -> Option<&mut Lane> {
        if state != LaneState::Running {
            self.stop_waiting(lane);
        }
        let entry = self.lanes.get_mut(lane)?;
        self.state_version += 1;
        self.running += usize::from(state == LaneState::Running);
        self.running -= usize::from(entry.state == LaneState::Running);
        entry.state = state;
        Some(entry)
    }

    /// The `(finished, failed)` lanes this daemon settled today, on the local day now.
    pub fn today_counts(&self) -> (usize, usize) {
        self.today.counts(SystemTime::now())
    }

    /// How many roster lanes are running. Reads the kept count; no lane is visited.
    pub fn running_count(&self) -> usize {
        self.running - self.waiting.len()
    }

    /// How many roster lanes are running with any parent. Counts over `order` without building the roster.
    pub fn running_child_count(&self) -> usize {
        self.order
            .iter()
            .filter_map(|id| self.lanes.get(id))
            .filter(|lane| lane.state == LaneState::Running && lane.parent.is_some() && !self.is_waiting(&lane.id))
            .count()
    }

    /// How many roster lanes are running with `parent` as their parent. Counts over `order` without building the roster.
    pub fn running_children(&self, parent: &str) -> usize {
        self.order
            .iter()
            .filter_map(|id| self.lanes.get(id))
            .filter(|lane| lane.state == LaneState::Running && lane.parent.as_deref() == Some(parent) && !self.is_waiting(&lane.id))
            .count()
    }

    /// How many roster lanes are running and owned by `session`: those with `session` as their parent, and
    /// the `task` children of a root chat, which have no parent lane but record `session` as their session.
    /// A lane is counted once; a grandchild under another running lane is not counted here.
    pub fn running_owned_by(&self, session: &str) -> usize {
        self.order
            .iter()
            .filter_map(|id| self.lanes.get(id))
            .filter(|lane| {
                lane.state == LaneState::Running
                    && (lane.parent.as_deref() == Some(session)
                        || (lane.parent.is_none() && lane.session.as_deref() == Some(session)))
            })
            .count()
    }

    pub(crate) fn state_version(&self) -> u64 {
        self.state_version
    }

    /// The roster rows plus the archived rows of lanes the roster retired, in admission order, yielded
    /// lazily from the archive's compact decoded side table as the iterator advances. A revive reads the
    /// newest lane that shares a transcript, retired or not, so it needs both.
    pub fn known_rows(&self) -> impl DoubleEndedIterator<Item = Cow<'_, Lane>> + '_ {
        let mut roster: Vec<&Lane> = self
            .order
            .iter()
            .filter_map(|id| self.lanes.get(id))
            .collect();
        roster.sort_by_cached_key(|lane| lane_seq(&lane.id));
        KnownRows {
            lanes: &self.lanes,
            roster: roster.into_iter(),
            archived: self.archive.decoded_rows(),
            arch_front: None,
            arch_back: None,
        }
    }

    /// The rows of [`Self::known_rows`] whose transcript is `session`, in the same admission order.
    /// Archived rows are matched on their encoded transcript column before their cached fields are read.
    pub fn rows_for_transcript(&self, session: &Path) -> Vec<Cow<'_, Lane>> {
        let needle = registry::transcript_needle(&session.to_string_lossy());
        let mut roster: Vec<&Lane> = self
            .order
            .iter()
            .filter_map(|id| self.lanes.get(id))
            .filter(|lane| lane.transcript.as_deref() == Some(session))
            .collect();
        roster.sort_by_cached_key(|lane| lane_seq(&lane.id));
        let mut merged: Vec<Cow<'_, Lane>> = roster.into_iter().map(Cow::Borrowed).collect();
        for (id, encoded) in self.archive.encoded_rows() {
            if self.lanes.get(id).is_some()
                || !registry::encoded_transcript_matches(encoded, &needle)
            {
                continue;
            }
            if let Some(lane) = self.archive.cached_lane(id)
                && lane.transcript.as_deref() == Some(session)
            {
                merged.push(Cow::Owned(lane));
            }
        }
        merged.sort_by_cached_key(|lane| lane_seq(&lane.id));
        merged
    }

    /// Whether `lane` still goes on, so the worktree it works in must stay: it is running or held for
    /// a child's wake run. An ended lane that could be revived no longer keeps its folder; its chat
    /// and branch are enough for `frank lane revive` to check out a new worktree.
    pub(crate) fn goes_on(&self, lane: &Lane) -> bool {
        self.holds.contains(&lane.id) || lane.state == LaneState::Running
    }

    /// Whether the ended lane's directory is due: it no longer goes on (`Orch::goes_on`) and is not
    /// a held restart casualty (`lanes.casualtyKeepSecs` and `lanes.worktreeKeepHours`). A lane may
    /// still be in the roster or its row may have left for the archive (`lanes.keepSettled`); an
    /// unknown id is not due.
    pub fn worktree_due(&self, lane_id: &str, now: SystemTime) -> bool {
        let row = self
            .lanes
            .get(lane_id)
            .map(Cow::Borrowed)
            .or_else(|| self.archive.get(lane_id).map(Cow::Owned));
        row.is_some_and(|row| {
            let lane: &Lane = &row;
            !self.goes_on(lane)
                && !casualty_held(
                    lane,
                    now,
                    self.casualty_keep_secs.max(self.worktree_keep_secs),
                )
        })
    }

    /// One lane, if known.
    pub fn lane(&self, lane: &str) -> Option<&Lane> {
        self.lanes.get(lane)
    }

    /// The lane that continues `lane`'s session, if one does: a later roster row that revives it, or
    /// else a later local row that resumes the same session file. A later row that is not running
    /// and never built its chat (it failed before chat) never took the session over, so it is not
    /// a successor.
    pub fn successor_of(&self, lane: &str) -> Option<String> {
        self.successors().get(lane).cloned()
    }

    /// Whether a later roster row continues `lane`, the question `successors().contains_key(lane)`
    /// answers, without building the whole map: one scan of the rows after it. A settle asks this of
    /// every lane it ends, and while rows retire every settle the kept map is rebuilt.
    pub fn has_successor(&self, lane: &str) -> bool {
        successor_in(self.order.iter().filter_map(|id| self.lanes.get(id)), lane).is_some()
    }

    /// The successor of every lane that has one, keyed by lane id: the answer [`successor_of`] gives
    /// for each id, computed in one pass over the roster. A lane with no entry has no successor.
    /// The last map is kept and returned until a writer drops it, or the roster's length or stranded
    /// rows change (see the `successor_cache` field).
    pub fn successors(&self) -> Rc<BTreeMap<String, String>> {
        let mut cache = self.successor_cache.borrow_mut();
        // Read before the roster, so a change that lands while the map is built rebuilds it next time.
        let stranded = lock(&self.shared).stranded_epoch;
        if let Some(kept) = cache.as_ref()
            && kept.len == self.order.len()
            && kept.epoch == stranded
        {
            return Rc::clone(&kept.map);
        }
        let roster = self.roster();
        let map = Rc::new(successor_map(&roster));
        *cache = Some(SuccessorCache {
            len: self.order.len(),
            epoch: stranded,
            map: Rc::clone(&map),
            transcripts: roster
                .iter()
                .filter_map(|lane| lane.transcript.as_deref())
                .map(transcript_key)
                .collect(),
        });
        map
    }

    /// One lane's record stamp: unchanged means the record is unchanged.
    pub fn stamp(&self, lane: &str) -> Option<u64> {
        self.lanes.stamp(lane)
    }

    /// The parent lane id of one lane; `None` for roots and unknown ids.
    pub fn owner(&self, lane: &str) -> Option<&str> { self.lanes.get(lane)?.parent.as_deref() }
    /// Proven running owner of reviewed head `tip` (`review_owner_parent`, `adda4a680b9`): case-insensitive `head` seeds; settled seeds resolve by successor/`revived_from`, else parent.
    pub fn review_owner(&self, tip: &str) -> Option<String> { if tip.is_empty() { return None; } let successors = self.successors(); let row = |id: &str| self.lanes.get(id); let resolve = |seed: &Lane| -> Vec<String> { if seed.state == LaneState::Running { return vec![seed.id.clone()]; } let mut chain = vec![seed.id.as_str()]; let mut owners: Vec<String> = Vec::new(); while let Some(next) = successors.get(match chain.last().copied() { Some(id) => id, None => "" }).filter(|n| !chain.contains(&n.as_str())) && let Some(r) = row(next) { chain.push(next.as_str()); if r.state == LaneState::Running { owners.push(r.id.clone()); break; } } for r in self.lanes.ids().filter_map(|id| self.lanes.get(id)).filter(|r| r.state == LaneState::Running) { if owners.contains(&r.id) { continue; } let (mut seen, mut link) = (BTreeSet::<&str>::new(), r.revived_from.as_deref()); while let Some(from) = link.filter(|f| row(f).is_some() && seen.insert(f)) { if chain.contains(&from) { owners.push(r.id.clone()); break; } link = row(from).and_then(|p| p.revived_from.as_deref()); } } if !owners.is_empty() { return owners; } let mut seen = BTreeSet::from([match chain.last().copied() { Some(id) => id, None => "" }]); let mut link = chain.last().and_then(|id| row(id)).and_then(|r| r.parent.as_deref()); while let Some(p) = link.filter(|p| row(p).is_some() && seen.insert(p)) { if row(p).is_some_and(|r| r.state == LaneState::Running) { return vec![p.to_owned()]; } link = row(p).and_then(|r| r.parent.as_deref()); } Vec::new() }; let mut owners: BTreeSet<String> = BTreeSet::new(); for r in self.lanes.ids().filter_map(|id| self.lanes.get(id)) { if r.head.as_deref().is_some_and(|h| h.eq_ignore_ascii_case(tip)) { owners.extend(resolve(r)); } } (owners.len() == 1).then(|| owners.into_iter().next().map_or_else(String::new, |owner| owner)) }

    fn persist(&mut self, lane: &str) {
        let Some(entry) = self.lanes.get(lane) else {
            return;
        };
        // A row with no stamp ages by its transcript, which only the full pass reads.
        if entry.state != LaneState::Running {
            self.expiry_floor = self.expiry_floor.min(entry.settled_at.unwrap_or(0));
        }
        append_row_logged(&self.store, &self.shared, entry);
        if self.fold_due() {
            self.fold_store(None);
        }
    }

    /// The directory that holds `lanes.tsv` and the archive.
    pub fn store_dir(&self) -> &Path {
        &self.store
    }

    /// Adds the ids of the roster's admission order, and of the archive rows still queued for disk, to `named`.
    pub fn add_order_ids(&self, named: &mut BTreeSet<String>) {
        // Rows queued for the archive file are in memory before they reach the file.
        named.extend(self.archive.ids().map(str::to_owned));
        named.extend(self.order.iter().cloned());
    }

    /// Every lane id `lanes.tsv` and the archive file in `store` name, including one named by a row
    /// this build cannot decode. `None` when either cannot be read, so a caller that deletes by
    /// absence stops. It takes no `Orch`, so it can run off the loop.
    pub fn named_on_disk(store: &Path) -> Option<BTreeSet<String>> {
        let path = store.join(LANES_FILE);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
            Err(err) => {
                eprintln!("frank-daemon: cannot read {}: {err}", path.display());
                return None;
            }
        };
        let mut named: BTreeSet<String> = text
            .lines()
            .filter_map(|line| line.split('\t').next())
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect();
        // A settled lane past `lanes.keepSettled` leaves the roster for the archive: its dir is still named.
        let archive = store.join(frank_types::LANES_ARCHIVE_FILE);
        match fs::read_to_string(&archive) {
            Ok(text) => named.extend(
                text.lines()
                    .filter_map(|line| line.split('\t').next())
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned),
            ),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                eprintln!("frank-daemon: cannot read {}: {err}", archive.display());
                return None;
            }
        }
        Some(named)
    }

    /// Whether a running daemon should fold `lanes.tsv` now: past `lanes.compactAboveBytes`, and past
    /// twice the size the last fold left, so a roster bigger than the threshold is not rewritten on
    /// every change.
    fn fold_due(&self) -> bool {
        let state = lock(&self.shared);
        self.compact_above > 0
            && !state.fold_queued
            && state.landed > self.compact_above.max(state.folded.saturating_mul(2))
    }

    /// Fold `lanes.tsv` to one row per roster lane with the start's own fold, which also keeps every
    /// row this build cannot decode. A lane the cap dropped from the roster is not in the roster, so
    /// the fold drops its rows. `waited` is [`queue_fold`]'s.
    fn fold_store(&mut self, waited: Option<&str>) {
        let path = self.store.join(LANES_FILE);
        let mut order: Vec<String> = self.order.iter().filter(|id| self.lanes.get(id.as_str()).is_some()).cloned().collect();
        let listed: HashSet<&str> = order.iter().map(String::as_str).collect();
        let unlisted: Vec<String> = self.lanes.ids().filter(|id| !listed.contains(id.as_str())).cloned().collect();
        order.extend(unlisted);
        let roster: Vec<(String, Arc<Lane>)> = order
            .into_iter()
            .filter_map(|id| self.lanes.shared(&id).map(|lane| (id, lane)))
            .collect();
        queue_fold(path, &self.shared, roster, waited);
    }

    /// Drop the settled lanes whose row has outlived `lanes.keepResultDays` from the roster, then retire
    /// the ones [`Orch::retirable`] names. `settling` is the lane whose settle is running: its row is
    /// read right after it ends, so that call never drops or retires it.
    fn prune_settled(&mut self, settling: &str) {
        let now = SystemTime::now();
        let doomed = if self.may_have_expired(now) {
            let keep_secs = self.casualty_keep_secs;
            expired_results(
                &self.order,
                |id| self.lanes.get(id),
                self.keep_result_secs,
                now,
                Some(settling),
                |lane| casualty_held(lane, now, keep_secs) || self.holds.contains(&lane.id),
            )
        } else {
            BTreeSet::new()
        };
        // An expired row is archived before it leaves the roster: an older archived copy of the lane must
        // not answer for it after lanes.tsv folds. An empty append still retries the stranded rows.
        let rows: Vec<&Lane> = doomed.iter().filter_map(|id| self.lanes.get(id)).collect();
        self.archive.append_logged(&rows);
        self.state_version += 1;
        rows.iter().for_each(|lane| append_row_logged(&self.store, &self.shared, lane));
        let had_doomed = !doomed.is_empty();
        if had_doomed {
            for id in &doomed {
                self.remove_row(id);
            }
            self.order.retain(|id| !doomed.contains(id));
            *self.successor_cache.get_mut() = None;
            self.retired.extend(doomed);
        }
        // The pass ran and may have removed the oldest row, or kept a pinned one that stays expired.
        if self.may_have_expired(now) {
            self.expiry_floor = self
                .lanes
                .as_map()
                .values()
                .filter(|lane| lane.state != LaneState::Running)
                .filter_map(|lane| settled_since(lane.as_ref()))
                .map(|since| since.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs())
                .min()
                .unwrap_or(u64::MAX);
        }
        self.retire_settled(Some(settling));
        if had_doomed { self.prune_starts(Some(settling)); }
    }

    /// Whether a row as old as `expiry_floor` is no longer fresh, as [`result_fresh`] reads it.
    fn may_have_expired(&self, now: SystemTime) -> bool {
        let age = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .saturating_sub(Duration::from_secs(self.expiry_floor));
        self.expiry_floor != u64::MAX
            && (self.keep_result_secs == 0 || age > Duration::from_secs(self.keep_result_secs))
    }

    /// The settled lanes the roster retires now, in admission order. A lane is hot, and stays in the
    /// roster, when it is running or pinned, or when the lane that continues it is hot (a revive or a
    /// shared transcript, [`successor_map`]). The pins are: the lane settling now; a held restart
    /// casualty; a settled lane whose row error is a provider credit outage (the only record of that
    /// pause once a restart clears the in-memory one); a child whose parent is running or held; every
    /// ancestor of a running or held lane; every lane in the `revived_from` chain of a running lane;
    /// and the newest `lanes.keepSettled` settled rows. `keep_settled` 0 retires nothing.
    fn retirable(&self, settling: Option<&str>, now: SystemTime) -> Vec<String> {
        if self.keep_settled == 0 {
            return Vec::new();
        }
        // The newest `keep_settled` settled rows are pinned, so with no more than that nothing can retire.
        // Stops at the first row past the count, and builds no pin set or map below it.
        let over_cap = self
            .lanes
            .as_map()
            .values()
            .filter(|lane| lane.state != LaneState::Running)
            .nth(self.keep_settled)
            .is_some();
        if !over_cap {
            return Vec::new();
        }
        let get = |id: &str| self.lanes.get(id);
        let held = |lane: &Lane| {
            casualty_held(lane, now, self.casualty_keep_secs.max(self.worktree_keep_secs))
                || self.holds.contains(&lane.id)
        };
        let mut hot = running_pins(&self.order, get, held);
        for id in &self.order {
            let Some(lane) = get(id) else {
                continue;
            };
            let parent = lane.parent.as_deref().and_then(get);
            if parent.is_some_and(|parent| parent.state == LaneState::Running || held(parent)) {
                hot.insert(id);
            }
            if held(lane) {
                hot.insert(id);
            }
            if lane.error.as_deref().is_some_and(is_credit_outage)
                && self.credit_down.iter().any(|provider| lane.error.as_deref().is_some_and(|error| error.contains(provider.as_str())))
            {
                hot.insert(id);
            }
            // A placed lane whose machine went silent is still followed for a late result, so its row
            // has to outlive `lanes.keepSettled`'s count. Only a lane the machine actually holds
            // has a result to wait for. The pin ends when the late result is recorded or the machine
            // answers without the lane (`gone`), and `lanes.keepResultDays` bounds it as it bounds any
            // settled row. `ended` is not the release: it is written before the result is collected.
            if let Some(remote) = lane.remote.as_ref()
                && remote.row.lane.is_some()
                && !remote.gone
                && remote.row.late.is_none()
                && remote.row.link.is_lost()
                && result_fresh(lane, now, self.keep_result_secs)
            {
                hot.insert(id);
            }
        }
        if let Some(settling) = settling {
            hot.insert(settling);
        }
        let mut newest_settled = 0usize;
        for id in self.order.iter().rev() {
            let Some(lane) = get(id) else {
                continue;
            };
            if lane.state == LaneState::Running {
                continue;
            }
            if newest_settled < self.keep_settled {
                hot.insert(id);
            }
            newest_settled += 1;
        }
        // A successor only adds pins, so when every settled row is pinned already the map changes nothing.
        if !self.order.iter().any(|id| {
            get(id).is_some_and(|lane| lane.state != LaneState::Running && !hot.contains(id.as_str()))
        }) {
            return Vec::new();
        }
        let roster: Vec<&Lane> = self.order.iter().filter_map(|id| self.lanes.get(id)).collect();
        let successors = successor_map(&roster);
        let mut retired = Vec::new();
        for id in self.order.iter().rev() {
            let Some(lane) = get(id) else {
                continue;
            };
            if successors
                .get(id.as_str())
                .is_some_and(|next| hot.contains(next.as_str()))
            {
                hot.insert(id);
            }
            if lane.state != LaneState::Running && !hot.contains(id.as_str()) {
                retired.push(id.clone());
            }
        }
        retired.reverse();
        retired
    }

    /// Record whether a provider is out of credit, from the outage state. A provider that answers again
    /// (`down` false) ends the pin its credit-outage rows held, and the roster is pruned at once.
    pub fn set_credit_down(&mut self, provider: &str, down: bool) {
        if down {
            self.credit_down.insert(provider.to_owned());
        } else if self.credit_down.remove(provider) {
            self.retire_settled(None);
        }
    }

    /// First phase of moving one settled lane out of the roster into the archive, as pruning does,
    /// whatever pins it. A running lane is refused. Queues the archive write and returns the row as
    /// encoded, for [`Orch::finish_forget`], and the write's future. The roster is not changed yet.
    /// `frank lane show` still answers for the lane from the archive.
    pub fn forget(&mut self, lane: &str) -> Result<(String, Written), String> {
        let row = self
            .lanes
            .get(lane)
            .ok_or_else(|| format!("lane {lane} is not in the roster"))?;
        if row.state == LaneState::Running {
            return Err(format!("lane {lane} is running; cancel it before it can be forgotten"));
        }
        let snapshot = row.encode();
        let archived = self.archive.append(&[row]);
        self.state_version += 1;
        let written: Written = Box::pin(async move { written_result(archived.await) });
        Ok((snapshot, written))
    }

    /// Second phase of [`Orch::forget`], once its archive write has landed: removes the lane from the
    /// roster if its row is still the `snapshot` and not running. A row already gone is done.
    pub fn finish_forget(&mut self, lane: &str, snapshot: &str) -> Result<(), String> {
        let Some(row) = self.lanes.get(lane) else {
            return Ok(());
        };
        if row.state == LaneState::Running || row.encode() != snapshot {
            return Err(format!("lane {lane} changed while being forgotten"));
        }
        self.remove_row(lane);
        self.order.retain(|id| id != lane);
        *self.successor_cache.get_mut() = None;
        self.retired.push(lane.to_owned());
        self.fold_store(Some(lane));
        self.fold_archive_if_due();
        Ok(())
    }

    /// Move the settled lanes [`Orch::retirable`] names out of the roster. Each row is queued for the
    /// archive and appended to `lanes.tsv` before it leaves `Orch.lanes` and `Orch.order`. It stays in
    /// `lanes.tsv` until the next due fold ([`Orch::fold_due`]); a restart before then loads the row as
    /// archived and retires it again.
    fn retire_settled(&mut self, settling: Option<&str>) {
        let retired = self.retirable(settling, SystemTime::now());
        if retired.is_empty() {
            return;
        }
        let rows: Vec<&Lane> = retired.iter().filter_map(|id| self.lanes.get(id)).collect();
        self.archive.append_logged(&rows);
        self.state_version += 1;
        rows.iter().for_each(|lane| append_row_logged(&self.store, &self.shared, lane));
        for id in &retired {
            self.remove_row(id);
        }
        self.order.retain(|id| self.lanes.get(id).is_some());
        *self.successor_cache.get_mut() = None;
        self.retired.extend(retired);
        if self.fold_due() {
            self.fold_store(None);
        }
        self.fold_archive_if_due();
    }

    /// Fold `lanes-archive.tsv` once it is past `lanes.compactAboveBytes` and past twice the size the last fold left, as `lanes.tsv` is ([`Orch::fold_due`]). A fold is also the moment a lane can leave the archive for good, so `starts.tsv` is pruned then too.
    fn fold_archive_if_due(&mut self) {
        if !self.archive.fold_due(self.compact_above) {
            return;
        }
        self.archive.fold(self.keep_result_secs, SystemTime::now());
        self.state_version += 1;
        self.rebuild_spend();
        self.prune_starts(None);
    }

    /// The ids the roster retired since the last call, so the runtime can drop its per-lane state.
    pub fn take_retired(&mut self) -> Vec<String> {
        std::mem::take(&mut self.retired)
    }

    /// [`Orch::successor_of`] over the roster and the archive: a successor that retired still counts,
    /// so a revive of its predecessor is refused.
    pub fn successor_anywhere(&self, lane: &str) -> Option<String> {
        if let Some(next) = self.successor_of(lane) {
            return Some(next);
        }
        successor_in(self.known_rows(), lane)
    }
}

/// The number a lane id counts from, for admission order. `None` for an id this daemon did not mint.
pub(crate) fn lane_seq(id: &str) -> Option<u64> {
    id.strip_prefix("lane-")?.parse().ok()
}

/// The settled lanes whose row has outlived `keep_secs` and that the roster drops, in admission order.
/// `keep_secs` 0 makes every settled row outlived. The exemptions: a lane
/// another lane names as its parent, `settling`, a child whose parent is running or held, and a held
/// restart casualty with no successor.
fn expired_results<'a>(
    order: &[String],
    get: impl Fn(&str) -> Option<&'a Lane>,
    keep_secs: u64,
    now: SystemTime,
    settling: Option<&str>,
    held: impl Fn(&Lane) -> bool,
) -> BTreeSet<String> {
    let successors = OnceCell::new();
    let pins = running_pins(order, &get, &held);
    order
        .iter()
        .filter(|id| {
            let Some(lane) = get(id) else {
                return false;
            };
            let parent_kept = lane
                .parent
                .as_deref()
                .and_then(&get)
                .is_some_and(|parent| parent.state == LaneState::Running || held(parent));
            lane.state != LaneState::Running
                && !(held(lane)
                    && successors
                        .get_or_init(|| {
                            let roster: Vec<&Lane> =
                                order.iter().filter_map(|id| get(id)).collect();
                            successor_map(&roster)
                        })
                        .get(&lane.id)
                        .is_none())
                && !result_fresh(lane, now, keep_secs)
                && !pins.contains(id.as_str())
                && Some(id.as_str()) != settling
                && !parent_kept
        })
        .cloned()
        .collect()
}

/// The lanes a running or held lane needs in the roster: every ancestor of one (`child_budget`
/// clamps by each ancestor), and, for a running lane, every lane in its `revived_from` chain.
fn running_pins<'a>(
    order: &[String],
    get: impl Fn(&str) -> Option<&'a Lane>,
    held: impl Fn(&Lane) -> bool,
) -> BTreeSet<&'a str> {
    let mut pins = BTreeSet::new();
    for id in order {
        let Some(lane) = get(id) else {
            continue;
        };
        if lane.state == LaneState::Running || held(lane) {
            let mut cursor = lane.parent.as_deref();
            while let Some(ancestor) = cursor {
                pins.insert(ancestor);
                cursor = get(ancestor).and_then(|row| row.parent.as_deref());
            }
        }
        if lane.state == LaneState::Running {
            let mut cursor = lane.revived_from.as_deref();
            while let Some(from) = cursor {
                pins.insert(from);
                cursor = get(from).and_then(|row| row.revived_from.as_deref());
            }
        }
    }
    pins
}

/// Whether a settled lane's row is still fresh: `keep_secs` is not 0, and the lane settled within it.
/// A row with neither a settle stamp nor a transcript cannot be aged, so it stays fresh.
fn result_fresh(lane: &Lane, now: SystemTime, keep_secs: u64) -> bool {
    keep_secs != 0 && settled_age(lane, now).is_none_or(|age| age <= Duration::from_secs(keep_secs))
}

/// When a settled lane's age counts from: `settled_at`, else its transcript's last write. `None` when
/// neither is known.
fn settled_since(lane: &Lane) -> Option<SystemTime> {
    match lane.settled_at {
        Some(secs) => Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)),
        None => transcript_mtime(lane),
    }
}

/// How long a settled lane has been settled, from [`settled_since`]. A time after `now` is age 0.
fn settled_age(lane: &Lane, now: SystemTime) -> Option<Duration> {
    Some(now.duration_since(settled_since(lane)?).unwrap_or(Duration::ZERO))
}

/// The last write to a lane's transcript, plain or compressed (the sweep keeps the time), when the
/// file can be read.
pub(crate) fn transcript_mtime(lane: &Lane) -> Option<SystemTime> {
    lane.transcript
        .as_deref()
        .and_then(frank_session::session::store_caps::resolve_transcript)
        .and_then(|path| fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok())
}

/// Lazy merge of sorted roster rows and the archive's decoded rows in map order. Forward and backward
/// walks materialize one archived row at a time from its compact fields, skipping ids in the roster. At
/// the same lane number the roster row comes first forward, so it comes last backward.
struct KnownRows<'a, A: DoubleEndedIterator<Item = (&'a str, &'a ArchivedRow)>> {
    lanes: &'a Registry,
    roster: std::vec::IntoIter<&'a Lane>,
    archived: A,
    arch_front: Option<Lane>,
    arch_back: Option<Lane>,
}

impl<'a, A: DoubleEndedIterator<Item = (&'a str, &'a ArchivedRow)>> KnownRows<'a, A> {
    fn arch_front(&mut self) -> Option<&Lane> {
        if self.arch_front.is_none() {
            while let Some((id, row)) = self.archived.next() {
                if self.lanes.get(id).is_none() {
                    self.arch_front = Some(row.to_lane(id));
                    break;
                }
            }
            if self.arch_front.is_none() {
                self.arch_front = self.arch_back.take();
            }
        }
        self.arch_front.as_ref()
    }

    fn arch_back(&mut self) -> Option<&Lane> {
        if self.arch_back.is_none() {
            while let Some((id, row)) = self.archived.next_back() {
                if self.lanes.get(id).is_none() {
                    self.arch_back = Some(row.to_lane(id));
                    break;
                }
            }
            if self.arch_back.is_none() {
                self.arch_back = self.arch_front.take();
            }
        }
        self.arch_back.as_ref()
    }
}

impl<'a, A: DoubleEndedIterator<Item = (&'a str, &'a ArchivedRow)>> Iterator for KnownRows<'a, A> {
    type Item = Cow<'a, Lane>;

    fn next(&mut self) -> Option<Self::Item> {
        let r_seq = self.roster.as_slice().first().map(|lane| lane_seq(&lane.id));
        let a_seq = self.arch_front().map(|lane| lane_seq(&lane.id));
        let take_archived = match (r_seq, a_seq) {
            (Some(r), Some(a)) => a < r,
            (None, Some(_)) => true,
            _ => false,
        };
        if take_archived {
            return self.arch_front.take().map(Cow::Owned);
        }
        self.roster.next().map(Cow::Borrowed)
    }
}

impl<'a, A: DoubleEndedIterator<Item = (&'a str, &'a ArchivedRow)>> DoubleEndedIterator for KnownRows<'a, A> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let r_seq = self.roster.as_slice().last().map(|lane| lane_seq(&lane.id));
        let a_seq = self.arch_back().map(|lane| lane_seq(&lane.id));
        let take_archived = match (r_seq, a_seq) {
            (Some(r), Some(a)) => a >= r,
            (None, Some(_)) => true,
            _ => false,
        };
        if take_archived {
            return self.arch_back.take().map(Cow::Owned);
        }
        self.roster.next_back().map(Cow::Borrowed)
    }
}

/// Every lane's successor as [`successor_in`] finds it, in one backward pass over `rows`, which are in
/// admission order. Each map holds the earliest later row with its key, so a row is answered by one lookup in each map. The
/// rows it indexes are the ones [`successor_in`] scans: a `Running` row or one with a transcript,
/// and a shared-transcript match never comes from a mirror.
fn successor_map<L: Deref<Target = Lane>>(rows: &[L]) -> BTreeMap<String, String> {
    let mut revived: HashMap<&str, &str> = HashMap::with_capacity(rows.len());
    let mut shared: HashMap<&Path, &str> = HashMap::with_capacity(rows.len());
    let mut successors = BTreeMap::new();
    for row in rows.iter().rev() {
        let row: &Lane = row;
        let next = revived.get(row.id.as_str()).copied().or_else(|| {
            row.transcript
                .as_deref()
                .and_then(|transcript| shared.get(transcript).copied())
        });
        if let Some(next) = next {
            successors.insert(row.id.clone(), next.to_owned());
        }
        if row.state == LaneState::Running || row.transcript.is_some() {
            if let Some(from) = row.revived_from.as_deref() {
                revived.insert(from, row.id.as_str());
            }
            if let (None, Some(transcript)) = (&row.remote, row.transcript.as_deref()) {
                shared.insert(transcript, row.id.as_str());
            }
        }
    }
    successors
}

/// The id of the row that continues `lane`, if a later row does: one whose `revived_from` names it,
/// or else one that shares its transcript. A mirror of another machine's lane never continues one.
/// Takes the rows in admission order. A one-row search for the archive fallback of
/// [`Orch::successor_anywhere`], which builds no map over the archived rows; a roster-only lookup
/// reads [`Orch::successors`].
fn successor_in<L: Deref<Target = Lane>>(
    rows: impl Iterator<Item = L>,
    lane: &str,
) -> Option<String> {
    let mut rows = rows.skip_while(|row| row.id != lane);
    let own = rows.next()?;
    let transcript = own.transcript.clone();
    let mut shared: Option<String> = None;
    for row in rows {
        if row.state != LaneState::Running && row.transcript.is_none() {
            continue;
        }
        if row.revived_from.as_deref() == Some(lane) {
            return Some(row.id.clone());
        }
        if shared.is_none()
            && row.remote.is_none()
            && transcript.is_some()
            && row.transcript == transcript
        {
            shared = Some(row.id.clone());
        }
    }
    shared
}

/// Whether a restart casualty is still held: it was settled by a daemon restart, and the window of
/// `keep_secs` counts from the restart that marked it (`casualty_at`). A row written before that stamp
/// has none, and counts from its transcript's last write instead. No transcript, or no readable mtime,
/// is not held, and a time after `now` counts as age 0. A mirror of a lane another machine ran is never
/// held, and a `keep_secs` of 0 holds none.
fn casualty_held(lane: &Lane, now: SystemTime, keep_secs: u64) -> bool {
    if keep_secs == 0 || lane.remote.is_some() || !(lane.stopped_by_restart() || not_resumed(lane))
    {
        return false;
    }
    let Some(mtime) = transcript_mtime(lane) else {
        return false;
    };
    let since = lane.casualty_at.map_or(mtime, |secs| {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    });
    now.duration_since(since).unwrap_or(Duration::ZERO) <= Duration::from_secs(keep_secs)
}

/// A lane a restart could not resume (`give_up` settles it with [`frank_rpc::protocol::NOT_RESUMED`])
/// is held like one the restart stopped, so its settled children stay in the roster with it.
fn not_resumed(lane: &Lane) -> bool {
    lane.state == LaneState::Failed
        && lane
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with(frank_rpc::protocol::NOT_RESUMED))
}
