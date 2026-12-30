//! The subagents one session owns: the registry of its children, the hub and board they answer
//! on, the gate and spawn policy they inherit, their ledger, and the journal their calls go to.

use frank_settings::lanes::LanesSettings;
use frank_settings::task::TaskSettings;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use frank_ai::accounts::Route;
use frank_types::ThinkingLevel;

use frank_extensions::extension::Registry;
use frank_extensions::hooks::Callers;
use crate::msg::{self, Hub};
use crate::spawn_host::SpawnHost;
use frank_session::session::SessionManager;
use frank_lanes::children::{ApprovalTarget, ChildId, ChildRegistry, ChildResult, LaneSpawner, Selection};
use frank_theme::chat_theme::TaskLook;

use super::agents;
use super::names::check_spawn;
use super::params::{TaskItem, agent_of};
use super::spawn_text::reviews_or_verifies;
use super::child::protocol_word;
use super::workers::WorkersLine;

/// The child ids one session's Call entries named when `attach_journal` last read them.
#[derive(Default)]
struct ScannedCalls {
    /// The session's entry count at the last scan.
    scanned: usize,
    /// The id of the entry at that position.
    last: String,
    ids: HashSet<String>,
}

/// Keyed by session id.
static SCANNED_CALLS: LazyLock<Mutex<HashMap<String, ScannedCalls>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Subagent state, built once per session by the runtime.
pub struct Subagents {
    /// The run setup this session's children and their settling read, asked for on each use.
    pub source: Arc<dyn crate::spawn_host::SpawnSource>,
    /// The chat's route, read for the context window a result is sized against. A child's model
    /// comes from its seat, never from this route.
    pub route: Rc<RefCell<Route>>,
    pub parent_thinking: ThinkingLevel,
    pub max_depth: u16,
    pub look: TaskLook,
    /// Where each child's calls are journaled: the parent's session. Only a build with no journal
    /// at all, such as `frank config show`, leaves it unset. `--no-session` journals to memory.
    pub journal: RefCell<Option<Rc<RefCell<SessionManager>>>>,
    /// The chat's calling table, which holds this chat's own agent. A child runs as a daemon lane
    /// with a table of its own, so nothing here records a child's tool calls.
    pub callers: Rc<Callers>,
    /// The registry and the root session id the chat's extensions run under. Unset where none run.
    pub extensions: RefCell<Option<(Rc<Registry>, String)>>,
    /// Every child this session has allocated, by id.
    pub children: Arc<ChildRegistry>,
    /// The spawn each child was asked to start with, so one that never ran can be started again.
    pub(super) asked: RefCell<BTreeMap<String, frank_lanes::children::LaneSpawn>>,
    /// The chat's tool gate and read scope, which every child inherits so a `--allow` or a
    /// `--read-root` covers the whole run. Unset where no gate was built.
    pub(super) gate: RefCell<
        Option<(
            Arc<frank_tool_api::dispatch::ToolFilter>,
            Arc<frank_tool_api::api::ReadScope>,
        )>,
    >,
    /// Spawn policy of the lane seat, absent for an unrestricted root or seat.
    pub(super) spawn_policy: RefCell<Option<frank_loader::Spawns>>,
    /// The name of the lane seat that holds `spawn_policy`, `root` for an unrestricted agent.
    pub(super) spawner_seat: RefCell<String>,
    /// The level this agent delegates at: `orchestrate` for the root, else the seat's level (its
    /// `delegation` frontmatter, else `prompt.delegation`) capped at its parent's. Every `task`
    /// call and the tool's roster check against it.
    pub(super) delegation: RefCell<frank_types::Delegation>,
    /// The child whose agent is being built. Tools built meanwhile name it as their owner.
    pub(super) spawning: RefCell<Option<ChildId>>,
    /// The lane's hub and the agent id its inbox is keyed by, set by a daemon lane with `set_mount`.
    /// Unset for the root, whose children join the process-wide hub and whose `task` wait does not
    /// watch its inbox: the root reads mail between tool calls as pointers.
    pub(super) mount: RefCell<Option<msg::Mount>>,
    /// The brief a daemon lane was started with, set by `set_brief`. Its `Workers:` line narrows
    /// the seats this agent may spawn. Unset for the root, whose brief is the user's own prose.
    pub(super) brief: RefCell<Option<String>>,
    /// The daemon's lane runner the children run on, in a cell a rebuild shares. Unset where no
    /// daemon is mounted.
    pub(super) lane_spawner: Rc<RefCell<Option<Rc<dyn LaneSpawner>>>>,
    /// The board this session's children answer on, so a child claims and completes on the board
    /// its parent added the task to. Unset in a build with no session behind it.
    pub(super) board: RefCell<Option<frank_lanes::board::Mount>>,
    /// The built-in tool names the spawning run was offered. A child keeps only these. Unset
    /// when the run named no tool flag, so a child keeps its own list.
    ceiling: RefCell<Option<Vec<frank_types::ToolName>>>,
    /// True only for the root chat's `Subagents`: it lands the `task` children it spawns. A lane's
    /// own task children are never landed by it.
    pub(super) lands_children: bool,
    /// Consecutive one-item `task` launches this chat made with no multi-item call between them.
    /// Only a capped chat (`capped_seat`) counts them.
    pub(super) serial_launches: Cell<usize>,
    /// Refusal text of `task` spawn calls this session made that started nothing, in call order.
    /// A following `task wait` in the same step reads it so it can say why the child does not exist.
    pub(super) spawn_refusals: RefCell<Vec<(Vec<String>, String)>>,
    /// True when the lane seat this chat runs under sets `maxToolCalls`. The serial launch gate counts
    /// only such a chat: the cap is the budget its serial launches would burn. The root chat
    /// and a seat with no cap are never counted.
    pub(super) capped_seat: Cell<bool>,
    /// The approval mode this agent runs under, the one its `task` children are spawned with, so a
    /// child is never looser than its parent. Unset until the runtime sets it with `set_approval_mode`.
    pub(super) approval_mode: Cell<Option<frank_types::ApprovalMode>>,
    /// The owning chat's approval journal, which every child this agent spawns writes its held calls to.
    /// Unset where no chat asks, so a child's tickets stay in its own folder.
    approval_target: RefCell<Option<ApprovalTarget>>,
}

