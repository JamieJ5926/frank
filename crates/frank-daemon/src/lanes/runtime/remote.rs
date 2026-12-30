//! A lane that runs on a peer machine, as this daemon owns it: one row here that mirrors the
//! machine's row, and one task per lane that talks to the machine through the forward the daemon
//! keeps up. The daemon is the single owner, so `frank lane`, the panel and the `task` tool read
//! the same row a local lane has, with `host` naming the machine.
//!
//! The task never reads a transport error as the lane failing. It moves the row's
//! [`RemoteLink`], retries with backoff, and writes the lane off only when the link has been
//! unreachable for `remote.unreachableGrace`. Even then the machine's lane is left running, and
//! the task keeps asking so a late result is reported.
//!
//! A placed spawn the machine has not confirmed by `remote.startTimeoutSecs` is written off the same
//! way: the spawn fails with `unreachable`, and a confirmation that comes later is cancelled.
//!
//! Source: herdr `--machine` (no silent local run, a failed mutation proves nothing, so repeat it
//! under the same key); a reference harness reattach-then-refetch; old Frank `forward.rs` backoff.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use frank_loadbalance::rank::{LaneCandidate, Ranked, rank_lanes};
use frank_settings::panel::PanelSettings;
use frank_settings::tools::ToolsSettings;
use frank_settings::remote::{
    DEFAULT_MACHINE_PRIORITY, LOCAL, Machine, MachinesSettings, RemoteSettings,
};
use frank_settings::repos::ReposSettings;
use frank_settings::rpc::RpcSettings;
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::spawn_lane::{SpawnLaneRequest, is_report_file};
use frank_rpc::forward::local_socket;
use frank_rpc::lane_client::{CallError, Connector, call_until, call_within, call_within_if};
use frank_rpc::peers::{PeerLoad, Reachability};
use frank_rpc::protocol::{ErrorCode, JOURNAL_AFTER, LaneRow, LaneTarget, RowKind, ServerMsg};
use frank_rpc::remote::{Late, Probe, RemoteLink, RemoteRow, backoff};

use super::*;
mod peer_gate;
mod placement;
pub(super) use placement::balance_state_dir;
use placement::{machine_holds, peer_load, placement_order, wire_budget};
mod pending_spawn;
mod run_here;
mod slots;
pub(super) use slots::Placing;
use slots::{SlotHold, machine_slot_refusal};
mod root_mail;
/// The `MailInbox` session prefix a placing machine reads a lane's root mail under, before the lane id.
pub(super) const PLACED_MAIL: &str = "placed:";
/// How long a cancel waits for the last read of the lane's root mail.
const LAST_MAIL_WAIT_SECS: u64 = 3;
mod read_transcript;
use read_transcript::read_transcript;
mod machine_path;
pub(in crate::lanes::runtime) use machine_path::{from_repo_root, in_worktree};
use machine_path::{Checked, RepoPath, TreeCheck, stay_reason, translate, tree_check};
use super::queued::{PlacedStart, Queued, QueuedStart};
use super::resume::mail_identity;
use frank_rpc::daemon::paused;
use crate::ssh_polls::SshLimits;
use crate::orch::accounting::CarriedTotals;
use crate::orch::MailOwed;
use crate::orch::registry::{LaneState, Remote};
use crate::orch::report_line::ReportLine;

/// The mirror's state once it switches to the machine's revive of its lane: the revive is the lane it
/// follows, it is not ended, and it carries the legs before it. Its own wait is counted from when the
/// mirror sees it, not from the wait that preceded the revive, so the wait stamp is cleared.
fn switch_to_revive(remote: &mut Remote, next_lane: String, carried: CarriedTotals) {
    remote.row.lane = Some(next_lane);
    remote.ended = false;
    remote.carried = carried;
    remote.waiting_since_ms = None;
}

/// How many roster asks a placed lane's failure makes before it is taken as final, and the wait
/// between them. The machine marks the lane failed before it starts the revive, so one roster can
/// predate the revive. These bound a race the machine closes in well under a second; they
/// are not a tuning knob.
const REVIVE_ASKS: u32 = 3;
const REVIVE_ASK_GAP: Duration = Duration::from_millis(500);
/// How often a finished lane's head is fetched before the lane is concluded as unfetched.
const FETCH_ATTEMPTS: u32 = 5;

/// The last poll of each `[machines]` row, shared with the threads that run the polls. A poll
/// writes its answer here when it ends, so a reader takes the last one and never waits on a
/// machine. `T` is what one poll answers: the roster for the panel. The ssh load polls are
/// [`crate::ssh_polls::SshPolls`].
#[derive(Clone)]
pub(super) struct PeerPolls<T>(Arc<Mutex<BTreeMap<String, PeerPoll<T>>>>);

struct PeerPoll<T> {
    /// The last poll that ended, and when it ended.
    last: Option<(Instant, T)>,
    /// True while a poll of this machine runs, so a machine is never polled twice at once.
    busy: bool,
}

impl<T> Default for PeerPolls<T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<T: Clone + Send + 'static> PeerPolls<T> {
    /// Starts a poll on its own thread for each machine whose poll is due: none is in flight and the
    /// last one ended at least `interval` ago.
    pub(super) fn start_due<'a, P>(
        &self,
        machines: impl Iterator<Item = &'a Machine>,
        now: Instant,
        interval: Duration,
        poll: P,
    ) where
        P: Fn(Machine) -> T + Clone + Send + 'static,
    {
        let mut polls = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for machine in machines {
            let entry = polls.entry(machine.name.clone()).or_insert(PeerPoll {
                last: None,
                busy: false,
            });
            let due = !entry.busy
                && entry
                    .last
                    .as_ref()
                    .is_none_or(|(at, _)| now.duration_since(*at) >= interval);
            if due {
                entry.busy = true;
                let shared = self.clone();
                let machine = machine.clone();
                let poll = poll.clone();
                std::thread::spawn(move || {
                    let answer = poll(machine.clone());
                    let mut polls = shared.0.lock().unwrap_or_else(PoisonError::into_inner);
                    let entry = polls.entry(machine.name).or_insert(PeerPoll {
                        last: None,
                        busy: false,
                    });
                    entry.last = Some((Instant::now(), answer));
                    entry.busy = false;
                });
            }
        }
    }

    /// The answer of the last poll of `machine` that ended, if one has.
    pub(super) fn last(&self, machine: &str) -> Option<T> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(machine)
            .and_then(|entry| entry.last.as_ref())
            .map(|(_, answer)| answer.clone())
    }
}

/// One machine's roster, as its last roster poll left it.
#[derive(Clone, Default)]
pub(super) struct PeerRoster {
    rows: Arc<Vec<LaneRow>>,
    /// When the machine answered with `rows`; None when it has not.
    answered: Option<Instant>,
    /// The last poll failed, so this outage is logged.
    failing: bool,
}

impl PeerRoster {
    /// Whether the machine has not answered within `keep`.
    fn expired(&self, keep: Duration) -> bool {
        self.answered.is_none_or(|at| at.elapsed() >= keep)
    }

    /// The rows to list: none once a failing peer's answer is older than `keep`. A peer whose poll is
    /// merely due keeps its rows, however old they are.
    fn listed(&self, keep: Duration) -> Arc<Vec<LaneRow>> {
        if self.failing && self.expired(keep) {
            Arc::default()
        } else {
            Arc::clone(&self.rows)
        }
    }
}

impl PeerPolls<PeerRoster> {
    /// Forgets `lane` in the last roster poll of `machine`, whose row is older than what this daemon now
    /// knows. After a spawn, `mirrored_on` cannot match the row until the mirror has its id, so the copy
    /// would show beside the mirror. After an end, the row still says `Running` and would hold a slot.
    fn forget_lane(&self, machine: &str, lane: &str) {
        let mut polls = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, roster)) = polls.get_mut(machine).and_then(|entry| entry.last.as_mut()) {
            Arc::make_mut(&mut roster.rows).retain(|row| row.lane != lane);
        }
    }
}

/// The reason a machine's load carries when no poll of it has ended yet.
const NOT_POLLED: &str = "not polled yet";

/// One peer's roster, read over its forward socket and never over ssh: the running top-level rows and
/// every row under the lanes in `under`, which hold the rows `peer_lanes_of` and `peer_children_of` list
/// and those `peer_lane_count` counts. With no `under`, and from an older peer, every row. The error is why the peer did not answer within
/// `lanes.callTimeoutSecs`.
fn peer_roster(
    daemon_dir: &Path,
    machine: &str,
    under: Option<Vec<String>>,
    timeout: Duration,
    reply_max_bytes: usize,
) -> Result<Vec<LaneRow>, String> {
    let connector = Connector::Peer {
        name: machine.to_owned(),
        socket: local_socket(daemon_dir, machine),
    };
    let op = Op::Lanes(frank_rpc::commands::lanes::Lanes {
        lane: None,
        running_or_under: under,
    });
    match call_within(&connector, op, timeout, reply_max_bytes) {
        Ok(ServerMsg::Lanes { lanes, .. }) => Ok(lanes),
        Ok(_) => Err("unexpected reply".to_owned()),
        Err(error) => Err(error.to_string()),
    }
}

/// One roster poll of `machine`. A failed or timed-out poll keeps the last answered roster for up to
/// `keep` (`remote.unreachableGrace`) after that answer, and is logged once per outage.
fn poll_roster(
    kept: &PeerPolls<PeerRoster>,
    daemon_dir: &Path,
    machine: &str,
    mirrored: Vec<String>,
    timeout: Duration,
    reply_max_bytes: usize,
    keep: Duration,
) -> PeerRoster {
    // Every row is asked for until the machine has answered: a lead that yielded while its children run
    // is not a running row, so only the full roster names it.
    let under = kept
        .last(machine)
        .filter(|previous| previous.answered.is_some())
        .map(|previous| followed(mirrored, &previous.rows));
    match peer_roster(daemon_dir, machine, under, timeout, reply_max_bytes) {
        Ok(rows) => PeerRoster {
            rows: Arc::new(rows),
            answered: Some(Instant::now()),
            failing: false,
        },
        Err(why) => {
            let previous = kept.last(machine).unwrap_or_default();
            if !previous.failing {
                eprintln!("frank-daemon: roster poll of machine {machine} failed: {why}");
            }
            let kept_rows = if previous.expired(keep) {
                PeerRoster::default()
            } else {
                previous
            };
            PeerRoster {
                failing: true,
                ..kept_rows
            }
        }
    }
}

/// Whether `row` of a peer's roster is a lane running on that peer: not a job, not settled, and not
/// its mirror of a lane that runs on a third machine.
fn runs_on_peer(row: &LaneRow) -> bool {
    row.kind == RowKind::Lane
        && row.state == LaneState::Running
        && row.remote.is_none()
        && !row.lane.contains('/')
}

/// [`send_report`] from `agent`, whose hub row may be parked or absent: it runs for this one mail and
/// is closed again. On the blocking pool, so the inbox sync does not hold the daemon loop; the lock
/// keeps one mail's close out of another's send. Returns whether the report reached an inbox.
async fn send_from_closed(hub: Arc<Hub>, agent: String, owner: String, text: String, lane: String) -> bool {
    static OPEN: Mutex<()> = Mutex::new(());
    let sent = tokio::task::spawn_blocking(move || {
        let _open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        let silent = hub.agent(&agent).is_none_or(|row| row.state == AgentState::Parked);
        if hub.agent(&agent).is_none() {
            hub.open_agent(&agent, Some(&hub.root()), &agent);
        }
        if silent {
            hub.set_state(&agent, AgentState::Running);
        }
        let sent = send_report(&hub, &agent, &owner, &text, &lane);
        if silent {
            hub.close_agent(&agent);
        }
        sent
    })
    .await;
    sent.unwrap_or_else(|error| {
        eprintln!("frank-daemon: report send task failed: {error}");
        false
    })
}

/// The lanes whose descendants the next roster poll asks for: `mirrored`, then each lane `rows` shows
/// running or held on its children, and its parent. A yielded lead is no longer a running row, so it
/// stays listed through the rows under it.
fn followed(mirrored: Vec<String>, rows: &[LaneRow]) -> Vec<String> {
    let mut under: BTreeSet<String> = mirrored.into_iter().collect();
    for row in rows.iter().filter(|row| runs_on_peer(row) || row.held) {
        under.insert(row.lane.clone());
        under.extend(row.parent.clone());
    }
    under.into_iter().collect()
}

/// The lanes on `machine` that this daemon mirrors, peer lane id to this daemon's local lane id. A
/// peer lane it mirrors is not listed twice, and its children nest under the local row.
fn mirrored_on(orch: &Orch, machine: &str) -> BTreeMap<String, String> {
    orch.roster()
        .into_iter()
        .filter_map(|lane| {
            let remote = lane
                .remote
                .as_ref()
                .filter(|remote| remote.row.machine == machine)?;
            Some((remote.row.lane.clone()?, lane.id.clone()))
        })
        .collect()
}

/// The top-level lanes `machine` runs, from its roster `rows`, as this daemon lists them: a lane it
/// runs on, not a child and not settled, under `<machine>/<id>`. The peer's transcript and session
/// paths are on its disk, so they are dropped. `mirrored` are the peer's lanes this daemon mirrors.
/// A lane whose id already names a machine is one the peer relays from another machine, which that
/// machine lists itself.
fn peer_lanes_of(
    machine: &str,
    rows: &[LaneRow],
    mirrored: &BTreeMap<String, String>,
) -> Vec<LaneRow> {
    rows.iter()
        .filter(|row| {
            row.parent.is_none()
                && row.state == LaneState::Running
                && row.remote.is_none()
                && !row.lane.contains('/')
                && !mirrored.contains_key(&row.lane)
        })
        .map(|row| LaneRow {
            lane: frank_panel_wire::peer_lane_id(machine, &row.lane),
            revived_from: row
                .revived_from
                .as_deref()
                .filter(|_| crate::feed::revive_started(row))
                .map(|from| frank_panel_wire::peer_lane_id(machine, from)),
            host: machine.to_owned(),
            transcript: None,
            session: None,
            ..row.clone()
        })
        .collect()
}