impl Subagents {
    /// The root chat's `Subagents` for a caller that only reads what the root is offered.
    pub fn new(
        source: Arc<dyn crate::spawn_host::SpawnSource>,
        route: Rc<RefCell<Route>>,
        parent_thinking: ThinkingLevel,
        look: TaskLook,
    ) -> Rc<Subagents> {
        let children = Arc::new(ChildRegistry::new());
        Self::with_callers(
            source,
            route,
            parent_thinking,
            look,
            Rc::default(),
            children,
            Rc::default(),
            true,
        )
    }

    /// `new` with the calling table, child registry and lane slot the chat already owns, so a
    /// rebuild keeps its records.
    #[allow(clippy::too_many_arguments)]
    pub fn with_callers(
        source: Arc<dyn crate::spawn_host::SpawnSource>,
        route: Rc<RefCell<Route>>,
        parent_thinking: ThinkingLevel,
        look: TaskLook,
        callers: Rc<Callers>,
        children: Arc<ChildRegistry>,
        lane_spawner: Rc<RefCell<Option<Rc<dyn LaneSpawner>>>>,
        lands_children: bool,
    ) -> Rc<Subagents> {
        let host = source.current();
        let settings = host.settings();
        let max_depth = settings.get::<TaskSettings>().max_recursion_depth;
        Rc::new(Subagents {
            mount: RefCell::new(None),
            brief: RefCell::new(None),
            source,
            route,
            parent_thinking,
            max_depth,
            look,
            journal: RefCell::new(None),
            callers,
            extensions: RefCell::new(None),
            children,
            asked: RefCell::default(),
            gate: RefCell::new(None),
            spawn_policy: RefCell::new(None),
            spawner_seat: RefCell::new("root".to_owned()),
            delegation: RefCell::new(frank_types::Delegation::Orchestrate),
            spawning: RefCell::new(None),
            lane_spawner,
            board: RefCell::new(None),
            ceiling: RefCell::new(None),
            lands_children,
            serial_launches: Cell::new(0),
            spawn_refusals: RefCell::new(Vec::new()),
            capped_seat: Cell::new(false),
            approval_mode: Cell::new(None),
            approval_target: RefCell::new(None),
        })
    }

    /// Records the lane seat's name, its spawn policy and whether it sets a tool-call cap.
    pub fn set_spawn_policy(&self, seat: Option<&frank_loader::Seat>) {
        *self.spawn_policy.borrow_mut() = seat.and_then(|seat| seat.spawns.clone());
        *self.spawner_seat.borrow_mut() = seat.map_or("root", |seat| seat.name.as_str()).to_owned();
        self.capped_seat
            .set(seat.is_some_and(|seat| seat.max_tool_calls.is_some()));
    }