/// The children of a peer lane this daemon mirrors, from its roster `rows` in admission order (a
/// parent is listed before its children), under `<machine>/<id>`. Each nests under the local row of
/// its parent, or under its listed parent when that is a child too, and keeps every state. A lane
/// this daemon mirrors is not listed here; the local row stands for it. `down` maps the local id of each
/// mirrored lane whose machine does not answer to that lane's action; its running descendants say the same,
/// as `agent_tree::row` does for the mirror itself.
fn peer_children_of(
    machine: &str,
    rows: &[LaneRow],
    mirrored: &BTreeMap<String, String>,
    mut down: BTreeMap<String, String>,
) -> Vec<LaneRow> {
    let mut shown = mirrored.clone();
    let mut children = Vec::new();
    for row in rows {
        let Some(parent) = row
            .parent
            .as_ref()
            .and_then(|parent| shown.get(parent))
            .cloned()
        else {
            continue;
        };
        if mirrored.contains_key(&row.lane) {
            continue;
        }
        let listed = frank_panel_wire::peer_lane_id(machine, &row.lane);
        shown.insert(row.lane.clone(), listed.clone());
        let unreachable = down.get(&parent).cloned();
        if let Some(reason) = &unreachable {
            down.insert(listed.clone(), reason.clone());
        }
        let mut child = LaneRow {
            lane: listed,
            parent: Some(parent),
            revived_from: row
                .revived_from
                .as_deref()
                .filter(|_| crate::feed::revive_started(row))
                .map(|from| frank_panel_wire::peer_lane_id(machine, from)),
            host: machine.to_owned(),
            transcript: None,
            session: None,
            ..row.clone()
        };
        if let Some(reason) = unreachable.filter(|_| child.state == LaneState::Running) {
            child.action = reason.clone();
            child.wait_reason = Some(reason);
            child.last_tool = None;
            child.tool_since = None;
            child.active_tool = None;
        }
        children.push(child);
    }
    children
}

/// Where a spawn that named a machine runs.
pub(super) enum Placement {
    /// `remote.fallbackLocal` sent it here because the machine did not answer. `base` is the commit
    /// the checkout's `HEAD` names, which the lane starts at here as it would have there.
    Local {
        base: String,
    },
    Remote(Box<Plan>),
}

/// Where a spawn that names no machine runs: `machines` are the machines to try, best first, and
/// empty when the lane stays here. `why` is the reason the daemon keeps in the lane's `placed` text.
/// Named `AutoPlacement` because [`Placement`] already names where a spawn that named a machine runs.
pub(super) struct AutoPlacement {
    pub machines: Vec<String>,
    /// The busy machines ranked after this one, tried only when this machine refuses the lane.
    pub after_local: Vec<String>,
    pub why: String,
    /// The same start tree and brief paths for every candidate, including busy peers tried later.
    pub checked: Option<Checked>,
}

/// What the synchronous checks learned before a lane was reserved.
pub(super) struct Plan {
    machine: Machine,
    origin: String,
    base: String,
    /// The machine's checkout of the repository, as its own daemon answered `Op::Checkout`.
    checkout: PathBuf,
    paths: Vec<RepoPath>,
    /// Named files git ignores in the sending checkout. The peer's brief says each is not in its checkout.
    ignored: Vec<String>,
    /// The place held on `machine` since its slot check, until the lane's row names the machine.
    slot: Option<SlotHold>,
}

impl Plan {
    /// The commit the lane starts from.
    pub(super) fn base(&self) -> &str {
        &self.base
    }

    /// The same plan starting at `base`: a moved lane's work is committed after its machine was probed.
    pub(super) fn with_base(self, base: String) -> Self {
        Self { base, ..self }
    }
}

/// What this daemon resolves for a spawn it sends to a machine, which the lane then runs under there.
#[derive(Default)]
pub(super) struct PlacedLaunch {
    /// The rows the lane walks: its named model's carried chain, else its seat's route.
    pub chain: Vec<String>,
    pub approval_mode: Option<frank_types::ApprovalMode>,
    /// The route of every seat, for the lane and the helpers it starts on the machine.
    pub role_routes: BTreeMap<String, RoleRoute>,
}

/// A placed lane whose spawn is not sent yet. Its machine and base are on its row.
struct Launch {
    saved: PlacedStart,
    /// The plan's ssh target; `None` after a restart, when the settings answer it again.
    ssh: Option<String>,
}

/// What one turn of the mirror task did.
enum Step {
    Probe(Probe),
    /// The lane's story here is over.
    Done,
    /// End the lane with this outcome and stop.
    Settle(LaneOutcome),
    /// The machine holds no lane and will not: run it here if `auto_place` picked the machine, else end
    /// it `Failed` with this text.
    RunHere(String),
    /// A cancel ended the lane before its spawn was sent: nothing is sent.
    Cancelled,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

pub(super) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn failure(code: ErrorCode, message: String) -> SpawnFailure {
    SpawnFailure {
        code: Some(code),
        message,
        refused: false,
    }
}

/// The word of a refusal the machine answered without an `ErrorCode`.
const REFUSED_WORD: &str = "refused";

fn refusal(code: Option<ErrorCode>, message: &str) -> String {
    format!(
        "{}: {message}",
        code.as_ref().map_or(REFUSED_WORD, ErrorCode::word)
    )
}

/// Whether a lane's error is a [`refusal`]: the machine answered and holds no lane.
fn is_refusal(error: &str) -> bool {
    error
        .split_once(": ")
        .is_some_and(|(word, _)| word == REFUSED_WORD || ErrorCode::from_word(word).is_some())
}

/// Whether a lane's error is `refusal` without a code: the machine answered and holds no lane.
pub(super) fn refused_without_code(error: &str) -> bool {
    error
        .split_once(": ")
        .is_some_and(|(word, _)| word == REFUSED_WORD)
}

fn action_for(remote: &Remote) -> String {
    let machine = &remote.row.machine;
    match &remote.row.link {
        RemoteLink::Pending => format!("starting on {machine}"),
        RemoteLink::Live => format!("on {machine}"),
        RemoteLink::Unreachable { attempt, .. } => format!("{machine} unreachable #{attempt}"),
        RemoteLink::Lost { .. } => format!("{machine} lost"),
    }
}

/// How a machine's row ends a lane: the outcome here, and the text it reported.
fn outcome_of(row: &LaneRow) -> Option<LaneOutcome> {
    match row.state {
        // A held lane still waits on its children; its wake run may report again.
        LaneState::Completed if row.held => None,
        LaneState::Completed => Some(LaneOutcome::Completed),
        LaneState::Failed => Some(LaneOutcome::Failed(
            row.error.clone().unwrap_or_else(|| "failed".to_owned()),
        )),
        LaneState::Cancelled => Some(LaneOutcome::Cancelled(
            row.error.clone().unwrap_or_else(|| "cancelled".to_owned()),
        )),
        LaneState::Budget => Some(LaneOutcome::Budget(
            row.error.clone().unwrap_or_else(|| "budget".to_owned()),
        )),
        LaneState::Running | LaneState::Unknown => None,
    }
}

/// The key a spawn names: the session and agent together when both are set, the agent alone
/// otherwise. A repeat of a spawn under the same key finds the lane it started.
pub(super) fn spawn_key(session: Option<&str>, agent: Option<&str>) -> Option<String> {
    match (session, agent) {
        (Some(session), Some(agent)) => Some(format!("{session}#{agent}")),
        (None, Some(agent)) => Some(agent.to_owned()),
        _ => None,
    }
}

/// The machines that refused or did not answer a placed spawn, which `placement_order` skips. A
/// repository a machine cannot map is a fact about the (machine, repository) pair, so it is kept
/// apart from the timed skip, which is a fact about the machine alone.
#[derive(Default)]
pub(super) struct Refusals {
    /// The machines out of placement until an instant: a refusal or no answer, for
    /// `remote.refusalCooldownSecs`, with its reason.
    timed: BTreeMap<String, (Instant, String)>,
    /// The repositories each machine cannot map: out for those repositories until this daemon restarts.
    unmapped: BTreeMap<String, BTreeSet<String>>,
    /// By lane, why this machine refused a lane brought home after its machine did (`run_here`). Its row
    /// alone cannot tell that from a lane that started here and failed later.
    home: BTreeMap<String, SpawnFailure>,
}

impl Refusals {
    /// Notes that `machine` failed a placed spawn for the repository `repo` with `failure`. A
    /// repository it cannot map keeps it out for that repository until restart. Any other failure, or
    /// one for a spawn whose repository cannot be read, keeps it out for `cooldown`. A failure with no
    /// code and no `refused` flag marks nothing, whoever sent it: such as this daemon's own git fork
    /// error, or a machine's answer that only this spawn's seat is missing (`checkout_probe`), which
    /// must not keep the machine out of spawns of the seats it has. A refused `busy` marks nothing
    /// either: it is this daemon's own slot refusal, and the machine's own answers are never `refused`.
    pub(super) fn note(
        &mut self,
        machine: &str,
        failure: &SpawnFailure,
        repo: Option<&str>,
        now: Instant,
        cooldown: Duration,
    ) {
        if (failure.code.is_none() && !failure.refused)
            || (failure.code == Some(ErrorCode::Busy) && failure.refused)
        {
            return;
        }
        match (failure.code == Some(ErrorCode::RepoUnmapped), repo) {
            (true, Some(repo)) => {
                self.unmapped
                    .entry(machine.to_owned())
                    .or_default()
                    .insert(repo.to_owned());
            }
            _ => {
                self.timed
                    .insert(machine.to_owned(), (now + cooldown, failure.message.clone()));
            }
        }
    }

    /// The refusal reason while `now` is inside `machine`'s cooldown, else `None`.
    pub fn state(&self, machine: &str, now: Instant) -> Option<String> {
        let (until, reason) = self.timed.get(machine)?;
        (now < *until).then(|| reason.clone())
    }

    /// Whether `machine` cannot map `repo`.
    fn unmapped(&self, machine: &str, repo: Option<&str>) -> bool {
        repo.is_some_and(|repo| {
            self.unmapped
                .get(machine)
                .is_some_and(|repos| repos.contains(repo))
        })
    }
}

fn checkout_op(repo: &str, models: Vec<String>) -> Op {
    Op::Checkout(frank_rpc::commands::checkout::Checkout { repo: repo.to_owned(), models })
}

impl LaneRuntime {
    fn connector(&self, machine: &str) -> Connector {
        Connector::Peer {
            name: machine.to_owned(),
            socket: local_socket(&self.daemon_dir, machine),
        }
    }

    /// Each `[machines]` peer's roster, in roster order, as its last roster poll left it (empty when
    /// none has answered). A failed or timed-out poll keeps the last answered roster for up to
    /// `remote.unreachableGrace`, logged once per outage. Rows of a failing peer older than that grace are
    /// not listed, judged at this read. A machine whose poll is due starts one; this never waits on a
    /// machine.
    pub(crate) fn peer_rosters(&self) -> Vec<(String, Arc<Vec<LaneRow>>)> {
        let machines = self.settings.get::<MachinesSettings>().list();
        let interval = Duration::from_millis(self.settings.get::<PanelSettings>().device_poll_ms);
        let timeout = Duration::from_secs(self.settings.get::<LanesSettings>().call_timeout_secs);
        let reply_max_bytes = self.settings.get::<RpcSettings>().reply_max_bytes;
        let daemon_dir = self.daemon_dir.clone();
        let kept = self.peer_rosters.clone();
        let keep = Duration::from_secs(self.settings.get::<RemoteSettings>().unreachable_grace);
        // The peer lanes mirrored here, whose rows the peer sends in every state. A lane mirrored after
        // a poll started has its children from the next one.
        let mirrored: BTreeMap<String, Vec<String>> = {
            let orch = self.orch.borrow();
            machines
                .iter()
                .map(|machine| {
                    let lanes: Vec<String> = mirrored_on(&orch, &machine.name).into_keys().collect();
                    (machine.name.clone(), lanes)
                })
                .collect()
        };
        self.peer_rosters
            .start_due(machines.iter(), Instant::now(), interval, move |machine| {
                let name = &machine.name;
                let mirrored = mirrored.get(name).cloned().unwrap_or_default();
                poll_roster(&kept, &daemon_dir, name, mirrored, timeout, reply_max_bytes, keep)
            });
        machines
            .iter()
            .map(|machine| {
                let rows = self.peer_rosters.last(&machine.name).unwrap_or_default().listed(keep);
                (machine.name.clone(), rows)
            })
            .collect()
    }

    /// The top-level lanes each `[machines]` peer runs, as its last roster poll found them.
    pub(crate) fn peer_lanes(&self) -> Vec<LaneRow> {
        let orch = self.orch.borrow();
        self.peer_rosters()
            .into_iter()
            .flat_map(|(machine, rows)| {
                let mirrored = mirrored_on(&orch, &machine);
                peer_lanes_of(&machine, &rows, &mirrored)
            })
            .collect()
    }

    /// The children of each peer lane this daemon mirrors, as its last roster poll found them.
    pub(crate) fn peer_children(&self) -> Vec<LaneRow> {
        let orch = self.orch.borrow();
        self.peer_rosters()
            .into_iter()
            .flat_map(|(machine, rows)| {
                let mirrored = mirrored_on(&orch, &machine);
                let down = orch
                    .roster()
                    .into_iter()
                    .filter(|lane| {
                        lane.remote.as_ref().is_some_and(|remote| {
                            matches!(remote.row.link, RemoteLink::Unreachable { .. })
                        })
                    })
                    .map(|lane| (lane.id.clone(), lane.action.clone()))
                    .collect();
                peer_children_of(&machine, &rows, &mirrored, down)
            })
            .collect()
    }

    /// One call to a peer's daemon, off the daemon's thread because the client blocks.
    async fn ask(&self, machine: &str, op: Op) -> Result<ServerMsg, CallError> {
        let connector = self.connector(machine);
        let timeout = Duration::from_secs(self.settings.get::<LanesSettings>().call_timeout_secs);
        let max_reply_bytes = self.settings.get::<RpcSettings>().reply_max_bytes;
        tokio::task::spawn_blocking(move || call_within(&connector, op, timeout, max_reply_bytes))
            .await
            .unwrap_or_else(|error| Err(CallError::Transport(format!("call aborted: {error}"))))
    }

    /// [`Self::ask`] for an op only a machine that names `needs` takes: `None` when it does not.
    pub(super) async fn ask_if(
        &self,
        machine: &str,
        op: Op,
        needs: &'static str,
    ) -> Result<Option<ServerMsg>, CallError> {
        let connector = self.connector(machine);
        let timeout = Duration::from_secs(self.settings.get::<LanesSettings>().call_timeout_secs);
        let max_reply_bytes = self.settings.get::<RpcSettings>().reply_max_bytes;
        tokio::task::spawn_blocking(move || {
            call_within_if(&connector, op, timeout, max_reply_bytes, needs)
        })
        .await
        .unwrap_or_else(|error| Err(CallError::Transport(format!("call aborted: {error}"))))
    }

    pub(super) fn remote_of(&self, lane: &str) -> Option<Remote> {
        self.orch
            .borrow()
            .lane(lane)
            .and_then(|lane| lane.remote.clone())
    }

    /// The one revive guard. A spawn that resumes the session copy of a lane mirrored from another
    /// machine is refused with `remote_lane`, whoever asks (`frank lane revive`, the `task` tool,
    /// the children ledger), because the run would start here and `remote.fallbackLocal` is the
    /// only setting that lets a lane meant for a machine run on this one.
    pub(super) fn refuse_remote_resume(&self, resume: Option<&Path>) -> Result<(), SpawnFailure> {
        let Some(resume) = resume else {
            return Ok(());
        };
        let orch = self.orch.borrow();
        let roster = orch.roster();
        let mirrored = roster.iter().find_map(|lane| {
            let remote = lane.remote.as_ref()?;
            (lane.transcript.as_deref() == Some(resume)).then_some((lane.id.as_str(), remote))
        });
        match mirrored {
            Some((lane, remote)) => Err(SpawnFailure {
                code: Some(ErrorCode::RemoteLane),
                message: format!(
                    "lane {lane} ran on {}, so it cannot be revived here: spawn a new lane with --machine {}",
                    remote.row.machine, remote.row.machine
                ),
                refused: true,
            }),
            None => Ok(()),
        }
    }

    /// The link to write back: the store's `lost` when `await_started` has written the lane off while
    /// the mirror awaited the machine, else the mirror's own copy, the newest word it has.
    fn stored_link(&self, lane: &str, copy: &RemoteLink) -> RemoteLink {
        self.remote_of(lane)
            .map(|stored| stored.row.link)
            .filter(RemoteLink::is_lost)
            .unwrap_or_else(|| copy.clone())
    }

    fn write_remote(&self, lane: &str, remote: &Remote) {
        // `ended` only ever turns true, and a mirror writes a row it cloned before its last await:
        // keep a cancel's answer that landed in between.
        // The same holds for the peer lane id a cancel's repeat of the spawn learned.
        let mut remote = remote.clone();
        let mut learned = false;
        if let Some(current) = self.remote_of(lane) {
            remote.ended |= current.ended;
            remote.gone |= current.gone;
            if remote.row.lane.is_none() {
                remote.row.lane = current.row.lane;
            } else {
                learned = current.row.lane.is_none();
            }
        }
        self.orch
            .borrow_mut()
            .set_remote(lane, remote.clone(), action_for(&remote));
        if learned {
            self.forget_spawn(lane);
        }
        // The last roster poll may still show an ended lane running, which `running_on` counts.
        if remote.ended
            && let Some(ended) = &remote.row.lane
        {
            self.peer_rosters.forget_lane(&remote.row.machine, ended);
        }
    }

    /// The lane this daemon lists for the lane `machine` runs as `peer_lane`: the mirror row that follows
    /// it. `None` when this daemon holds no mirror of that lane, as for a lane that started on the peer.
    pub(crate) fn mirror_lane_of(&self, machine: &str, peer_lane: &str) -> Option<String> {
        self.orch.borrow().roster().into_iter().find_map(|lane| {
            let remote = lane.remote.as_ref()?;
            (remote.row.machine == machine && remote.row.lane.as_deref() == Some(peer_lane))
                .then(|| lane.id.clone())
        })
    }

    /// The lanes this daemon runs on this machine itself, the count `remote.localMax` is checked against.
    /// The count leaves out the lane being placed, which `reserve` has already put in the roster as `Running`, so
    /// `remote.localMax` counts the lanes already running here and not the one asking for a place.
    pub(super) fn local_running_on(&self, exclude: Option<&str>) -> usize {
        self.orch
            .borrow()
            .roster()
            .into_iter()
            .filter(|lane| {
                lane.state == LaneState::Running
                    && lane.remote.is_none()
                    && exclude != Some(lane.id.as_str())
            })
            .count()
    }

    /// Where a spawn that names no machine runs, with the reason. With `remote.autoPlace` off it
    /// stays here. This machine is a row of its own at `remote.localPriority`, and it is never listed:
    /// the spawn goes to the lowest-priority machine with room (`placement_order` ranks priority first),
    /// and this machine keeps it when it is at or before the best other machine's priority and is neither
    /// at `remote.localMax` nor over its load ceiling (`remote.placeLoadFactor` times the thread count,
    /// above 0; a factor of 0 leaves the load unchecked). When nothing else has room, it stays here.
    /// The `placed` reason names the key and its live value; the lane count is the lanes already running
    /// here, not counting the lane being placed. Called after `admit` has checked this daemon's `lanes.maxTotal`.
    /// A spawn never waits on a machine for load. Only clean paths in repositories the machine
    /// maps can travel; their absolute names need not be the same on the two machines.
    pub(super) async fn auto_place(
        &self,
        lane: &str,
        cwd: Option<&Path>,
        brief: &str,
        start: Option<String>,
    ) -> Result<AutoPlacement, SpawnFailure> {
        // The live settings, so an edited placement key counts at this spawn. A file that does not load
        // leaves the last generation that did, as `machine_ssh` does.
        let generation = match self.live_generation().await {
            Ok(generation) => generation,
            Err(error) => {
                eprintln!(
                    "frank-daemon: placement of lane {lane} read from the last loaded settings: {error}"
                );
                self.cached_held_generation()
            }
        };
        let remote = generation.setup.global_only.settings.get::<RemoteSettings>();
        let stay = |why: String| AutoPlacement {
            machines: Vec::new(),
            after_local: Vec::new(),
            why,
            checked: None,
        };
        if !remote.auto_place {
            return Ok(stay("remote.autoPlace is off".to_owned()));
        }
        let threads = std::thread::available_parallelism().map_or(1, |cores| cores.get());
        let factor = remote.place_load_factor;
        let local_max = remote.local_max;
        let local_priority = remote.local_priority;
        let running_local = self.local_running_on(Some(lane));
        let load = frank_loadbalance::local::load_average();
        if factor > 0.0 && load.is_none() {
            return Ok(stay("local load unknown; nothing placed".to_owned()));
        }
        let load_text = load.map_or_else(|| "unknown".to_owned(), |load| format!("{load:.1}"));
        let local_full = local_max > 0 && running_local >= usize::try_from(local_max).unwrap_or(usize::MAX);
        let local_loaded = factor > 0.0 && load.is_some_and(|load| load >= threads as f64 * factor);
        let local_hold = if local_full {
            format!("local lanes {running_local} at remote.localMax {local_max}")
        } else if local_loaded {
            format!("local load {load_text} at or over {threads} threads x remote.placeLoadFactor {factor}")
        } else {
            String::new()
        };
        let local_why = if local_hold.is_empty() {
            format!("local lanes {running_local} under remote.localMax {local_max}")
        } else {
            local_hold.clone()
        };
        let mut eligible = Vec::new();
        for machine in self.settings.get::<MachinesSettings>().list() {
            let running = self.running_on(&machine.name);
            if machine_slot_refusal(&machine, running, self.machine_lane_cap(&machine)).is_none() {
                eligible.push((machine, running));
            }
        }
        let priorities: BTreeMap<String, u32> = eligible
            .iter()
            .map(|(machine, _)| (machine.name.clone(), machine.priority))
            .collect();
        if eligible.is_empty() {
            return Ok(stay(format!("{local_why}; no machine with room")));
        }
        let limits = SshLimits::from_settings(&self.settings);
        let interval = Duration::from_millis(self.settings.get::<PanelSettings>().device_poll_ms);
        let now = Instant::now();
        let mut peers: Vec<PeerLoad> = eligible
            .iter()
            .map(|(machine, running)| {
                let sample = self.ssh_polls.read(&machine.ssh, now, interval, limits);
                peer_load(&machine.name, *running, sample.as_deref())
            })
            .collect();
        for peer in &mut peers {
            peer.priority = priorities
                .get(&peer.machine)
                .copied()
                .unwrap_or(DEFAULT_MACHINE_PRIORITY);
        }
        // Resolve placed_base only when load placement has not already selected the lane's start.
        // The git forks block, so they run off this thread.
        let tree_check = match cwd {
            Some(cwd) => {
                let cwd = cwd.to_path_buf();
                let brief = brief.to_owned();
                let source_root = self.source_root(&cwd);
                let timeout = self.fetch_timeout();
                let agent = self.agent_dir().to_path_buf();
                tokio::task::spawn_blocking(move || tree_check(&cwd, &brief, &agent, &source_root, timeout, start))
                    .await
                    .unwrap_or(TreeCheck::Invalid)
            }
            None => TreeCheck::Invalid,
        };
        let checked = match tree_check {
            TreeCheck::MachineLocal { local, .. } => return Ok(stay(stay_reason(&local_why, &local))),
            TreeCheck::NoLandedBase(why) => return Ok(stay(format!("{local_why}; {why}"))),
            TreeCheck::Invalid => return Ok(stay(format!("{local_why}; no origin or HEAD, a remote lane starts from a commit"))),
            TreeCheck::Ready(checked) => checked,
        };
        let repo = checked.origin.clone();
        let now_unix = now_secs();
        let balance_dir = balance_state_dir(self.agent_dir());
        let (paused, busy) = machine_holds(&balance_dir, LOCAL, now_unix);
        let local = LaneCandidate {
            machine: LOCAL.to_owned(),
            priority: local_priority,
            local: true,
            hold: paused.or((!local_hold.is_empty()).then(|| local_hold.clone())),
            busy,
            answered: true,
            lanes: u32::try_from(running_local).ok(),
            build_slots: None,
            mem: None,
            cpu: None,
            draining: None,
        };
        // Set only when no hold keeps the lane off this machine, so its busy hold is the reason.
        let local_busy = local.busy.clone().filter(|_| local.hold.is_none());
        let ranked = placement_order(
            &peers,
            local,
            &self.refusals.borrow(),
            Some(&repo),
            now,
            &balance_dir,
            now_unix,
        );
        let mut machines: Vec<String> = ranked
            .iter()
            .filter(|r| r.tried && peers.iter().any(|peer| peer.machine == r.machine))
            .map(|ranked| ranked.machine.clone())
            .collect();
        let Some(first) = machines.first() else {
            let refusals = self.refusals.borrow();
            let timed = peers
                .iter()
                .any(|peer| refusals.state(&peer.machine, now).is_some());
            let why = if timed {
                "every machine with room is skipped after a refusal (remote.refusalCooldownSecs)"
                    .to_owned()
            } else {
                format!("repository {repo} is not mapped on every machine with room")
            };
            return Ok(stay(format!("{local_why}; {why}")));
        };
        let peer_priority = priorities.get(first).copied().unwrap_or(DEFAULT_MACHINE_PRIORITY);
        if ranked
            .first()
            .is_some_and(|r| r.tried && !peers.iter().any(|peer| peer.machine == r.machine))
        {
            let better: Vec<&str> = machines
                .iter()
                .filter(|machine| priorities.get(*machine).is_some_and(|priority| *priority < local_priority))
                .map(String::as_str)
                .collect();
            let all_busy = !better.is_empty()
                && better
                    .iter()
                    .all(|machine| machine_holds(&balance_dir, machine, now_unix).1.is_some());
            return Ok(if all_busy {
                // Busy only reorders: the busy machines before this one are still tried when this machine
                // refuses the lane.
                AutoPlacement {
                    after_local: better.iter().map(|&machine| machine.to_owned()).collect(),
                    checked: Some(checked),
                    ..stay(format!(
                        "local lanes {running_local} under remote.localMax {local_max}; every machine before remote.localPriority {local_priority} is busy: {}",
                        better.join(", ")
                    ))
                }
            } else {
                stay(format!(
                    "local lanes {running_local} under remote.localMax {local_max} and remote.localPriority {local_priority} at or before {first} priority {peer_priority}"
                ))
            });
        }
        let head = match &local_busy {
            Some(busy) if local_priority <= peer_priority => {
                format!("this machine is {busy}; {first} has room at priority {peer_priority}")
            }
            _ if local_hold.is_empty() => {
                format!("{first} priority {peer_priority} is before remote.localPriority {local_priority}")
            }
            _ => format!("{local_hold}; {first} has room at priority {peer_priority}"),
        };
        let capacity = ranked
            .iter()
            .find(|ranked| ranked.machine == *first)
            .map_or_else(|| format!("{first} capacity unknown"), |ranked| ranked.why.clone());
        let why = format!("{head}; {capacity}");
        // An open machine ranked here takes the lane before the busy peers behind it: the spawn walk ends
        // by running it here.
        let ahead = ranked
            .iter()
            .take_while(|ranked| ranked.machine != LOCAL)
            .filter(|ranked| ranked.tried)
            .count();
        let after_local = machines.split_off(ahead.min(machines.len()));
        Ok(AutoPlacement {
            why,
            machines,
            after_local,
            checked: Some(checked),
        })
    }