    /// Whether this session's caller is a unit seat rather than the root chat.
    pub(super) fn unit_caller(&self) -> bool {
        self.spawner_seat.borrow().as_str() != "root"
    }

    /// Records the level this agent delegates at.
    pub fn set_delegation(&self, level: frank_types::Delegation) {
        *self.delegation.borrow_mut() = level;
    }

    /// The level this agent delegates at.
    pub fn delegation(&self) -> frank_types::Delegation {
        *self.delegation.borrow()
    }

    /// Records the approval mode this agent runs under (`--approval-mode` or `tools.approvalMode`).
    pub fn set_approval_mode(&self, mode: frank_types::ApprovalMode) {
        self.approval_mode.set(Some(mode));
    }

    /// The approval mode a child this agent spawns runs under: the mode set by `set_approval_mode`.
    pub fn approval_mode(&self) -> Option<frank_types::ApprovalMode> {
        self.approval_mode.get()
    }

    /// Records the owning chat's approval journal the children this agent spawns write their held calls to.
    pub fn set_approval_target(&self, target: Option<ApprovalTarget>) {
        *self.approval_target.borrow_mut() = target;
    }

    /// The owning chat's approval journal a child this agent spawns writes its held calls to.
    pub fn approval_target(&self) -> Option<ApprovalTarget> {
        self.approval_target.borrow().clone()
    }

    /// Whether a child this agent spawns hands off at the gate: the root chat lands its own
    /// children, so they stay Final; a lane's child follows the lane's delegation level.
    pub(super) fn child_gate_handoff(&self) -> bool {
        !self.lands_children && self.delegation().gates_children()
    }

    /// The seats this agent may spawn, sorted by name (as `Seats` holds them): the ones
    /// `check_spawn` accepts and the lane's `Workers:` line does not forbid. The `task` tool's roster
    /// and the refusal's "Available agents" list both apply this filter, but to different seat
    /// snapshots: the roster the turn-start seats, the refusal a fresh disk read. They differ only
    /// when a seat file changes mid-turn.
    pub fn spawnable_seats<'a>(
        &self,
        seats: &'a frank_loader::Seats,
        reader_roles: &[String],
        review_seat: &str,
        enabled: &[String],
        factory: bool,
    ) -> Vec<&'a frank_loader::Seat> {
        let policy = self.spawn_policy.borrow().clone();
        let spawner = self.spawner_seat.borrow().clone();
        let level = self.delegation();
        let workers = self.workers_line(seats);
        seats
            .seats
            .iter()
            .filter(|seat| {
                workers
                    .as_ref()
                    .is_none_or(|line| line.refuse(&seat.name).is_ok())
                    && check_spawn(
                        policy.as_ref(),
                        &spawner,
                        level,
                        seat,
                        reader_roles,
                        review_seat,
                        enabled,
                        factory,
                    )
                    .is_ok()
            })
            .collect()
    }

    /// Sets the gate every child of this session inherits.
    pub fn set_gate(
        &self,
        filter: Arc<frank_tool_api::dispatch::ToolFilter>,
        read_scope: Arc<frank_tool_api::api::ReadScope>,
    ) {
        *self.gate.borrow_mut() = Some((filter, read_scope));
    }

    /// Sets the built-in tool names the spawning run was offered, which bound every child's tools.
    pub fn set_ceiling(&self, names: Option<Vec<frank_types::ToolName>>) {
        *self.ceiling.borrow_mut() = names;
    }

    /// The built-in tool names a child may keep, when the spawning run named a tool flag.
    pub fn ceiling(&self) -> Option<Vec<frank_types::ToolName>> {
        self.ceiling.borrow().clone()
    }

    /// The gate this session's children inherit, when one was built.
    pub fn gate(
        &self,
    ) -> Option<(
        Arc<frank_tool_api::dispatch::ToolFilter>,
        Arc<frank_tool_api::api::ReadScope>,
    )> {
        self.gate.borrow().clone()
    }

    /// The hub this session's children join, if one is mounted.
    pub fn hub(&self) -> Option<Arc<Hub>> {
        match self.mount.borrow().as_ref() {
            Some(mount) => Some(Arc::clone(&mount.hub)),
            None => msg::shared(),
        }
    }

    /// The lane's mount, when a daemon lane set one: its hub and the agent id its inbox is keyed by.
    pub fn mount(&self) -> Option<msg::Mount> {
        self.mount.borrow().clone()
    }

    /// Points this lane's session at `mount`, instead of the process-wide hub.
    pub fn set_mount(&self, mount: Option<msg::Mount>) {
        *self.mount.borrow_mut() = mount;
    }

    /// Records the brief this daemon lane was started with, whose `Workers:` line `spawnable_seats`
    /// applies. The brief is known before the tools are built, so the roster can read it.
    pub fn set_brief(&self, brief: &str) {
        *self.brief.borrow_mut() = Some(brief.to_owned());
    }

    /// The brief this daemon lane was started with, as `set_brief` recorded it. `None` for the root.
    pub fn brief_text(&self) -> Option<String> {
        self.brief.borrow().clone()
    }

    /// The `Workers:` line of this lane's brief, over the loaded seats. `None` when no brief is set
    /// or the brief names no line.
    pub fn workers_line(&self, seats: &frank_loader::Seats) -> Option<WorkersLine> {
        let names: Vec<String> = seats.seats.iter().map(|seat| seat.name.clone()).collect();
        WorkersLine::parse(self.brief.borrow().as_deref()?, &names)
    }

    /// The board this session's children answer on, and the parent session id they name.
    pub fn set_board(&self, board: Option<frank_lanes::board::Mount>) {
        *self.board.borrow_mut() = board;
    }

    /// The child whose agent is being built, the owner its tools name. `None` outside a child build,
    /// which is the root's turn and every build that starts no child.
    pub fn spawning_agent(&self) -> Option<ChildId> {
        self.spawning.borrow().clone()
    }

    /// The daemon's lane runner every child runs on. `None` where no daemon is mounted.
    pub fn lane_spawner(&self) -> Option<Rc<dyn LaneSpawner>> {
        self.lane_spawner.borrow().clone()
    }

    /// The models a child on `seat` launches on when nothing names one: the route this lane carries for
    /// the seat from the machine that placed it, else what `host`'s own settings resolve.
    pub(super) fn launch_models(&self, host: &dyn SpawnHost, seat: &frank_loader::Seat) -> Vec<String> {
        self.lane_spawner()
            .and_then(|spawner| spawner.role_route(&seat.name))
            .map(|route| route.models)
            .filter(|models| !models.is_empty())
            .unwrap_or_else(|| host.launch_models(seat).models)
    }

    /// The directory the calling session saves its children in: its own session file without the
    /// `.jsonl`. `None` for a run that saves no session, which has no directory to nest under.
    pub fn children_dir(&self) -> Option<PathBuf> {
        self.journal
            .borrow()
            .as_ref()
            .and_then(|session| agents::dir_of(&session.borrow()))
    }

    /// `ChildRegistry::take_selected` for `owner`, recording in the ledger each result it claims so
    /// a rebuilt chat does not deliver it again.
    pub fn claim_selected(
        &self,
        owner: Option<&ChildId>,
        ids: &[String],
    ) -> anyhow::Result<Option<Vec<ChildResult>>> {
        let claimed = self.children.take_selected(owner, ids)?;
        if let (Some(dir), Some(results)) = (self.children_dir(), &claimed) {
            let host = self.source.current();
            agents::note_delivered(&*host, &dir, results.iter().map(|result| result.id.as_str()));
        }
        Ok(claimed)
    }

    /// `ChildRegistry::take_settled_of` for `owner`, recording in the ledger each settled result it
    /// claims, as `claim_selected` does.
    pub fn claim_settled_of(
        &self,
        owner: Option<&ChildId>,
        ids: &[String],
    ) -> anyhow::Result<Selection> {
        let selection = self.children.take_settled_of(owner, ids)?;
        if let (Some(dir), false) = (self.children_dir(), selection.settled.is_empty()) {
            let host = self.source.current();
            agents::note_delivered(
                &*host,
                &dir,
                selection.settled.iter().map(|result| result.id.as_str()),
            );
        }
        Ok(selection)
    }

    /// `ChildRegistry::drain_for` for `owner`, recording the claimed results in the ledger as
    /// `claim_selected` does.
    pub fn claim_settled(&self, owner: Option<&ChildId>) -> Vec<(ChildId, ChildResult)> {
        let claimed = self.children.drain_for(owner);
        if let Some(dir) = self.children_dir() {
            let host = self.source.current();
            agents::note_delivered(&*host, &dir, claimed.iter().map(|(id, _)| id.as_str()));
        }
        claimed
    }

    /// Adds one line to the children ledger beside the session files it describes. A ledger that
    /// will not write is a warning, never a failed child.
    pub(super) fn note(&self, record: frank_archive::child_ledger::Record) {
        let Some(dir) = self.children_dir() else {
            return;
        };
        if let Err(error) = agents::append(&dir, &record) {
            let host = self.source.current();
            host.print_warnings(&[format!("children ledger: {error:#}")]);
        }
    }

    /// Writes a child's end into the children ledger, with the session file it names.
    pub(super) fn note_end(&self, result: &ChildResult) {
        self.note(frank_archive::child_ledger::Record::End {
            id: result.id.as_str().to_owned(),
            seat: result.agent.clone(),
            status: protocol_word(result.status).to_owned(),
            model: result.model.clone(),
            transcript: result.transcript.as_deref().and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            }),
            error: result.error.clone(),
            at: agents::now_ms(),
        });
    }

    /// Journals each child's calls through `session`, the parent's session. A resumed session
    /// does not reuse an id that a journaled call or its children ledger already holds. Only the
    /// calls added since this process last attached the same session are read.
    pub fn attach_journal(&self, session: Rc<RefCell<SessionManager>>) -> anyhow::Result<()> {
        {
            let session = session.borrow();
            let mut scans = SCANNED_CALLS.lock().unwrap_or_else(PoisonError::into_inner);
            let known = scans.entry(session.header().id.clone()).or_default();
            // The position check is enough: slots only append. A rewind (`truncate_to`) removes or
            // shifts the entry at that position, and a reloaded or joined file that moves unflushed
            // entries puts another id there; all calls are then read again. `/fork` has a new
            // session id, and `/tree` only moves the leaf while entries are whole-file order.
            let after = session.seq_id(known.scanned).filter(|id| *id == known.last);
            let lanes = session.call_lanes_after(after)?;
            known.ids.extend(
                lanes
                    .into_iter()
                    .filter_map(|lane| lane.split_once('#').map(|(_, id)| id))
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned),
            );
            known.scanned = session.entry_count();
            known.last = session.seq_id(known.scanned).unwrap_or_default().to_owned();
            // Every known id, not just the added ones: this registry may be a new one.
            self.children.seed(&known.ids);
        }
        // A child that ran on a peer, or was cancelled early, may have journaled no call here.
        if let Some(dir) = agents::dir_of(&session.borrow()) {
            self.children.seed(super::adopt::spent_ids(&dir));
        }
        *self.journal.borrow_mut() = Some(session);
        Ok(())
    }

    /// Counts a one-item `task` call toward `task.serialLaunchLimit` and refuses the call past it,
    /// before any lane starts. A call of two or more items resets the count; a call whose every
    /// item is a reviewer or verifier seat neither counts nor resets. Only a chat whose seat sets
    /// `maxToolCalls` is counted: the cap is the budget its serial launches would burn. The
    /// root chat and an uncapped seat never reach this gate. The streak counts only while a child of
    /// this chat runs: with none running, a one-item call starts it again at 1.
    pub(super) fn count_serial_launch(
        &self,
        tasks: &[TaskItem],
        settings: &frank_settings::Settings,
    ) -> anyhow::Result<()> {
        let review_seat = &settings.get::<LanesSettings>().review_seat;
        if !self.capped_seat.get()
            || tasks
                .iter()
                .all(|item| reviews_or_verifies(&agent_of(item), review_seat))
        {
            return Ok(());
        }
        if tasks.len() >= 2 {
            self.serial_launches.set(0);
        } else if let limit @ 1.. = settings.get::<TaskSettings>().serial_launch_limit {
            let previous = if self.children.running_count() == 0 { 0 } else { self.serial_launches.get() };
            let streak = previous + 1;
            if streak > limit {
                anyhow::bail!(
                    "task: {streak} single-item calls in a row. Start the remaining children in ONE task call: put every child in tasks[] together. No child was started."
                );
            }
            self.serial_launches.set(streak);
        }
        Ok(())
    }
}

/// The child lanes a wait drains: this agent's settled children, under the owner its tools name.
impl frank_tool_api::lane_watcher::LaneWatcher for Subagents {
    fn pending_results(&self) -> usize {
        self.children.pending_for(self.spawning_agent().as_ref())
    }

    fn settled_watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.children.settled_watch()
    }
}