    /// The checks a remote spawn passes before a lane is reserved: the machine is configured, the
    /// repository has an origin, the machine's daemon answers, runs this build,
    /// loads the spawn's seat and maps that repository, and the machine can give a lane the credential
    /// of one model it walks. A machine that does not answer refuses the spawn unless
    /// `remote.fallbackLocal` sends it here. A spawn names its machine itself, or gets one from
    /// `remote.autoPlace` (see `auto_place`). The `[machines]` row is read from the live generation's
    /// global settings layer, so a machine added after this daemon started counts without a restart.
    pub(super) async fn place(
        &self,
        machine: &str,
        seat: &str,
        cwd: Option<&Path>,
        brief: &str,
        models: Vec<String>,
        write: bool,
    ) -> Result<Placement, SpawnFailure> {
        self.place_checked(machine, seat, cwd, brief, models, write, None).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn place_checked(
        &self,
        machine: &str,
        seat: &str,
        cwd: Option<&Path>,
        brief: &str,
        models: Vec<String>,
        write: bool,
        checked: Option<Checked>,
    ) -> Result<Placement, SpawnFailure> {
        let cwd = cwd
            .ok_or_else(|| SpawnFailure::from("a lane needs a working directory".to_owned()))?
            .to_path_buf();
        let generation = self.live_generation().await.map_err(SpawnFailure::from)?;
        let machine = generation
            .setup
            .global_only
            .settings
            .get::<MachinesSettings>()
            .get(machine)
            .ok_or_else(|| {
                failure(
                    ErrorCode::MachineUnknown,
                    format!("no machine named `{machine}`: add it with `frank host add`"),
                )
            })?;
        let fallback = self.settings.get::<RemoteSettings>().fallback_local;
        // This spawn's place, which any way out of here gives back. When only spawns still being placed
        // fill the machine and `remote.fallbackLocal` is on, it probes without one: a machine that does
        // not answer runs it here, and one that does answer checks the slots again.
        let held = match self.take_slot(&machine) {
            Ok(slot) => Some(slot),
            Err(_) if fallback && self.slot_free_of_lanes(&machine) => None,
            Err(busy) => return Err(busy),
        };
        let connector = self.connector(&machine.name);
        // The peer checks its credential before it takes the lane, and a peer holding an expired received
        // copy takes the fresh one only from this shipment. Ship first, or the refusal waits on a ship that
        // a refused probe never reaches.
        frank_archive::accounts::login_ship::ship_stored(&self.agent_dir).await;
        frank_runtime::relay::ship_relays(&self.agent_dir, &self.daemon_dir, &machine, &self.settings).await;
        // `self.settings` can carry the start project's `kb.dir`; only the global one names this machine's map.
        let global = &generation.setup.global_only.settings;
        frank_runtime::kb_map::ship_map(&self.agent_dir, &self.daemon_dir, &machine, global).await;
        let reply_max_bytes = self.settings.get::<RpcSettings>().reply_max_bytes;
        // One budget for the whole probe: its status and checkout calls share the bound `ask` gives a peer call.
        let limit = Duration::from_secs(self.settings.get::<LanesSettings>().call_timeout_secs);
        let deadline = std::time::Instant::now() + limit;
        let probed = checkout_probe_off_loop(
            cwd.clone(),
            self.agent_dir().to_path_buf(),
            self.source_root(&cwd),
            self.fetch_timeout(),
            seat.to_owned(),
            connector,
            deadline,
            limit,
            reply_max_bytes,
            brief.to_owned(),
            models,
            write,
            checked,
        )
        .await?;
        let slot = |machine: &Machine| held.map_or_else(|| self.take_slot(machine), Ok);
        finish_place(machine, &cwd, probed, fallback, slot)
    }

    /// Turn the lane `reserve_admission` reserved for `plan.machine` into its mirror, and start its task. The
    /// lane's id was returned at once; the machine accepts or refuses the spawn from the task.
    /// The route a placed lane walks on the machine that runs it: the one this daemon would walk for the
    /// spawn, resolved under the profile the spawn named, not this daemon's own selection. A
    /// spawn that named its model keeps only the chain it carried: none, so it runs alone, unless panel-bound.
    /// The route and the approval mode a placed lane runs under: the mode starts from the
    /// spawn's own override, else the settings a local lane in this cwd would load, so a placed
    /// lane runs like a local one instead of under the peer's builtin. The routes of every seat go
    /// along, for the helpers it starts there: the ones the request's tree already carries, else the
    /// ones this daemon's settings give now. What this daemon resolves is named `provider/id`, so the
    /// peer's default provider picks no other model.
    pub(super) async fn placed_launch(
        &self,
        request: &LaneSpawn,
    ) -> Result<PlacedLaunch, SpawnFailure> {
        // An explicit mode never skips the seat route: a nameless-model spawn still needs the
        // chain for the peer credential gate, exactly as the mode-less path builds it.
        let explicit_mode = request.approval_mode;
        let Some(cwd) = request.cwd.as_deref() else {
            let mode = explicit_mode
                .unwrap_or_else(|| self.settings().get::<ToolsSettings>().approval_mode);
            return Ok(PlacedLaunch {
                chain: request.chain.clone(),
                approval_mode: Some(mode),
                role_routes: request.role_routes.clone(),
            });
        };
        // A cwd-profile resolution failure must not hard-fail placement whose model is already
        // named: fall back to this daemon's own settings for the mode and the spawn's own chain. A
        // model-less spawn then carries no chain and the peer gate refuses it naming no model;
        // that refusal is the honest cause (this daemon could not resolve the route), stated
        // here rather than hidden.
        let shared = match self
            .host_shared_off_thread(cwd, request.profile.as_deref(), request.trust)
            .await
        {
            Ok((_, shared)) => shared,
            Err(error) => {
                let mode = explicit_mode
                    .unwrap_or_else(|| self.settings().get::<ToolsSettings>().approval_mode);
                let _ = error;
                return Ok(PlacedLaunch {
                    chain: request.chain.clone(),
                    approval_mode: Some(mode),
                    role_routes: request.role_routes.clone(),
                });
            }
        };
        let generation = shared.generation();
        let mode = explicit_mode.unwrap_or_else(|| {
            generation
                .setup
                .loaded
                .settings
                .get::<ToolsSettings>()
                .approval_mode
        });
        let routed = request
            .role
            .as_deref()
            .is_some_and(|seat| request.role_routes.contains_key(seat));
        let role_routes = if request.role_routes.is_empty() {
            super::grants::placed_routes(&generation)
        } else {
            request.role_routes.clone()
        };
        let chain = match request.role.as_deref() {
            // A model the spawn named keeps the chain it carried, and so does a tree another machine placed.
            _ if request.model.is_some() || routed && !request.chain.is_empty() => request.chain.clone(),
            Some(seat) => generation
                .seats
                .seats
                .iter()
                .find(|row| row.name == seat)
                .map(|row| {
                    let launch = frank_runtime::runtime::launch_models(row, None, &generation);
                    super::grants::qualified(&generation, launch.models)
                })
                .unwrap_or_default(),
            None => Vec::new(),
        };
        Ok(PlacedLaunch { chain, approval_mode: Some(mode), role_routes })
    }

    pub(super) fn attach_remote(
        self: &Rc<Self>,
        lane: String,
        request: LaneSpawn,
        mut plan: Plan,
        chain: Vec<String>,
    ) -> Result<(), SpawnFailure> {
        let LaneSpawn {
            task,
            verbatim,
            role,
            parent,
            label,
            queued_at_ms,
            model,
            thinking,
            approval_mode: request_approval_mode,
            approval_target: _,
            priority,
            write,
            cwd,
            agent,
            concurrency,
            transcripts,
            resume,
            profile,
            trust,
            delegable,
            width,
            reviewers,
            context,
            review_head,
            delegation,
            gate_handoff,
            result_check,
            tools,
            width_cap,
            report_to,
            revive,
            role_routes,
            // Not sent, or set below. Every field is named, so a new one must be decided here.
            model_grants: _,
            chain: _,
            board: _,
            machine: _,
            isolated: _,
            shared: _,
            budget: _,
            hub_cwd: _,
        } = request;
        if resume.is_some() {
            return Err("a lane on another machine cannot resume a session"
                .to_owned()
                .into());
        }
        let seat = role.ok_or_else(|| "a lane needs a role".to_owned())?;
        // The route the machine's lane walks is the one this daemon would walk here, by the loader's
        let cwd = cwd.ok_or_else(|| "a lane needs a working directory".to_owned())?;
        let key = spawn_key(
            concurrency.as_ref().map(|(session, _)| session.as_str()),
            agent.as_deref(),
        );
        let transcripts = match transcripts {
            Some(dir) => dir,
            None => self.project_sessions(&cwd)?,
        };
        let key = key.unwrap_or_else(|| format!("{}/{lane}", self.host()));
        self.orch.borrow_mut().set_key(&lane, key.clone());
        // A machine lane's project is the checkout its base came from, here (`Remote::source`).
        self.orch
            .borrow_mut()
            .set_project(&lane, frank_rpc::project::project_root(&cwd));
        // The mirror has no local checkout: its branch lives on the peer.
        self.orch.borrow_mut().clear_cwd(&lane);
        let machine = plan.machine.name.clone();
        let remote = Remote {
            row: RemoteRow {
                machine: machine.clone(),
                lane: None,
                base: plan.base.clone(),
                fetched: None,
                link: RemoteLink::Pending,
                late: None,
            },
            source: cwd.clone(),
            transcripts,
            ended: false,
            carried: CarriedTotals::default(),
            waiting_since_ms: None,
            gone: false,
        };
        self.write_remote(&lane, &remote);
        // The row names the machine now, so `running_on` counts it there.
        drop(plan.slot.take());
        // The row's budget is the request clamped to what the ancestors have left; the machine
        // enforces that clamped value, not the ask. The row's grants are the request's over those
        // of its ancestors, whose rows the machine does not have.
        let (budget, model_grants) = self
            .orch
            .borrow()
            .lane(&lane)
            .map(|row| (wire_budget(&row.budget), row.model_grants.clone()))
            .ok_or_else(|| "the reserved lane has no row".to_owned())?;
        let row_model = self
            .orch
            .borrow()
            .lane(&lane)
            .and_then(|row| row.model.clone());
        let label = Some(label).filter(|label| !label.is_empty());
        let mail = self
            .mail_for(
                &lane,
                &seat,
                row_model.as_deref(),
                &cwd,
                agent,
                parent,
                label.as_deref().unwrap_or_default(),
            )
            .map(|mail| Self::report_sink(mail, report_to.as_deref()));
        self.adopt_remote(&lane);
        // The lane's experiment tags, so the machine records them instead of choosing an arm again.
        let tags = self.orch.borrow().spawn_tags(&lane).cloned().unwrap_or_default();
        // Translate only the wire copy: a local fallback keeps the original brief.
        let mut task = translate(task, &plan.paths);
        for name in &plan.ignored {
            task.push_str(&format!(
                "\n{name} is git-ignored in the sending checkout, so it is not in this checkout."
            ));
        }
        let context = context.map(|text| translate(text, &plan.paths));
        let wire = SpawnLaneRequest {
            goal: (!verbatim).then(|| task.clone()),
            task,
            role: Some(seat),
            parent: None,
            // A lane id of this daemon means nothing on the peer, and the peer's reports come back here.
            starter: None,
            target: LaneTarget::Repo {
                repo: plan.origin.clone(),
                base: plan.base.clone(),
                resume: None,
            },
            write,
            budget,
            agent: Some(key),
            key: None,
            label,
            queued_at_ms,
            concurrency: None,
            profile,
            trust,
            thinking,
            approval_mode: request_approval_mode,
            // A placed lane's approvals stay on the machine that runs it, not in this chat's journal.
            approval_target: None,
            priority,
            // The model the spawn named, absent when it named none; the route itself travels in
            // `chain`. The row's model is this daemon's resolution of the seat and would
            // collapse a placed lane's route to one row.
            model,
            model_grants,
            role_routes,
            chain,
            delegable,
            delegation,
            gate_handoff,
            result_check,
            tools,
            width,
            width_cap,
            reviewers,
            context,
            isolated: true,
            shared: false,
            revive: None,
            review_head,
            // A file is local to the placer, which appends the report in `finish`; only a session travels.
            report_to: report_to.filter(|target| !is_report_file(target)),
            experiment: tags.experiment,
            arm: tags.arm,
            plan: tags.plan,
            trigger: self.orch.borrow().trigger(&lane),
            // The caller's directory is a path of this machine; the mirror row here keeps it.
            hub_cwd: None,
        };
        let saved = PlacedStart {
            request: wire,
            checkout: plan.checkout,
            home: self.run_here.borrow().get(&lane).map(run_here::home_of),
        };
        let (concurrency, group) = self.group_slots(concurrency, revive.is_some()).unzip();
        // Saved before the mirror starts, which may wait for a slot with nothing sent.
        self.store_queued(
            &lane,
            &Queued { group, start: QueuedStart::Placed(Box::new(saved.clone())) },
        );
        let on_disk = lane_files::written();
        let launch = Launch { saved, ssh: Some(plan.machine.ssh) };
        let mirror = Rc::clone(self).mirror(lane.clone(), Some(launch), concurrency, mail);
        crate::slow_step::spawn_named("remote_mirror_start", async move {
            on_disk.await;
            mirror.await;
        });
        Ok(())
    }

    /// The runtime state every running lane has: its live entry, which `follow` waits on and
    /// `cancel` trips, and its counts.
    fn adopt_remote(&self, lane: &str) {
        let (report, _) = watch::channel::<Option<LaneReport>>(None);
        self.live.borrow_mut().insert(
            lane.to_owned(),
            Live {
                cancel: CancellationToken::new(),
                chat: None,
                pending: Vec::new(),
                steer_host: None,
                report,
                held: false,
                hold: None,
                step: None,
            },
        );
        self.counts
            .borrow_mut()
            .insert(lane.to_owned(), Counts::default());
    }

    /// Start the task again for every mirrored lane this daemon held when it stopped: the machine
    /// keeps the lane, so the row only needs asking. A lane whose spawn the machine never
    /// acknowledged repeats its stored spawn, which finds that lane under its key. One with no
    /// stored spawn sent nothing: it starts from its queued start, and is ended, telling its parent
    /// (`end_unsent`), when none was saved, it was written off or the daemon starts no work. A lane
    /// that ended here while its cancel was still unanswered gets the cancel again. A stored
    /// cancel is taken up from its record, with or without a row.
    pub fn reattach_remote(self: &Rc<Self>) {
        let resumed = self.resume_cancels();
        let lanes: Vec<(String, Remote)> = self
            .orch
            .borrow()
            .roster()
            .into_iter()
            .filter_map(|lane| {
                let remote = lane.remote.clone()?;
                // A lost lane whose late result is recorded has nothing more to ask its machine: a restart
                // must not deliver the result again.
                let wanted = lane.state == LaneState::Running
                    || (remote.row.link.is_lost() && remote.row.late.is_none())
                    || (lane.state == LaneState::Cancelled
                        && !remote.ended
                        && (remote.row.lane.is_some() || self.load_spawn(&lane.id).is_some()));
                wanted.then(|| (lane.id.clone(), remote))
            })
            .collect();
        for (lane, remote) in lanes {
            let running = self
                .orch
                .borrow()
                .lane(&lane)
                .is_some_and(|row| row.state == LaneState::Running);
            let cancelled_here = self
                .orch
                .borrow()
                .lane(&lane)
                .is_some_and(|row| row.state == LaneState::Cancelled);
            let unanswered = remote.row.lane.is_none() && self.load_spawn(&lane).is_some();
            if cancelled_here && (remote.row.lane.is_some() || unanswered) && !remote.ended {
                // A local cancel ended the lane before its machine answered: send the cancel again.
                // A lane written off as lost ended `Failed` and was never cancelled, so it is not sent one.
                if !resumed.contains(&lane) {
                    self.cancel_remote(&lane);
                }
                continue;
            }
            let never_sent = running && remote.row.lane.is_none() && !unanswered;
            let start = never_sent
                .then(|| self.load_queued(&lane))
                .flatten()
                .filter(|_| {
                    !remote.row.link.is_lost()
                        && !paused(&self.daemon_dir)
                        && !frank_settings::safe::active()
                        && self.disk_floor_short().is_none()
                })
                .and_then(|queued| match queued.start {
                    QueuedStart::Placed(saved) => {
                        self.keep_home(&lane, &remote, &saved, queued.group);
                        Some(Launch { saved: *saved, ssh: None })
                    }
                    QueuedStart::Local(_) | QueuedStart::Waiting(_) => None,
                });
            if never_sent && start.is_none() {
                self.end_unsent(&lane, &remote);
                continue;
            }
            let mail = self.row_mail(&lane, &remote.source);
            if running {
                self.adopt_remote(&lane);
            }
            let concurrency = running.then(|| self.queued_group(&lane)).flatten();
            crate::slow_step::spawn_named("remote_mirror_reattach", Rc::clone(self).mirror(lane, start, concurrency, mail));
        }
    }

    async fn mirror(
        self: Rc<Self>,
        lane: String,
        // The spawn not sent yet; `None` for a reattached lane that already sent it.
        start: Option<Launch>,
        concurrency: Option<Arc<group_slots::GroupSlots>>,
        mail: Option<LaneMail>,
    ) {
        let grace = Duration::from_secs(self.settings.get::<RemoteSettings>().unreachable_grace);
        let cancel = self
            .live
            .borrow()
            .get(&lane)
            .map(|live| live.cancel.clone())
            .unwrap_or_default();
        // The permit of the spawner's group, held while the lane runs.
        let mut permit = match concurrency {
            Some(slots) => match self.group_permit(&lane, slots, &cancel).await {
                Ok(Some(permit)) => Some(permit),
                Ok(None) => {
                    self.finish_cancelled(&lane, mail.as_ref()).await;
                    return;
                }
                Err(error) => {
                    self.finish(
                        &lane,
                        LaneOutcome::Failed(format!("{error:#}")),
                        None,
                        mail.as_ref(),
                        true,
                    )
                    .await;
                    return;
                }
            },
            None => None,
        };
        loop {
            let Some(mut remote) = self.remote_of(&lane) else {
                return;
            };
            let running = self
                .orch
                .borrow()
                .lane(&lane)
                .is_some_and(|row| row.state == LaneState::Running);
            if !running {
                drop(permit.take());
            }
            if !running && !remote.row.link.is_lost() {
                self.finish_cancelled(&lane, mail.as_ref()).await;
                return;
            }
            let before = remote.clone();
            let step = if remote.row.lane.is_none() {
                match start.as_ref() {
                    Some(launch) => self.start_remote(&lane, &mut remote, launch).await,
                    None => match self.load_spawn(&lane) {
                        Some(request) => self.send_spawn(&lane, &mut remote, &request).await,
                        None => Step::Done,
                    },
                }
            } else {
                self.poll_remote(&lane, &mut remote, mail.as_ref()).await
            };
            let step = match step {
                Step::RunHere(why) => {
                    if self.run_here(&lane, &why) {
                        return;
                    }
                    Step::Settle(LaneOutcome::Failed(why))
                }
                other => other,
            };
            match step {
                // Taken above.
                Step::RunHere(_) => return,
                Step::Done => {
                    if remote != before {
                        self.write_remote(&lane, &remote);
                    }
                    return;
                }
                Step::Settle(outcome) => {
                    remote.row.link = self.stored_link(&lane, &remote.row.link);
                    if remote != before {
                        self.write_remote(&lane, &remote);
                    }
                    self.finish(&lane, outcome, None, mail.as_ref(), true).await;
                    return;
                }
                Step::Cancelled => {
                    self.finish_cancelled(&lane, mail.as_ref()).await;
                    return;
                }
                Step::Probe(probe) => {
                    let now = now_ms();
                    let accepted = before.row.lane.is_none() && remote.row.lane.is_some();
                    let stored = self.stored_link(&lane, &remote.row.link);
                    let was_lost = stored.is_lost();
                    remote.row.link = stored.after(&probe, now, grace);
                    if remote != before {
                        self.write_remote(&lane, &remote);
                    }
                    // The machine accepted the spawn of a lane this daemon no longer runs: ask it
                    // to stop, by the answer's id, as a retired lane has no row.
                    if accepted
                        && self
                            .orch
                            .borrow()
                            .lane(&lane)
                            .is_none_or(|row| row.state != LaneState::Running)
                    {
                        self.cancel_peer(&lane, &remote);
                    }
                    if remote.row.link.is_lost() && !was_lost {
                        let message = match &probe {
                            // No id and no stored spawn: nothing was sent, so no lane runs there.
                            Probe::Failed(error)
                                if remote.row.lane.is_none() && self.load_spawn(&lane).is_none() =>
                            {
                                let why = refusal(Some(ErrorCode::BaseMissing), error);
                                if self.run_here(&lane, &why) {
                                    return;
                                }
                                why
                            }
                            _ => {
                                let head = self
                                    .orch
                                    .borrow()
                                    .lane(&lane)
                                    .and_then(|row| row.head.clone())
                                    .unwrap_or_else(|| "none".to_owned());
                                format!(
                                    "unreachable: {} did not answer for {}s; lane {} is left running there; last head {head}",
                                    remote.row.machine,
                                    grace.as_secs(),
                                    remote.row.lane.as_deref().unwrap_or("(not started)"),
                                )
                            }
                        };
                        self.finish(
                            &lane,
                            LaneOutcome::Failed(message),
                            None,
                            mail.as_ref(),
                            false,
                        )
                        .await;
                        drop(permit.take());
                    }
                    let wait = remote.row.link.next_probe(now, grace);
                    tokio::select! {
                        () = tokio::time::sleep(wait) => {}
                        () = cancel.cancelled() => {
                            self.finish_cancelled(&lane, mail.as_ref()).await;
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Make the base available to the machine and ask it for the lane. A transport failure on the
    /// spawn itself repeats the spawn under the same key, which the machine answers with the lane
    /// it already started if the first one landed. The request is stored before it is sent, so a
    /// cancel or a restart can repeat it; a lane cancelled during the push is sent nothing.
    async fn start_remote(&self, lane: &str, remote: &mut Remote, start: &Launch) -> Step {
        // A stored request means the base was already pushed and the spawn may have reached the peer:
        // pushing again and failing that push would settle the lane Failed and orphan the peer's lane.
        if let Some(request) = self.load_spawn(lane) {
            return self.send_spawn(lane, remote, &request).await;
        }
        // Written off with nothing sent: the lane already ended Failed, so it must not start later.
        if remote.row.link.is_lost() {
            return Step::Done;
        }
        let machine = remote.row.machine.clone();
        let base = remote.row.base.clone();
        let ssh = match &start.ssh {
            Some(ssh) => ssh.clone(),
            None => match self.machine_ssh(&machine).await {
                Ok(ssh) => ssh,
                Err(error) => {
                    return Step::RunHere(refusal(
                        Some(ErrorCode::MachineUnknown),
                        &format!("could not push {base} to {machine}: {error}"),
                    ));
                }
            },
        };
        // The peer may have remapped the repository while this lane waited for a slot. Read the
        // live checkout under the frozen target repo's origin and push the base there; the brief
        // paths are repository-root-relative, so the request itself needs no checkout rewrite.
        let repo = match &start.saved.request.target {
            LaneTarget::Repo { repo, .. } => repo.clone(),
            _ => {
                return Step::Settle(LaneOutcome::Failed(format!(
                    "placed spawn for {machine} has no repository target"
                )));
            }
        };
        let checkout = match self.ask(&machine, checkout_op(&repo, Vec::new())).await {
            Ok(ServerMsg::Checkout { path, .. }) => path,
            Ok(other) => {
                return Step::Probe(Probe::Failed(format!(
                    "could not read {machine}'s checkout before pushing {base}: unexpected checkout reply {other:?}"
                )));
            }
            // The machine answered with a refusal (e.g. RepoUnmapped after a remap): nothing is
            // on the machine for this lane, so fall back like any other answered refusal.
            Err(CallError::Refused { code, message }) => {
                return Step::RunHere(refusal(code, &message));
            }
            Err(error) => {
                return Step::Probe(Probe::Failed(format!(
                    "could not read {machine}'s checkout before pushing {base}: {error}"
                )));
            }
        };
        let push = {
            let source = remote.source.clone();
            let checkout = checkout.clone();
            let base = base.clone();
            let stall = self.fetch_timeout();
            tokio::task::spawn_blocking(move || {
                git_peer::push_base(&source, &ssh, &checkout, &base, stall)
            })
            .await
            .unwrap_or_else(|error| Err(git_peer::PushError::Refused(error.to_string())))
        };
        // The lane may have been written off while the push ran: it is sent nothing. A missing row
        // counts as written off: only a settled lane leaves the roster.
        if self.remote_of(lane).is_none_or(|stored| stored.row.link.is_lost()) {
            return Step::Done;
        }
        if let Err(error) = push {
            let (git_peer::PushError::Transport(why) | git_peer::PushError::Refused(why)) = &error;
            let text = format!("could not push {base} to {machine}: {why}");
            // A failed connection is a failed probe: the mirror backs off and starts again.
            return match error {
                git_peer::PushError::Transport(_) => Step::Probe(Probe::Failed(text)),
                git_peer::PushError::Refused(_) => Step::RunHere(refusal(Some(ErrorCode::BaseMissing), &text)),
            };
        }
        if self.cancelled_here(lane) {
            return Step::Cancelled;
        }
        // A model the lane was moved to while it waited replaces the one the saved request names.
        let mut request = start.saved.request.clone();
        self.take_move(lane, &mut request.model, &mut request.chain, &mut request.thinking);
        if let Err(error) = self.store_spawn(lane, &request) {
            return Step::Settle(LaneOutcome::Failed(format!(
                "could not store the spawn for {machine}, so nothing was sent: {error}"
            )));
        }
        // A refusal of this first send is proof the machine holds no lane. A repeat's is not: the
        // first may have landed, so the load above settles it as it is.
        match self.send_spawn(lane, remote, &request).await {
            Step::Settle(LaneOutcome::Failed(error)) if is_refusal(&error) => Step::RunHere(error),
            step => step,
        }
    }

    async fn poll_remote(self: &Rc<Self>, lane: &str, remote: &mut Remote, mail: Option<&LaneMail>) -> Step {
        let Some(remote_lane) = remote.row.lane.clone() else {
            return Step::Done;
        };
        let machine = remote.row.machine.clone();
        // One lane, not the roster: this runs every poll for every placed lane. The machine answers
        // from its roster row, or from its archive once the lane is retired.
        let found = match self
            .ask(
                &machine,
                Op::Lanes(frank_rpc::commands::lanes::Lanes {
                    lane: Some(remote_lane.clone()),
                    running_or_under: None,
                }),
            )
            .await
        {
            Ok(ServerMsg::Lanes { lanes, .. }) => {
                lanes.into_iter().find(|row| row.lane == remote_lane)
            }
            Ok(other) => {
                return Step::Probe(Probe::Failed(format!("unexpected lanes reply {other:?}")));
            }
            Err(error) => return Step::Probe(Probe::Failed(error.to_string())),
        };
        let Some(row) = found else {
            remote.ended = true;
            remote.gone = true;
            self.write_remote(lane, remote);
            // The machine answered and no longer holds the lane, so nothing more will arrive for it:
            // its row is no longer pinned for a late result.
            return if remote.row.link.is_lost() {
                Step::Done
            } else {
                Step::Settle(LaneOutcome::Failed(format!(
                    "lane {remote_lane} is no longer on {machine}"
                )))
            };
        };
        self.absorb(lane, &row, remote.carried);
        if let Some(mail) = mail {
            self.relay_root_mail(lane, &machine, &remote_lane, mail, false).await;
        }
        let Some(outcome) = outcome_of(&row) else {
            // The copy follows the lane as it works. A failed copy is said here, not taken as the
            // link failing: this poll was answered, and the next poll copies what is still missing.
            if row.transcript.is_some()
                && let Err(error) = self.sync_transcript(lane, remote, &row, true).await
            {
                eprintln!(
                    "frank-daemon: lane {lane} transcript not copied from {}: {error}",
                    remote.row.machine
                );
            }
            return Step::Probe(Probe::Answered);
        };
        // A placed lane whose spawn named no model walks the chain its placer sent on the machine
        // that runs it, so that machine revives it on the chain's next row when the whole chain
        // fails. Follow the revive while this lane still runs here: the parent waits on the
        // work, as it does for a revive here, and a lane cancelled in the meantime sends its cancel
        // to the lane the machine names, which is this one until the next poll. The roster is asked
        // because a revive is found by the `revived_from` it carries, and the machine starts it as
        // the lane settles, which can be just after this poll's copy.
        if matches!(outcome, LaneOutcome::Failed(_)) && self.is_running(lane) {
            // A lane its machine holds for a revive on its own schedule (a capacity hold, a pause, a
            // queued revive) is followed for as long as the machine holds it, one roster read a poll.
            // Any other failure gets the asks a revive admitted at once needs, then ends.
            let waiting = revive::is_waiting_on_outage(row.error.as_deref(), &row.action);
            let asks = if waiting { 1 } else { REVIVE_ASKS };
            let next = match self.revived_on(&machine, &remote_lane, asks).await {
                Ok(next) => next,
                Err(step) => return step,
            };
            if let Some(next) = next {
                // The settled leg's totals and price are on the row already (`absorb` above, with the
                // legs before it): from here the revive's running total is added to those, on every replace.
                let carried = self.orch.borrow().lane(lane).map_or_else(CarriedTotals::default, |held| {
                    CarriedTotals {
                        tokens: held.tokens.unwrap_or(0),
                        split: TokenSplit::from_counts(
                            held.input_tokens,
                            held.output_tokens,
                            held.cached_tokens,
                        ),
                        cost_micros: held.cost_micros.unwrap_or(0),
                    }
                });
                switch_to_revive(remote, next.lane.clone(), carried);
                self.write_remote(lane, remote);
                self.absorb(lane, &next, remote.carried);
                return Step::Probe(Probe::Answered);
            }
            if waiting {
                // A credit pause is followed as long as the credit is out, as a lane here waits on it. Any
                // other wait is followed for `remote.followWaitSecs` from when this mirror first saw it, and
                // then this mirror settles the lane failed.
                let now = now_ms();
                let since = match remote.waiting_since_ms {
                    Some(since) => since,
                    None => {
                        remote.waiting_since_ms = Some(now);
                        self.write_remote(lane, remote);
                        now
                    }
                };
                let bound = self.settings.get::<RemoteSettings>().follow_wait_secs;
                if revive::is_credit_wait(row.error.as_deref())
                    || !revive::follow_expired(since, now, bound)
                {
                    return Step::Probe(Probe::Answered);
                }
            }
        }
        remote.waiting_since_ms = None;
        // A lane that has ended is not polled again: the machine is told so, and what is left comes home.
        if let Some(mail) = mail {
            self.relay_root_mail(lane, &machine, &remote_lane, mail, true).await;
        }
        remote.ended = true;
        self.write_remote(lane, remote);
        let unpushed = match self.collect(lane, remote, &row).await {
            Ok(unpushed) => unpushed,
            Err(Collect::Retry(error)) => return Step::Probe(Probe::Failed(error)),
            Err(Collect::Unfetched(message)) => {
                return self
                    .conclude(lane, remote, &row, LaneOutcome::Failed(message), mail)
                    .await;
            }
        };
        let step = self.conclude(lane, remote, &row, outcome, mail).await;
        // After the settle, which clears a completed lane's error. As in turn.rs, a lane that ended any
        // other way keeps the reason it ended.
        if let Some(line) = unpushed
            && self.orch.borrow().lane(lane).is_some_and(|row| row.state == LaneState::Completed)
        {
            self.orch.borrow_mut().set_error_full(lane, line);
        }
        step
    }

    /// The lane the machine started as a revive of `lane`, when one is on its roster. A machine
    /// revives a lane it ran on a provider failure, and a placed lane's parent follows that revive
    /// as it follows one here. `Err` is the probe failure the caller reports.
    async fn revived_on(
        &self,
        machine: &str,
        lane: &str,
        asks: u32,
    ) -> Result<Option<LaneRow>, Step> {
        for ask in 1..=asks {
            let rows = match self
                .ask(
                    machine,
                    Op::Lanes(frank_rpc::commands::lanes::Lanes { lane: None, running_or_under: None }),
                )
                .await
            {
                Ok(ServerMsg::Lanes { lanes, .. }) => lanes,
                Ok(other) => {
                    return Err(Step::Probe(Probe::Failed(format!(
                        "unexpected lanes reply {other:?}"
                    ))));
                }
                Err(error) => return Err(Step::Probe(Probe::Failed(error.to_string()))),
            };
            if let Some(next) = rows
                .into_iter()
                .find(|row| row.revived_from.as_deref() == Some(lane))
            {
                return Ok(Some(next));
            }
            if ask < asks {
                tokio::time::sleep(REVIVE_ASK_GAP).await;
            }
        }
        Ok(None)
    }

    /// Copy what the machine's row says about progress onto the mirror.
    fn absorb(&self, lane: &str, row: &LaneRow, carried: CarriedTotals) {
        if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
            counts.turns = row.turns.unwrap_or(counts.turns);
            counts.tools = row.tools.unwrap_or(counts.tools);
            counts.last_tool = row.last_tool.clone().or(counts.last_tool.take());
            // Settled: absent `data` means yield cleared/never landed, so drop held copy.
            counts.data = (outcome_of(row).is_none() || row.data.is_some())
                .then(|| row.data.clone().or_else(|| counts.data.take()))
                .unwrap_or_default();
            counts.last_event_at = counts.last_event_at.max(row.last_event_at);
            counts.provider_wait = row.wait_reason.clone();
            counts.peer_activity = row.activity.clone();
            counts.peer_inflight_since = row.inflight_since;
            counts.peer_tool_since = row.tool_since;
            counts.peer_active_tool = row.active_tool.clone();
            counts.peer_stalled = row.stalled;
            counts.peer_own_stalled = row.own_stalled;
        }
        let mut orch = self.orch.borrow_mut();
        if let Some(model) = &row.model
            && orch.lane(lane).and_then(|lane| lane.model.as_ref()) != Some(model)
        {
            orch.set_model(lane, model.clone());
        }
        if let Some(thinking) = &row.thinking
            && orch.lane(lane).and_then(|lane| lane.thinking.as_ref()) != Some(thinking)
        {
            orch.set_thinking(lane, Some(thinking.clone()));
        }
        if let Some(tokens) = row.tokens {
            let split =
                TokenSplit::from_counts(row.input_tokens, row.output_tokens, row.cached_tokens);
            let (tokens, split) = carried.add(tokens, split);
            orch.set_totals(lane, tokens, split);
        }
        // The peer's price is its running total, so the legs before it are added back the way they are
        // for tokens: a running placed lane's spend counts against its ancestors' caps while it runs.
        if let Some(cost) = row.cost_micros {
            orch.set_cost(lane, carried.cost_micros.saturating_add(cost));
        }
        if let Some(head) = &row.head
            && orch.lane(lane).and_then(|lane| lane.head.as_ref()) != Some(head)
        {
            orch.set_head(lane, row.branch.clone(), head.clone());
        }
    }

    /// The machine's checkout of the repository the lane was started from.
    async fn checkout_of(&self, remote: &Remote) -> Result<PathBuf, String> {
        let source = remote.source.clone();
        let origin = tokio::task::spawn_blocking(move || git_peer::origin(&source))
            .await
            .map_err(|error| error.to_string())??;
        match self
            .ask(
                &remote.row.machine,
                Op::Checkout(frank_rpc::commands::checkout::Checkout {
                    repo: origin,
                    models: Vec::new(),
                }),
            )
            .await
        {
            Ok(ServerMsg::Checkout { path, .. }) => Ok(path),
            Ok(other) => Err(format!("unexpected checkout reply {other:?}")),
            Err(error) => Err(error.to_string()),
        }
    }

    /// The ssh destination of `machine` from the live settings. When they cannot be loaded, the last
    /// generation that loaded answers, so a finished lane is still fetched from its machine.
    async fn machine_ssh(&self, machine: &str) -> Result<String, String> {
        let generation = match self.live_generation().await {
            Ok(generation) => generation,
            Err(error) => {
                eprintln!(
                    "frank-daemon: ssh destination of machine {machine} read from the last loaded settings: {error}"
                );
                self.cached_held_generation()
            }
        };
        generation
            .setup
            .global_only
            .settings
            .get::<MachinesSettings>()
            .get(machine)
            .map(|row| row.ssh)
            .ok_or_else(|| format!("machine {machine} is no longer configured"))
    }

    /// Fetch commit `commit` of the lane's checkout to `refs/remotes/<machine>/lane/<id>` and return
    /// that ref and the commit it now names.
    async fn fetch_remote(
        &self,
        remote: &Remote,
        commit: &str,
    ) -> Result<(String, String), String> {
        let remote_lane = remote
            .row
            .lane
            .clone()
            .ok_or_else(|| "the machine has not accepted the lane yet".to_owned())?;
        let checkout = self.checkout_of(remote).await?;
        let ssh = self.machine_ssh(&remote.row.machine).await?;
        let source = remote.source.clone();
        let reference = git_peer::lane_ref(&remote.row.machine, &remote_lane);
        let commit = commit.to_owned();
        let into = reference.clone();
        let stall = self.fetch_timeout();
        let head = tokio::task::spawn_blocking(move || {
            git_peer::fetch_commit(&source, &ssh, &checkout, &commit, &into, stall)
        })
        .await
        .map_err(|error| error.to_string())??;
        Ok((reference, head))
    }

    /// [`Self::fetch_remote`], sent again after each backoff up to [`FETCH_ATTEMPTS`] times. Returns
    /// the last error.
    async fn fetch_retried(
        &self,
        remote: &Remote,
        commit: &str,
    ) -> Result<(String, String), String> {
        for attempt in 1..FETCH_ATTEMPTS {
            if let Ok(fetched) = self.fetch_remote(remote, commit).await {
                return Ok(fetched);
            }
            tokio::time::sleep(backoff(attempt)).await;
        }
        self.fetch_remote(remote, commit).await
    }

    /// Bring a finished lane home: the commit its machine reported as its head, and its transcript.
    /// Returns the `push failed:` line when that head could not be pushed to origin.
    async fn collect(
        &self,
        lane: &str,
        remote: &mut Remote,
        row: &LaneRow,
    ) -> Result<Option<String>, Collect> {
        let mut unpushed = None;
        // A lane that ended without a session will never gain one, so there is nothing to copy:
        // asking would be refused on every poll until the link grace failed the lane.
        if row.transcript.is_some() {
            self.sync_transcript(lane, remote, row, false)
                .await
                .map_err(Collect::Retry)?;
        }
        if row.branch.is_some()
            && let Some(reported) = &row.head
        {
            let (reference, head) = self.fetch_retried(remote, reported).await.map_err(|error| {
                // The command comes before the error: the row keeps only the first line, clipped.
                Collect::Unfetched(format!(
                    "fetching {reported} from {} failed (recover: frank lane fetch {lane}): {error}",
                    remote.row.machine
                ))
            })?;
            remote.row.fetched = Some(reference);
            // The head is on this machine now: push it to origin as the placed lane's branch, as a local
            // `task.carGated` lane's branch is pushed, so the land car resolves `origin/<branch>`. A push
            // that fails does not fail the hand-in; the error is logged and returned for the lane's row.
            if let Some(peer_lane) = remote.row.lane.clone() {
                let source = remote.source.clone();
                let branch = format!("frank/lane/{peer_lane}");
                let (pushed_head, stall) = (head.clone(), self.fetch_timeout());
                let pushed = tokio::task::spawn_blocking(move || {
                    git_peer::push_fetched_head(&source, &pushed_head, &branch, stall)
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
                if let Err(error) = pushed {
                    eprintln!("frank-daemon: pushing placed lane {lane} head {head} to origin failed: {error}");
                    unpushed = Some(format!("push failed: {}", error.replace(['\r', '\n'], " ")));
                }
            }
            self.orch
                .borrow_mut()
                .set_head(lane, row.branch.clone(), head);
        }
        Ok(unpushed)
    }

    /// Copy the lane's session from its machine into this machine's transcript file, so `frank lane
    /// show`, the panel's agent tree and the lane view read it as a local file, as they read a local
    /// lane's. Each copy takes only the bytes the local file lacks, so a poll moves what the lane
    /// wrote since the last one. `live` is a running lane's poll: a machine that does not name
    /// `journal_after` is left to the copy its lane's end takes whole.
    async fn sync_transcript(
        &self,
        lane: &str,
        remote: &Remote,
        row: &LaneRow,
        live: bool,
    ) -> Result<(), String> {
        let Some(remote_lane) = remote.row.lane.clone() else {
            return Ok(());
        };
        let known = self
            .orch
            .borrow()
            .lane(lane)
            .and_then(|lane| lane.transcript.clone());
        let path = known.unwrap_or_else(|| {
            let name = row
                .transcript
                .as_deref()
                .and_then(Path::file_name)
                .map_or_else(
                    || format!("{}-{remote_lane}.jsonl", remote.row.machine),
                    |name| name.to_string_lossy().into_owned(),
                );
            remote.transcripts.join(name)
        });
        let local = path.clone();
        let after = tokio::task::spawn_blocking(move || local_offset(&local))
            .await
            .map_err(|error| error.to_string())?;
        let op = Op::Journal(frank_rpc::commands::journal::Journal {
            lane: Some(remote_lane),
            after,
        });
        let answer = if live {
            self.ask_if(&remote.row.machine, op, JOURNAL_AFTER)
                .await
                .map_err(|error| error.to_string())?
        } else {
            Some(
                self.ask(&remote.row.machine, op)
                    .await
                    .map_err(|error| error.to_string())?,
            )
        };
        // A machine without `journal_after` answers the whole session on every call, so a live poll
        // skips it and the lane's end takes the one whole copy.
        let Some(answer) = answer else {
            return Ok(());
        };
        let (at, lines) = match answer {
            ServerMsg::Journal { at, lines, .. } => (at, lines),
            other => return Err(format!("unexpected journal reply {other:?}")),
        };
        let local = path.clone();
        tokio::task::spawn_blocking(move || store_transcript(&local, at, &lines))
            .await
            .map_err(|error| error.to_string())??;
        if self
            .orch
            .borrow()
            .lane(lane)
            .and_then(|lane| lane.transcript.as_ref())
            != Some(&path)
        {
            self.orch.borrow_mut().set_transcript(lane, path);
        }
        Ok(())
    }

    /// The lane has ended on the machine. A lane still running here ends with `outcome`: the
    /// machine's, or a failure when its head could not be fetched. A lane already written off as
    /// lost keeps that, and the result is reported as a new message. Either way the report is kept
    /// when the machine says the lane completed or ran out of budget.
    async fn conclude(
        self: &Rc<Self>,
        lane: &str,
        remote: &mut Remote,
        row: &LaneRow,
        outcome: LaneOutcome,
        mail: Option<&LaneMail>,
    ) -> Step {
        let running = self
            .orch
            .borrow()
            .lane(lane)
            .is_some_and(|row| row.state == LaneState::Running);
        // What the machine said, not `outcome`: a finished lane whose head could not be fetched
        // still has its report.
        let completed = matches!(
            outcome_of(row),
            Some(LaneOutcome::Completed | LaneOutcome::Budget(_))
        );
        if running {
            if let Some(tokens) = row.tokens {
                let split =
                    TokenSplit::from_counts(row.input_tokens, row.output_tokens, row.cached_tokens);
                let (tokens, split) = remote.carried.add(tokens, split);
                // The price came in with this row at `absorb`; only the totals replace here.
                self.orch.borrow_mut().set_totals(lane, tokens, split);
            }
            let transcript = self
                .orch
                .borrow()
                .lane(lane)
                .and_then(|row| row.transcript.clone());
            let (session_text, session_calls) = if let Some(path) = transcript {
                let line = row.report.clone();
                let start = row.start;
                let settled_at = row.settled_at;
                match tokio::task::spawn_blocking(move || {
                    super::read_settled(path, completed, line, start, settled_at)
                })
                    .await
                {
                    Ok(read) => read,
                    Err(error) => {
                        eprintln!("frank-daemon: lane {lane} session read panicked: {error}");
                        (None, Vec::new())
                    }
                }
            } else {
                (None, Vec::new())
            };
            if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
                if !session_calls.is_empty() {
                    counts.calls = session_calls;
                } else if !row.calls.is_empty() {
                    counts.calls = row.calls.clone();
                }
            }
            let output = completed
                .then(|| session_text.or_else(|| row.report.clone()))
                .flatten();
            remote.row.link = RemoteLink::Live;
            self.write_remote(lane, remote);
            self.finish_arrived(lane, outcome, output, mail, true, running).await;
            return Step::Done;
        }
        // A poll that was in flight when a cancel settled the lane: the machine's answer does not change
        // that, so the lane ends with the cancel's reason.
        if !remote.row.link.is_lost() && self.cancelled_here(lane) {
            self.write_remote(lane, remote);
            self.finish_cancelled(lane, mail).await;
            return Step::Done;
        }
        // A late result is delivered once: a restart re-polls a recorded row, and must not send it again.
        if remote.row.late.is_some() {
            return Step::Done;
        }
        let state = row.state.as_str().to_owned();
        let fetched = remote
            .row
            .fetched
            .as_deref()
            .map_or(String::new(), |reference| {
                format!(", fetched to {reference}")
            });
        // The far lane's report is the result its parent needs: the same text `finish` hands a
        // running lane's parent, read from the copy `collect` just brought home.
        let reason = row.error.as_deref().filter(|_| row.state != LaneState::Completed);
        let notice = format!(
            "Lane {lane} on {} finished after it was marked unreachable: {state}{}{}{fetched}.",
            remote.row.machine,
            reason.map_or(String::new(), |reason| format!(": {reason}")),
            row.head
                .as_deref()
                .map_or(String::new(), |head| format!(", head {head}")),
        );
        // A head this poll could not fetch reaches here as a failed outcome: the copy never ran, so
        // the notice names the failure itself. A failed row whose own reason is that outcome is not a
        // fetch failure.
        let fetch_note = match &outcome {
            LaneOutcome::Failed(message)
                if row.state != LaneState::Failed
                    || message.as_str() != row.error.as_deref().unwrap_or("failed") =>
            {
                Some(format!("The result could not be fetched: {message}"))
            }
            _ => None,
        };
        let notice = match &fetch_note {
            Some(note) => format!("{notice} {note}"),
            None => notice,
        };
        // The cause the late record keeps: the reason the machine gave, then the fetch failure.
        let cause = reason
            .map(str::to_owned)
            .into_iter()
            .chain(fetch_note)
            .collect::<Vec<String>>()
            .join("; ");
        let cause = (!cause.is_empty()).then_some(cause);
        let transcript = self
            .orch
            .borrow()
            .lane(lane)
            .and_then(|row| row.transcript.clone());
        let report = match transcript {
            Some(path) if completed => {
                let line = row.report.clone();
                let start = row.start;
                let settled_at = row.settled_at;
                tokio::task::spawn_blocking(move || {
                    super::read_settled(path, true, line, start, settled_at)
                })
                    .await
                    .ok()
                    .and_then(|(text, _)| text)
            }
            _ => None,
        }
        .or_else(|| row.report.clone().filter(|_| completed));
        let message = match &report {
            Some(report) => format!("{notice}\n\n{report}"),
            None => notice.clone(),
        };
        remote.row.late = Some(Late {
            state,
            head: row.head.clone(),
            at_ms: now_ms(),
            error: cause,
        });
        // Owed before the record that stops a re-poll, with no await between: a daemon that dies
        // during the send posts it at its next start.
        let post = mail.map(|mail| {
            let owed = MailOwed { to: mail.owner.clone(), dir: mail.hub.dir().to_path_buf(), text: message, since_ms: now_ms() };
            (mail, owed)
        });
        if let Some((_, owed)) = &post {
            self.orch.borrow_mut().owe_mail(lane, owed.clone());
        }
        self.write_remote(lane, remote);
        // A review that arrives after the write-off still passed or failed its head.
        self.record_mirrored_review(lane).await;
        self.record_job_labels(lane, None);
        if let Some((mail, owed)) = post {
            // The parent's wait ended when the write-off finished this lane, and `park` closed the
            // lane's row. Its far result is the one message it still owes, so the row opens for that.
            let sent = send_from_closed(Arc::clone(&mail.hub), mail.agent.clone(), owed.to.clone(), owed.text.clone(), lane.to_owned()).await;
            if sent && self.orch.borrow().lane(lane).is_some_and(|row| row.mail_owed.as_ref() == Some(&owed)) {
                self.orch.borrow_mut().mail_sent(lane);
            }
        }
        eprintln!("frank-daemon: {notice}");
        Step::Done
    }

    /// End the mirror's lane and tell whoever waits on it, as a local lane's task does.
    async fn finish(
        self: &Rc<Self>,
        lane: &str,
        outcome: LaneOutcome,
        output: Option<String>,
        mail: Option<&LaneMail>,
        close: bool,
    ) {
        let running = self.is_running(lane);
        self.finish_arrived(lane, outcome, output, mail, close, running).await;
    }

    /// [`Self::finish`] for a result read across awaits. `running` says the row was running when the
    /// machine's result arrived: this settle then owes `output` to its readers, whatever a cancel does
    /// to the row during those awaits.
    async fn finish_arrived(
        self: &Rc<Self>,
        lane: &str,
        outcome: LaneOutcome,
        output: Option<String>,
        mail: Option<&LaneMail>,
        close: bool,
        running: bool,
    ) {
        // The same step a local settle takes (turn.rs): it closes the lane's pool unit and posts the
        // inbox item a stop owes. It runs before the row settles, so a daemon that dies here settles
        // the lane again at its next start, and a unit already closed is left alone.
        let label = self.orch.borrow().lane(lane).and_then(|row| row.label.clone()).unwrap_or_default();
        let report = output.as_deref().filter(|_| running);
        crate::lanes::refill::settle_inbox(self, lane, &label, &outcome, None, report, false).await;
        // The report this settle mails, with the same routine suppression as post_report: a machine lane a
        // schedule fired records last_lane too. The row carries it until it is sent.
        let post = mail.and_then(|mail| {
            let text = output.as_deref().filter(|text| running && mail.post_report && !self.routine_suppressed(lane, text))?;
            Some((mail, self.report_recipient(lane, mail), text))
        });
        if let Some((mail, to, text)) = &post {
            let owed = MailOwed { to: to.clone(), dir: mail.hub.dir().to_path_buf(), text: (*text).to_owned(), since_ms: now_ms() };
            self.orch.borrow_mut().owe_mail(lane, owed);
        }
        // The `--report-to` file names the hub ids, as a local lane's line does.
        if let (Some(mail), Some(text)) = (mail, &output) {
            let line = ReportLine::Post { from: mail.agent.clone(), to: self.report_recipient(lane, mail), text: text.clone() };
            self.orch.borrow_mut().set_report_line(lane, line);
        }
        self.orch
            .borrow_mut()
            .settle(lane, outcome, output.as_deref());
        self.forget_queued(lane);
        // Before the report goes out, as turn.rs does, so whoever reads the report finds the review.
        if running {
            self.record_mirrored_review(lane).await;
        }
        self.record_job_labels(lane, None);
        if running
            && let Some(text) = output.as_deref().filter(|text| !text.trim().is_empty())
        {
            if let Some(file) = self.settle_report(lane, Some(text)).await {
                crate::slow_step::spawn_named("remote_save_report", crate::lanes::report_file::save_report(file));
            }
        }
        self.forget_retired();
        if let Some(mail) = mail {
            if let Some((_, to, text)) = &post
                && send_report_off_loop(&mail.hub, &mail.agent, to, text, lane).await
            {
                self.orch.borrow_mut().mail_sent(lane);
            }
            if close {
                mail.hub.close_agent(&mail.agent);
            }
        }
        if let Ok(mut report) = self.ended_report(lane)
            && let Some(live) = self.live.borrow().get(lane)
        {
            if output.is_some() {
                report.output = output.clone();
            }
            live.report.send_replace(Some(report));
        }
        if let Some(counts) = self.counts.borrow_mut().get_mut(lane) {
            counts.calls.clear();
            counts.calls.shrink_to_fit();
        }
        self.orch.borrow_mut().set_hold(lane, false);
        let ended = self.live.borrow_mut().remove(lane);
        if let Some(live) = ended {
            self.release_lane_host(&live);
        }
        self.run_here.borrow_mut().remove(lane);
        crate::inbox::reconcile_lane(self, lane).await;
    }

    /// Records a mirrored lane's settle state, and a mirrored reviewer lane's review here, which queues a
    /// passed head: the machine that ran it may hold no queue. It awaits the archive write only, in this
    /// lane's own mirror task; the queue scripts run on their own thread.
    async fn record_mirrored_review(&self, lane: &str) {
        let Some((seat, state)) = self
            .orch
            .borrow()
            .lane(lane)
            .map(|row| (row.seat.clone(), row.state))
        else {
            return;
        };
        let search = self
            .settings
            .get::<frank_settings::session_search::SessionSearchSettings>()
            .clone();
        let lanes = self.settings.get::<LanesSettings>().clone();
        crate::lanes::settle::record_settle_state(
            &self.orch,
            self.agent_dir.clone(),
            search.clone(),
            lane.to_owned(),
            state,
            lanes.clone(),
        )
        .await;
        if seat != lanes.review_seat {
            return;
        }
        crate::lanes::settle::record_settle_review(
            &self.orch,
            self.agent_dir.clone(),
            search,
            lane.to_owned(),
            state,
        )
        .await;
    }

    /// Whether a cancel settled `lane` here.
    fn cancelled_here(&self, lane: &str) -> bool {
        self.orch
            .borrow()
            .lane(lane)
            .is_some_and(|row| row.state == LaneState::Cancelled)
    }

    /// Ends a lane a cancel settled here, when its mirror stops without a machine result. `finish` sends
    /// the report the parent's `task wait` reads: without it that wait blocks until the parent is cancelled.
    async fn finish_cancelled(self: &Rc<Self>, lane: &str, mail: Option<&LaneMail>) {
        if self.cancelled_here(lane) {
            if let Some(mail) = mail
                && let Some(remote) = self.remote_of(lane).filter(|remote| !remote.ended)
                && let Some(remote_lane) = &remote.row.lane
            {
                let read = self.relay_root_mail(lane, &remote.row.machine, remote_lane, mail, true);
                if tokio::time::timeout(Duration::from_secs(LAST_MAIL_WAIT_SECS), read).await.is_err() {
                    eprintln!("frank-daemon: lane {lane} root mail not read before its cancel");
                }
            }
            self.finish(
                lane,
                LaneOutcome::Cancelled(self.cancelled_reason(lane)),
                None,
                mail,
                true,
            )
            .await;
        }
    }

    /// The mail of a lane this daemon holds only as a row, as spawn and resume give it.
    fn row_mail(&self, lane: &str, source: &Path) -> Option<LaneMail> {
        let (seat, model, (agent, parent), report_to) = self
            .orch
            .borrow()
            .lane(lane)
            .map(|row| (row.seat.clone(), row.model.clone(), mail_identity(row), row.report_to.clone()))?;
        // A placed `task` child keeps its hub agent and its parent, so its report goes to the parent, not
        // the root. As resume.rs: its shell carries its lane id but its hub row is its child id,
        // so task_born must hold it for `frank msg root` to speak as it.
        if let Some(agent) = &agent {
            self.task_born.borrow_mut().insert(lane.to_owned(), agent.clone());
        }
        self.mail_for(lane, &seat, model.as_deref(), source, agent, parent, "")
            .map(|mail| Self::report_sink(mail, report_to.as_deref()))
    }

    /// Forward a steer to the machine when `lane` is a mirror; `None` when it is not one. A mirror that
    /// has ended, or else whose machine has not yet accepted its spawn (still starting), is refused here
    /// and the text is not sent or queued. The machine would refuse an ended lane's steer too, but after
    /// the caller was told `sent`, and a `task` write then replays the lane's stored result.
    pub(super) fn forward_send(
        self: &Rc<Self>,
        sender: Option<&str>,
        lane: &str,
        text: &str,
    ) -> Option<Result<(), String>> {
        let remote = self.remote_of(lane)?;
        let machine = remote.row.machine;
        let remote_lane = match remote.row.lane {
            _ if remote.ended => Err(format!(
                "lane {lane} ran on {machine} and has ended, so a message cannot revive it: spawn a new lane with --machine {machine}"
            )),
            None => Err(format!(
                "lane {lane} is still starting on {machine}; the message was not sent, send it once the lane runs"
            )),
            Some(remote_lane) => Ok(remote_lane),
        };
        let remote_lane = match remote_lane {
            Ok(remote_lane) => remote_lane,
            Err(refusal) => {
                self.note_send(lane, text, &Err(refusal.clone()));
                return Some(Err(refusal));
            }
        };
        let runtime = Rc::clone(self);
        let text = text.to_owned();
        let lane = lane.to_owned();
        let sender = sender.map(str::to_owned);
        crate::slow_step::spawn_named("remote_steer_send", async move {
            let op = Op::LaneSend(frank_rpc::commands::lane_send::LaneSend {
                lane: remote_lane.clone(),
                text: text.clone(),
            });
            let sent = match runtime.ask(&machine, op).await {
                Ok(_) => Ok(()),
                Err(error) => {
                    eprintln!(
                        "frank-daemon: steer of {remote_lane} on {machine} not delivered: {error}"
                    );
                    runtime.tell_undelivered(sender.as_deref(), &lane, &machine, &text, &error).await;
                    Err(error.to_string())
                }
            };
            runtime.note_send(&lane, &text, &sent);
        });
        Some(Ok(()))
    }

    /// Mails the sender of a steer the machine did not take: its caller was already told `sent`. The
    /// sender is the lane `sender`, else (no lane sent it) the project's root. Only a refusal proves
    /// the text did not arrive; with no answer it may have.
    async fn tell_undelivered(
        &self,
        sender: Option<&str>,
        lane: &str,
        machine: &str,
        text: &str,
        error: &CallError,
    ) {
        let Some((source, (agent, parent))) = self.orch.borrow().lane(lane).and_then(|row| {
            Some((row.remote.as_ref()?.source.clone(), mail_identity(row)))
        }) else {
            return;
        };
        let (home, _) = match sender {
            Some(sender) => self.mail_home(Some(sender), &source, None),
            None => self.lane_mail_home(lane, parent.as_deref(), &source),
        };
        let Some(hub) = self.hub_for(&home) else {
            return;
        };
        let agent = agent.unwrap_or_else(|| lane.to_owned());
        // A `task`-born sender answers to its child id on the hub, not to its lane id.
        let owner = match sender {
            Some(sender) => self.lane_agent(sender).unwrap_or_else(|| sender.to_owned()),
            None => hub.root(),
        };
        let outcome = match error {
            CallError::Refused { .. } => "was not delivered",
            CallError::Transport(_) | CallError::NoAnswer { .. } => "may not have been delivered",
        };
        let notice = format!(
            "Your message to lane {lane} on {machine} {outcome}: {error}\nMessage: {}",
            text.lines().next().unwrap_or_default()
        );
        send_from_closed(hub, agent, owner, notice, lane.to_owned()).await;
    }

    /// Whether a lane placed here can make its first call on the models it walks, `models` in route order,
    /// read through this daemon's own catalog and accounts as they stand now: an edit to
    /// models.toml or accounts.toml since the daemon started is read, not served from its start generation.
    /// The message is what the placing daemon shows when the answer is no.
    pub(crate) async fn credential_check(&self, models: &[String]) -> Result<(), String> {
        let refused = |error: String| {
            format!(
                "cannot read a credential for the models {} its lane walks: {error}",
                models.join(", ")
            )
        };
        let generation = self.live_generation().await.map_err(refused)?;
        let rows = models
            .iter()
            .map(|model| {
                generation
                    .catalog
                    .find(model)
                    .map_err(|error| {
                        format!(
                            "{error:#}; the model id '{model}' did not resolve to one models.toml row on this machine: add the row to {dir}/models.toml, or pass the id as provider/id when several providers share it; the provider credential comes from {dir}/accounts.toml, from a login stored under the authDir setting (a directory of login files), or from the model row's credential command in {dir}/models.toml",
                            dir = self.agent_dir().display()
                        )
                    })
            })
            .collect::<Result<Vec<_>, String>>()
            .map_err(refused)?;
        // The check probes a relayed row's socket under `relay.connectTimeoutMs`.
        frank_runtime::relay::install_provider(generation.settings());
        frank_archive::accounts::chain_credential(
            &rows,
            &generation.accounts,
            self.agent_dir(),
            generation.disabled_providers(),
        )
        .await
        .map_err(|error| {
            refused(format!(
                "{error:#}; no provider credential for the models {} could be used on this machine: the credential comes from {dir}/accounts.toml, from a login stored under the authDir setting, or from the model row's credential command in {dir}/models.toml, and a provider that is switched off is switched back on with `frank provider`",
                models.join(", "),
                dir = self.agent_dir().display()
            ))
        })
    }

    /// This daemon's checkout of `repo`, answering `Op::Checkout`. The `[repos]` map is read from the
    /// live generation's global settings layer, so a mapping added after this daemon started counts
    /// without a restart; while a settings file does not load, the map last parsed answers.
    pub async fn checkout(&self, repo: &str) -> Result<PathBuf, SpawnFailure> {
        let generation = self
            .live_generation()
            .await
            .map_err(|error| SpawnFailure {
                code: None,
                message: error,
                refused: false,
            })?;
        generation
            .setup
            .global_only
            .settings
            .get::<ReposSettings>()
            .checkout(repo)
            .map(Path::to_path_buf)
            .ok_or_else(|| {
                failure(
                    ErrorCode::RepoUnmapped,
                    format!(
                        "repository {repo} is not mapped on host {}: add it to [repos]",
                        self.host()
                    ),
                )
            })
    }

    /// A lane's session as raw JSONL lines from byte `after` on, with the offset they start at (0 for
    /// the whole session), answering `Op::Journal` for a lane. A lane mirrored from another machine
    /// answers from its local copy, which `sync_transcript` keeps current.
    ///
    /// The file read runs on the blocking pool. A large transcript must not stall the daemon's
    /// one thread, the same reason [`checkout_probe_off_loop`] moves the git forks off it.
    pub async fn journal(
        &self,
        lane: &str,
        after: Option<u64>,
    ) -> Result<(u64, Vec<String>), String> {
        // An archived lane keeps its transcript path, so its session is still readable.
        let row = self
            .orch
            .borrow()
            .lane(lane)
            .cloned()
            .or_else(|| self.orch.borrow().archived(lane))
            .ok_or_else(|| self.missing_lane(lane))?;
        let path = row
            .transcript
            .ok_or_else(|| format!("lane {lane} has no session yet"))?;
        read_transcript_off_loop(path, after).await
    }

    /// Wait until the machine has accepted or refused the lane's spawn, so the wire spawn answers
    /// with the machine's typed refusal instead of a row that is about to fail. A lane this machine
    /// then could not start either is answered with this machine's refusal.
    pub async fn await_started(self: &Rc<Self>, lane: &str) -> Result<LaneRow, SpawnFailure> {
        let timeout = Duration::from_secs(self.settings.get::<RemoteSettings>().start_timeout_secs);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // A lane brought home is in admission again.
            self.admitted(lane).await;
            let row = self
                .row(lane)
                .await
                .ok_or_else(|| SpawnFailure::from(format!("lane {lane} is missing")))?;
            let started = row
                .remote
                .as_ref()
                .is_none_or(|remote| remote.lane.is_some());
            if row.state != LaneState::Running {
                if row.state == LaneState::Failed
                    && let Some(failure) = self.refusals.borrow().home.get(lane)
                {
                    return Err(SpawnFailure {
                        code: failure.code.clone(),
                        message: failure.message.clone(),
                        refused: failure.refused,
                    });
                }
                let message = row
                    .error
                    .clone()
                    .unwrap_or_else(|| "the lane failed".to_owned());
                let (word, rest) = message.split_once(": ").unwrap_or(("", &message));
                return match ErrorCode::from_word(word) {
                    Some(code) => Err(SpawnFailure {
                        code: Some(code),
                        message: rest.to_owned(),
                        refused: false,
                    }),
                    None if !started && row.state == LaneState::Failed => Err(SpawnFailure {
                        code: None,
                        message,
                        refused: false,
                    }),
                    None => Ok(row),
                };
            }
            if started {
                return Ok(row);
            }
            // Queued for its group's permit: nothing was sent yet, and a queued local lane answers at once.
            if self.admission_waits.borrow().contains_key(lane) {
                return Ok(row);
            }
            if tokio::time::Instant::now() >= deadline {
                // The machine never confirmed the start, so the lane is not known to run there. It is
                // written off, not left running: the mirror cancels a confirmation that comes later. The
                // error reads `unreachable` with no code, so the spawn arm never retries it here (a silent
                // machine may still run the lane). A lane whose spawn was never sent fails `base_missing`.
                let machine = row
                    .remote
                    .as_ref()
                    .map_or_else(String::new, |remote| remote.machine.clone());
                // With no id and no stored spawn nothing was sent: the base never got there.
                let stored = self.remote_of(lane);
                let unsent = stored
                    .as_ref()
                    .filter(|remote| remote.row.lane.is_none() && self.load_spawn(lane).is_none())
                    .map(|remote| match &remote.row.link {
                        RemoteLink::Unreachable { last_error, .. } => last_error.clone(),
                        _ => format!(
                            "the push of the base to {machine} did not finish within {}s",
                            timeout.as_secs()
                        ),
                    });
                let (code, message, outcome) = match unsent {
                    Some(why) => {
                        let code = Some(ErrorCode::BaseMissing);
                        let outcome = refusal(code.clone(), &why);
                        if self.run_here(lane, &outcome) {
                            continue;
                        }
                        (code, why, outcome)
                    }
                    None => {
                        let message = format!(
                            "unreachable: {machine} did not confirm the start within {}s; the lane is not known to run there",
                            timeout.as_secs()
                        );
                        (None, message.clone(), message)
                    }
                };
                if let Some(mut remote) = stored {
                    remote.row.link = RemoteLink::Lost { at_ms: now_ms() };
                    self.write_remote(lane, &remote);
                }
                self.finish(lane, LaneOutcome::Failed(outcome), None, None, false)
                    .await;
                return Err(SpawnFailure {
                    code,
                    message,
                    refused: false,
                });
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Fetch a mirrored lane's head now, answering `Op::LaneFetch`: the head its machine reported at
    /// the last poll, which is the head the row records.
    pub async fn fetch_lane(self: &Rc<Self>, lane: &str) -> Result<(String, String), String> {
        let mut remote = self.remote_of(lane).ok_or_else(|| {
            if self.orch.borrow().lane(lane).is_none() {
                self.missing_lane(lane)
            } else {
                format!("lane {lane} does not run on another machine")
            }
        })?;
        let reported = self
            .orch
            .borrow()
            .lane(lane)
            .and_then(|row| row.head.clone())
            .ok_or_else(|| format!("lane {lane} has reported no head yet"))?;
        let (reference, head) = self.fetch_remote(&remote, &reported).await?;
        let branch = remote.row.lane.as_deref().map(git_peer::lane_branch);
        remote.row.fetched = Some(reference.clone());
        self.orch.borrow_mut().set_head(lane, branch, head.clone());
        self.write_remote(lane, &remote);
        Ok((reference, head))
    }
}

/// Git forks and the peer checkout a named-machine spawn runs before it reserves a lane.
///
/// These calls block. [`checkout_probe_off_loop`] runs them on the blocking pool so the daemon's
/// one thread keeps answering every other session.
#[allow(clippy::too_many_arguments)]
fn checkout_probe(
    cwd: &Path,
    agent: &Path,
    source_root: &Path,
    fetch_timeout: Duration,
    seat: &str,
    connector: &Connector,
    deadline: std::time::Instant,
    limit: Duration,
    max_reply_bytes: usize,
    brief: &str,
    models: &[String],
    write: bool,
    checked: Option<Checked>,
) -> Result<CheckoutProbe, SpawnFailure> {
    let checked = match checked {
        Some(checked) => checked,
        None => match tree_check(cwd, brief, agent, source_root, fetch_timeout, None) {
            TreeCheck::Ready(checked) => checked,
            TreeCheck::MachineLocal { refusable, .. } if !refusable.is_empty() => {
                return Ok(CheckoutProbe::Dirty(refusable));
            }
            TreeCheck::MachineLocal { checked, .. } => checked,
            TreeCheck::Invalid => return Err("a remote lane needs a repository with an origin".to_owned().into()),
            TreeCheck::NoLandedBase(message) => return Err(SpawnFailure { code: None, message, refused: false }),
        },
    };
    let local = frank_rpc::daemon::build_id().sha;
    let checkout = |repo: &str, models: Vec<String>| {
        call_until(connector, checkout_op(repo, models), deadline, limit, max_reply_bytes)
    };
    let reply = match connector {
        Connector::Peer { name, .. } => match call_until(
            connector,
            Op::Status(frank_rpc::commands::status::Status {}),
            deadline,
            limit,
            max_reply_bytes,
        ) {
            Ok(ServerMsg::DaemonStatus { status, .. }) => {
                if !frank_rpc::daemon::same_build(&status.build, local) {
                    return Err(SpawnFailure {
                        code: None,
                        message: format!(
                            "{name} runs build {}, not {local}: a placed lane runs on the machine's own build, so the spawn is refused. `frank host update {name}` puts this build there",
                            status.build
                        ),
                        refused: true,
                    });
                }
                if let Some(failure) =
                    peer_gate::peer_status_refusal(name, write, seat, models, &status)
                {
                    return Err(failure);
                }
                checkout(&checked.origin, models.to_vec())
            }
            Ok(other) => Err(CallError::Transport(format!(
                "{name} answered the status with {other:?}"
            ))),
            Err(error) => Err(error),
        },
        Connector::Local(_) => checkout(&checked.origin, Vec::new()),
    };
    Ok(CheckoutProbe::Ready {
        checked,
        reply: Box::new(reply),
    })
}

/// `read_transcript` off the daemon thread. The client blocks, same as [`checkout_probe_off_loop`].
async fn read_transcript_off_loop(
    path: PathBuf,
    after: Option<u64>,
) -> Result<(u64, Vec<String>), String> {
    tokio::task::spawn_blocking(move || read_transcript(&path, after))
        .await
        .unwrap_or_else(|error| Err(format!("journal read aborted: {error}")))
}

/// The length of the local copy at `path`, the offset the next copy asks from. `None` when there is no
/// copy or its last line has no break (a copy a crash tore): the next copy then takes the whole session,
/// which replaces the copy.
fn local_offset(path: &Path) -> Option<u64> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return Some(0);
    }
    file.seek(SeekFrom::Start(len - 1)).ok()?;
    let mut last = [0_u8; 1];
    file.read_exact(&mut last).ok()?;
    (last[0] == b'\n').then_some(len)
}

/// Writes a journal reply into the local copy at `path`. A reply from byte 0 is the whole session and
/// replaces the copy. A reply from `at` is appended, and only to a copy of exactly `at` bytes: any other
/// copy is refused, and the next poll asks again from its length.
fn store_transcript(path: &Path, at: u64, lines: &[String]) -> Result<(), String> {
    let mut text = String::new();
    for line in lines {
        text.push_str(line);
        text.push('\n');
    }
    let failed = |error: std::io::Error| format!("write {}: {error}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    if at == 0 {
        return frank_fs::durable_write::atomic_replace(path, text.as_bytes())
            .map_err(|error| format!("write {}: {error}", path.display()));
    }
    let held = std::fs::metadata(path).map_err(failed)?.len();
    if held != at {
        return Err(format!(
            "{} holds {held} bytes, the machine sent from byte {at}",
            path.display()
        ));
    }
    if text.is_empty() {
        return Ok(());
    }
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(failed)
}

/// `checkout_probe` off the daemon thread. The client blocks, same as [`LaneRuntime::ask`].
#[allow(clippy::too_many_arguments)]
async fn checkout_probe_off_loop(
    cwd: PathBuf,
    agent: PathBuf,
    source_root: PathBuf,
    fetch_timeout: Duration,
    seat: String,
    connector: Connector,
    deadline: std::time::Instant,
    limit: Duration,
    max_reply_bytes: usize,
    brief: String,
    models: Vec<String>,
    write: bool,
    checked: Option<Checked>,
) -> Result<CheckoutProbe, SpawnFailure> {
    tokio::task::spawn_blocking(move || {
        checkout_probe(
            &cwd,
            &agent,
            &source_root,
            fetch_timeout,
            &seat,
            &connector,
            deadline,
            limit,
            max_reply_bytes,
            &brief,
            &models,
            write,
            checked,
        )
    })
    .await
    .unwrap_or_else(|error| Err(format!("remote spawn probe aborted: {error}").into()))
}

fn finish_place(
    machine: Machine,
    cwd: &Path,
    probed: CheckoutProbe,
    fallback_local: bool,
    slot: impl FnOnce(&Machine) -> Result<SlotHold, SpawnFailure>,
) -> Result<Placement, SpawnFailure> {
    let (checked, reply) = match probed {
        CheckoutProbe::Dirty(dirty) => {
            return Err(failure(
                ErrorCode::DirtyTree,
                format!(
                    "{} has uncommitted changes, and a lane on {} starts from a commit: {}",
                    cwd.display(),
                    machine.name,
                    dirty.join(", ")
                ),
            ));
        }
        CheckoutProbe::Ready { checked, reply } => (checked, *reply),
    };
    let Checked { origin, base, paths, ignored } = checked;
    match reply {
        Ok(ServerMsg::Checkout { path, .. }) => {
            let slot = slot(&machine)?;
            Ok(Placement::Remote(Box::new(Plan {
                machine,
                origin,
                base,
                checkout: path,
                paths,
                ignored,
                slot: Some(slot),
            })))
        }
        Ok(other) => Err(format!("{}: unexpected checkout reply {other:?}", machine.name).into()),
        Err(CallError::Refused { code, message }) => Err(SpawnFailure {
            code,
            message: format!("{}: {message}", machine.name),
            refused: false,
        }),
        Err(error) => {
            let error = match error {
                CallError::NoAnswer { .. } => {
                    format!("{error}; lanes.callTimeoutSecs bounds that wait")
                }
                other => other.to_string(),
            };
            if fallback_local {
                eprintln!(
                    "frank-daemon: {} does not answer ({error}); remote.fallbackLocal runs the lane here",
                    machine.name
                );
                Ok(Placement::Local { base })
            } else {
                Err(failure(
                    ErrorCode::MachineUnreachable,
                    format!("{} does not answer: {error}", machine.name),
                ))
            }
        }
    }
}

enum CheckoutProbe {
    Dirty(Vec<String>),
    Ready {
        checked: Checked,
        reply: Box<Result<ServerMsg, CallError>>,
    },
}

/// Why bringing a finished lane home did not complete.
enum Collect {
    /// The head the machine reported could not be fetched. The lane is concluded as failed with this text.
    Unfetched(String),
    /// The transcript could not be copied. Nothing is concluded; the probe fails and the task asks again.
    Retry(String),
}
