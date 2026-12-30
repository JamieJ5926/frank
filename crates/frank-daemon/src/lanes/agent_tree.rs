//! The one place a lane becomes an operator row. `frank lane list` prints exactly these rows,
//! in admission order, so a parent always precedes its children.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use frank_tools::jobs::JobSummary;
use frank_rpc::protocol::{LaneBudget, LaneRow, RowKind};
use frank_rpc::remote::RemoteLink;
use frank_types::{LaneState, now_ms};
use frank_panel_wire::LaneActivity;

use super::activity::{self, Slots};
use super::runtime::{Counts, Wait};
use crate::orch::{Orch, SpawnTags, lane_seq};
use crate::orch::registry::Lane;
use crate::registry::Registry;

/// One loaded session as a lane row needs it: its project and when a client last used it. A lane is
/// owned by a loaded session only, so unloaded descriptors are never listed.
pub struct Session {
    pub id: String,
    pub cwd: PathBuf,
    pub updated_ms: u64,
    /// Whether this is the live interactive root chat of its project (see `SessionEntry::live_root_chat`).
    /// Only such a session stamps a parentless lane: a print-mode probe opened in the project
    /// directory is not a second root chat and must not claim the lane's reports.
    pub live_root: bool,
}

/// Every loaded session the registry holds, for `rows`.
pub fn sessions(registry: &Registry) -> Vec<Session> {
    registry
        .loaded_entries()
        .iter()
        .map(|entry| {
            let descriptor = entry.descriptor();
            Session {
                id: entry.id().to_owned(),
                cwd: descriptor.cwd.clone(),
                updated_ms: descriptor.updated_ms,
                live_root: entry.live_root_chat(),
            }
        })
        .collect()
}

/// Every lane in admission order, as the wire rows `frank lane list` prints. `counts` holds what
/// the runtime observed per lane (turns, tools, yielded data). `live_thinking` holds the level each
/// lane's live chat runs at, for the lanes that have one. `sessions` names the loaded session
/// that owns a parentless lane with no spawning session. `host` names this daemon's machine, which
/// runs every lane it lists.
#[allow(clippy::too_many_arguments)]
pub fn rows(
    orch: &Orch,
    counts: &BTreeMap<String, Counts>,
    live_thinking: &BTreeMap<String, Option<String>>,
    sessions: &[Session],
    slots: &Slots,
    host: &str,
    stall_secs: u64,
    big_request_bytes: u64,
    lanes_root: &Path,
) -> Vec<LaneRow> {
    let builder = RowBuilder::new(
        orch,
        counts,
        live_thinking,
        sessions,
        slots,
        host,
        stall_secs,
        big_request_bytes,
        lanes_root,
    );
    orch.roster()
        .into_iter()
        .map(|lane| builder.build(&lane))
        .collect()
}

/// What every roster row of one read is built from. The successors and blocked waits are read from
/// the roster once.
pub(crate) struct RowBuilder<'a> {
    orch: &'a Orch,
    counts: &'a BTreeMap<String, Counts>,
    live_thinking: &'a BTreeMap<String, Option<String>>,
    sessions: &'a [Session],
    slots: &'a Slots,
    host: &'a str,
    stall_secs: u64,
    big_request_bytes: u64,
    lanes_root: &'a Path,
    pub(crate) successors: Rc<BTreeMap<String, String>>,
    blocked: BTreeMap<String, String>,
}

impl<'a> RowBuilder<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        orch: &'a Orch,
        counts: &'a BTreeMap<String, Counts>,
        live_thinking: &'a BTreeMap<String, Option<String>>,
        sessions: &'a [Session],
        slots: &'a Slots,
        host: &'a str,
        stall_secs: u64,
        big_request_bytes: u64,
        lanes_root: &'a Path,
    ) -> Self {
        let successors = orch.successors();
        let blocked = blocked_waits(orch, counts, &successors, stall_secs);
        Self {
            orch,
            counts,
            live_thinking,
            sessions,
            slots,
            host,
            stall_secs,
            big_request_bytes,
            lanes_root,
            successors,
            blocked,
        }
    }

    /// One roster lane's row as `rows` lists it.
    pub(crate) fn build(&self, lane: &Lane) -> LaneRow {
        let mut row = row(
            lane,
            self.counts.get(&lane.id),
            self.live_thinking,
            self.host,
            self.stall_secs,
            self.big_request_bytes,
            true,
            self.slots,
            self.lanes_root,
            self.orch.spawn_tags(&lane.id),
        );
        row.held = self.orch.held(&lane.id);
        supersede(&self.successors, lane, &mut row);
        if let Some(child) = self.blocked.get(&lane.id) {
            mark_blocked(child, &mut row);
        }
        let (session, loaded) = row_session(lane, self.sessions);
        row.session = session.map(str::to_owned);
        row.session_cwd = loaded.map(|session| session.cwd.to_string_lossy().into_owned());
        row
    }
}

/// The session id `lane`'s row carries, and that session when it is loaded. A parentless lane whose
/// own session is not loaded is stamped with the owning live root chat.
pub(crate) fn row_session<'a>(
    lane: &'a Lane,
    sessions: &'a [Session],
) -> (Option<&'a str>, Option<&'a Session>) {
    let own = lane
        .session
        .as_deref()
        .and_then(|owner| sessions.iter().find(|session| session.id == owner));
    if lane.parent.is_none() && own.is_none() {
        let found = owning_session(sessions, lane.cwd.as_deref());
        return (found.map(|session| session.id.as_str()), found);
    }
    (lane.session.as_deref(), own)
}

/// The newest live root chat whose project is `cwd`, the session a report-posting lane's report
/// lands in. `None` when the lane has no cwd or no live root chat shares it: a loaded session that
/// is not the live root chat (a print-mode probe, a headless attach) never stamps a lane.
fn owning_session<'a>(sessions: &'a [Session], cwd: Option<&Path>) -> Option<&'a Session> {
    let cwd = cwd?;
    sessions
        .iter()
        .filter(|session| session.live_root && session.cwd == cwd)
        .max_by_key(|session| session.updated_ms)
}

/// One job row per running background job of each session, after the lane rows in the caller's
/// session order and the jobs' own order. `sessions` pairs a session id with its job summaries.
pub fn job_rows(sessions: &[(String, Vec<JobSummary>)], host: &str) -> Vec<LaneRow> {
    sessions
        .iter()
        .flat_map(|(session, jobs)| {
            jobs.iter()
                .filter(|job| job.running)
                .map(move |job| job_row(session, job, host))
        })
        .collect()
}

fn job_row(session: &str, job: &JobSummary, host: &str) -> LaneRow {
    LaneRow {
        last_event_at: None,
        streaming: None,
        live: None,
        stalled: false,
        own_stalled: false,
        throttled: false,
        inflight_since: None,
        tool_since: None,
        active_tool: None,
        inflight_bytes_out: None,
        inflight_bytes_in: None,
        last_chunk_at: None,
        slow: false,
        big: false,
        listed: true,
        lane: format!("{session}/{}", job.id),
        kind: RowKind::Job,
        label: Some(job.command.clone()),
        host: host.to_owned(),
        // The job summary carries no cwd, so a job row names no project.
        project: None,
        session_cwd: None,
        placed: String::new(),
        parent: None,
        depth: 0,
        seat: String::new(),
        tier: frank_panel_wire::LaneTier::Worker,
        playbook: None,
        priority: None,
        revived_from: None,
        successor: None,
        model: None,
        launch_model: None,
        model_grants: BTreeMap::new(),
        thinking: None,
        approval_mode: None, gate_handoff: false, result_check: false, delivered: false,
        state: LaneState::Running,
        held: false,
        tokens: None,
        input_tokens: None,
        output_tokens: None,
        cached_tokens: None,
        cost_micros: None,
        cpu: None,
        rss: None,
        procs: None,
        in_daemon: None,
        daemon_footprint: None,
        session: Some(session.to_owned()),
        action: String::new(),
        revivable: false,
        write: false,
        error: None,
        report: None,
        workflow: None,
        settled_at: None,
        start: None,
        end: None,
        outcome: None,
        judge: None,
        turns: None,
        tools: None,
        last_tool: None,
        activity: None,
        wait_reason: None,
        data: None,
        calls: Vec::new(),
        transcript: None,
        branch: None,
        head: None,
        start_head: None,
        review_head: String::new(),
        remote: None,
        budget: LaneBudget::default(),
        step: None,
        experiment: None,
        arm: None,
        plan: None,
    }
}

/// Marks a wire row not revivable when its session was continued by a later lane, or its parent's
/// was. Derived here and stored nowhere, so the roster itself keeps the lane's own state.
pub(crate) fn supersede(successors: &BTreeMap<String, String>, lane: &Lane, row: &mut LaneRow) {
    row.successor = successors.get(&lane.id).cloned();
    if !row.revivable {
        return;
    }
    let successor = match successors.get(&lane.id) {
        Some(successor) => format!("superseded by {successor}"),
        None => match lane
            .parent
            .as_deref()
            .and_then(|parent| successors.get(parent))
        {
            Some(parent) => format!("parent superseded by {parent}"),
            None => return,
        },
    };
    row.revivable = false;
    row.action = successor;
}

/// Whether a lane reads `stalled`. A mirror lane (`remote`) takes its host daemon's flag while the host
/// answers. While the host is unreachable it reads stalled when the flag it last answered was stalled, or
/// once the host has been unreachable for `stall_secs`. A lost mirror is failed here, so it is not running. Any other running lane with
/// nothing in flight (no tool call, yield hold, open model request or running compaction) is stalled once its last event is older than `stall_secs`; a lane with no event yet
/// or one queued for its provider slot is not, and `stall_secs` 0 turns the flag off. A lane in a provider retry
/// wait counts from the later of its last event and the end of the wait, so it is stalled only `stall_secs`
/// after the wait should have ended.
pub(crate) fn is_stalled(lane: &Lane, counts: Option<&Counts>, stall_secs: u64) -> bool {
    stalled_by(lane, counts, stall_secs, |counts| counts.peer_stalled)
}

/// A local lane's last sign in Unix milliseconds: the newest of its last event, the end of its provider retry
/// wait, and the last chunk of its open model request (its start before any chunk). `None` when it has none. The
/// `stalled` flag and the stuck-lane end (`lanes/runtime/stall.rs`) both measure silence from it.
pub(crate) fn last_sign(counts: &Counts) -> Option<u64> {
    let request = counts
        .inflight
        .snapshot()
        .map(|open| open.last_chunk_ms.unwrap_or(open.since_ms));
    [
        counts.last_event_at,
        counts.retry.as_ref().map(|retry| retry.until_ms),
        request,
    ]
    .into_iter()
    .flatten()
    .max()
}

/// Whether a lane's own flag is up: `is_stalled` without the blocked-wait mark a mirror's host puts on its row. A
/// `task` wait returns a waited child on this flag, so a child blocked on its own stalled children is never handed back.
pub(crate) fn is_own_stalled(lane: &Lane, counts: Option<&Counts>, stall_secs: u64) -> bool {
    stalled_by(lane, counts, stall_secs, |counts| counts.peer_own_stalled)
}

/// The rule behind both flags. A mirror takes the host flag `peer` picks; a local lane has one rule for both.
fn stalled_by(
    lane: &Lane,
    counts: Option<&Counts>,
    stall_secs: u64,
    peer: impl Fn(&Counts) -> bool,
) -> bool {
    if let Some(remote) = &lane.remote {
        return lane.state == LaneState::Running
            && match &remote.row.link {
                RemoteLink::Live | RemoteLink::Pending => counts.is_some_and(&peer),
                RemoteLink::Unreachable { since_ms, .. } => {
                    counts.is_some_and(&peer)
                        || (stall_secs > 0
                            && now_ms().saturating_sub(*since_ms) > stall_secs.saturating_mul(1000))
                }
                RemoteLink::Lost { .. } => false,
            };
    }
    // Its open request is never open here (checked below), so the silence is the last event or the retry's end.
    let quiet_since = counts
        .filter(|counts| counts.last_event_at.is_some())
        .and_then(last_sign);
    stall_secs > 0
        && lane.state == LaneState::Running
        && counts.is_some_and(|counts| {
            counts.in_flight == 0
                && !counts.slot_queued
                && !counts.compacting
                && counts.inflight.snapshot().is_none()
        })
        && quiet_since
            .is_some_and(|at| now_ms().saturating_sub(at) > stall_secs.saturating_mul(1000))
}

/// The open `task` wait of a lane that has been blocked on the clock: the wait is the lane's only tool in
/// flight and has run longer than `stall_secs`. Its progress reads are the only events the lane emits
/// meanwhile, so the wait's start is the lane's own last event. `None` for a mirror lane or one that is
/// not running.
fn open_wait<'a>(
    lane: &Lane,
    counts: Option<&'a Counts>,
    now: u64,
    stall_secs: u64,
) -> Option<&'a Wait> {
    let counts = counts?;
    if lane.remote.is_some()
        || lane.state != LaneState::Running
        || counts.tools_in_flight() != 1
        || counts.waits.len() != 1
    {
        return None;
    }
    let wait = counts.waits.values().next()?;
    (now.saturating_sub(wait.since_ms) > stall_secs.saturating_mul(1000)).then_some(wait)
}

fn child_of(lane: &Lane, parent: &str) -> bool {
    lane.parent.as_deref() == Some(parent)
}

/// The child of `parent` that `key` names, a child id or a lane id. A revive admits a new lane under the
/// same parent and label, so the newest such lane is the live one. An id that names a lane a revive has
/// since continued is carried on along `successors`, the rule `supersede` uses, while the successor is
/// still the parent's child.
fn named_child<'a, L: Deref<Target = Lane>>(
    roster: &'a [L],
    successors: &BTreeMap<String, String>,
    parent: &str,
    key: &str,
) -> Option<&'a str> {
    let mut child = roster.iter().map(|lane| &**lane).rev().find(|lane| {
        child_of(lane, parent) && (lane.id == key || lane.label.as_deref() == Some(key))
    })?;
    while let Some(next) = successors.get(&child.id) {
        match roster
            .iter()
            .map(|lane| &**lane)
            .find(|lane| lane.id == *next && child_of(lane, parent))
        {
            Some(lane) => child = lane,
            None => break,
        }
    }
    Some(child.id.as_str())
}

/// The child an open wait is blocked on, among `named`, the child each wait key names. Mode all is blocked
/// on the first stalled child; mode `any` only when every key names a child and all are stalled.
fn blocked_child<'a>(
    any: bool,
    named: impl Iterator<Item = Option<&'a str>>,
    stalled: impl Fn(&str) -> bool,
) -> Option<&'a str> {
    if any {
        named
            .collect::<Option<Vec<_>>>()
            .filter(|children| children.iter().all(|child| stalled(child)))
            .and_then(|children| children.first().copied())
    } else {
        named.flatten().find(|child| stalled(child))
    }
}

/// [`blocked_waits`]`.get(lane)`, read from the lane and the lanes under it instead of the roster. Only a
/// child admitted after its parent counts as stalled, as in the backward pass, so the walk ends.
pub(crate) fn blocked_wait_of(
    orch: &Orch,
    counts: &BTreeMap<String, Counts>,
    successors: &BTreeMap<String, String>,
    lane: &Lane,
    stall_secs: u64,
) -> Option<String> {
    if stall_secs == 0 {
        return None;
    }
    let wait = open_wait(lane, counts.get(&lane.id), now_ms(), stall_secs)?;
    let children = orch.children_of(&lane.id);
    let named = wait
        .keys
        .iter()
        .map(|key| named_child(&children, successors, &lane.id, key));
    blocked_child(wait.any, named, |id| {
        children.iter().any(|child| {
            child.id == id
                && lane_seq(&child.id) > lane_seq(&lane.id)
                && (is_stalled(child, counts.get(&child.id), stall_secs)
                    || blocked_wait_of(orch, counts, successors, child, stall_secs).is_some())
        })
    })
    .map(str::to_owned)
}

/// Each running local lane whose open `task` wait is blocked on a stalled child, keyed by the lane and
/// valued by the lane id of the child it names. Mode all is blocked on the first stalled child the call
/// names; mode any only when every child it names is stalled, since any of them could settle it first.
/// A lane is stalled to its parent when `is_stalled` reads it or it is blocked itself, so the flag reaches
/// each waiting ancestor. Admission order puts a parent before its children, so one backward pass settles
/// every child before its parent is read. `stall_secs` 0 turns the whole check off.
pub(crate) fn blocked_waits(
    orch: &Orch,
    counts: &BTreeMap<String, Counts>,
    successors: &BTreeMap<String, String>,
    stall_secs: u64,
) -> BTreeMap<String, String> {
    let mut blocked = BTreeMap::new();
    if stall_secs == 0 {
        return blocked;
    }
    let roster = orch.roster();
    let now = now_ms();
    let mut stalled = BTreeSet::new();
    for lane in roster.iter().rev() {
        if is_stalled(lane, counts.get(&lane.id), stall_secs) {
            stalled.insert(lane.id.as_str());
        }
        let Some(wait) = open_wait(lane, counts.get(&lane.id), now, stall_secs) else {
            continue;
        };
        let named = wait
            .keys
            .iter()
            .map(|key| named_child(&roster, successors, &lane.id, key));
        if let Some(child) = blocked_child(wait.any, named, |child| stalled.contains(child)) {
            blocked.insert(lane.id.clone(), child.to_owned());
            stalled.insert(lane.id.as_str());
        }
    }
    blocked
}

/// A lane whose open wait is blocked on a stalled child reads `stalled`, and its action names that child
/// by lane id, also as its wait reason. The child keeps its own row.
pub(crate) fn mark_blocked(child: &str, row: &mut LaneRow) {
    row.stalled = true;
    row.action = format!("waiting on stalled {child}");
    row.wait_reason = Some(row.action.clone());
}

/// A lane's wire row. A mirror lane's stalled flag is its host's. A parent whose wait is blocked on a
/// stalled child is flagged by `mark_blocked`, not here. A local lane's open model request
/// (`Counts::inflight`) fills the in-flight fields; `slow` and `big` are derived from it. `thinking` is
/// the level the lane's live chat runs at, or the record's level when the lane has no live chat.
#[allow(clippy::too_many_arguments)]
pub(crate) fn row(
    lane: &Lane,
    counts: Option<&Counts>,
    live_thinking: &BTreeMap<String, Option<String>>,
    host: &str,
    stall_secs: u64,
    big_request_bytes: u64,
    listed: bool,
    slots: &Slots,
    lanes_root: &Path,
    tags: Option<&SpawnTags>,
) -> LaneRow {
    let last_event_at = counts.and_then(|counts| counts.last_event_at);
    let stalled = is_stalled(lane, counts, stall_secs);
    let now = now_ms();
    let open = counts
        .filter(|_| lane.remote.is_none())
        .and_then(|counts| counts.inflight.snapshot());
    let slow = open.is_some_and(|open| {
        stall_secs > 0
            && open.bytes_out > 0
            && open.bytes_in == 0
            && now.saturating_sub(open.since_ms) > stall_secs.saturating_mul(1000)
    });
    let big = open.is_some_and(|open| big_request_bytes > 0 && open.bytes_out > big_request_bytes);
    let own_stalled = is_own_stalled(lane, counts, stall_secs);
    // While a mirror's host does not answer, its action, `<machine> unreachable #<n>`, is its wait reason, so
    // every view reads that and the activity copied from the host's last answer keeps the row's state word.
    // The copied tool call is left off, as the chat column draws a tool name before the action.
    let unreachable = lane
        .remote
        .as_ref()
        .is_some_and(|remote| matches!(remote.row.link, RemoteLink::Unreachable { .. }));
    // A settled lane waits for nothing: a mirror cancelled or lost keeps the last reason its host sent.
    let wait_reason = if lane.state != LaneState::Running {
        None
    } else if unreachable {
        Some(lane.action.clone())
    } else {
        counts.and_then(|counts| counts.provider_wait.clone())
    };
    let activity = match activity::derive(&lane.id, lane.state, counts, slots) {
        // A mirror holds none of its host's waits, build records or open calls, so it derives as working here:
        // its host's row says what it does, and `LaneActivity::waits` answers alike on both machines.
        Some(working @ LaneActivity::Working { job: None }) => {
            let mut doing = counts
                .and_then(|counts| counts.peer_activity.clone())
                .unwrap_or(working);
            // The host names no machine for a build it runs itself, which a reader of this row draws as `here`.
            if let (LaneActivity::Building { machine, .. }, Some(remote)) =
                (&mut doing, &lane.remote)
            {
                machine.get_or_insert_with(|| remote.row.machine.clone());
            }
            Some(doing)
        }
        activity => activity,
    };
    LaneRow {
        last_event_at,
        streaming: counts.and_then(|counts| counts.live.text()),
        live: None,
        stalled,
        own_stalled,
        throttled: false,
        inflight_since: open
            .map(|open| open.since_ms)
            .or_else(|| counts.and_then(|counts| counts.peer_inflight_since)),
        tool_since: counts
            .and_then(|counts| counts.live_tool(counts.last_tool_id.as_deref(), counts.last_tool.as_ref()).map(|(since, _)| since))
            .or_else(|| counts.and_then(|counts| counts.peer_tool_since)),
        active_tool: counts
            .and_then(|counts| counts.live_tool(counts.last_tool_id.as_deref(), counts.last_tool.as_ref()).and_then(|(_, tool)| tool))
            .or_else(|| counts.and_then(|counts| counts.peer_active_tool.clone())),
        inflight_bytes_out: open.map(|open| open.bytes_out),
        inflight_bytes_in: open.map(|open| open.bytes_in),
        last_chunk_at: open.and_then(|open| open.last_chunk_ms),
        slow,
        big,
        listed,
        lane: lane.id.clone(),
        kind: RowKind::Lane,
        label: lane.label.clone(),
        host: lane
            .remote
            .as_ref()
            .map_or(host, |remote| remote.row.machine.as_str())
            .to_owned(),
        project: lane
            .project
            .clone()
            .or_else(|| lane.cwd.as_deref().map(frank_rpc::project::project_root))
            .map(|project| project.to_string_lossy().into_owned()),
        session_cwd: None,
        placed: lane.placed.clone(),
        parent: lane.parent.clone(),
        depth: lane.depth,
        seat: lane.seat.clone(),
        tier: lane.tier,
        playbook: lane.playbook.clone(),
        priority: lane.priority.clone(),
        revived_from: lane.revived_from.clone(),
        successor: None,
        // The wire model is the model the lane last ran on; the lane list and the
        // spawned-children audit read the actual model, so it must not be redefined as the
        // launch model. The spawn-named model rides on `launch_model` instead, which a CLI
        // revive prefers over `model` (revive_cmd.rs), so a fallback turn that overwrote
        // `model` does not become the revived lane's model.
        model: lane.model.clone(),
        launch_model: lane.launch_model.clone(),
        model_grants: lane.model_grants.clone(),
        thinking: live_thinking
            .get(&lane.id)
            .cloned()
            .unwrap_or_else(|| lane.thinking.clone()),
        approval_mode: lane.approval_mode.map(|mode| mode.as_str().to_owned()), gate_handoff: lane.gate_handoff, delivered: false,
        result_check: lane.result_check,
        state: lane.state,
        // The hold lives in the roster, which `row` does not read: its callers set it.
        held: false,
        tokens: lane.tokens,
        input_tokens: lane.input_tokens,
        output_tokens: lane.output_tokens,
        cached_tokens: lane.cached_tokens,
        cost_micros: lane.cost_micros,
        cpu: None,
        rss: None,
        procs: None,
        in_daemon: None,
        daemon_footprint: None,
        session: lane.session.clone(),
        action: lane.action.clone(),
        revivable: lane.revivable_in(lanes_root),
        write: lane.write,
        error: lane.error.clone(),
        report: lane.report.clone(),
        turns: counts.map(|counts| counts.turns),
        tools: counts.map(|counts| counts.tools),
        last_tool: counts.filter(|_| !unreachable).and_then(|counts| counts.last_tool.clone()),
        activity,
        wait_reason,
        data: counts.and_then(|counts| counts.data.clone()),
        calls: Vec::new(),
        transcript: lane.transcript.clone(),
        branch: lane.branch.clone(),
        head: lane.head.clone(),
        start_head: lane.start_head.clone(),
        review_head: String::new(),
        workflow: lane.workflow.clone(),
        settled_at: lane.settled_at,
        start: lane.started_at,
        end: lane.settled_at,
        outcome: lane.state.is_settled().then(|| lane.state.as_str().to_owned()),
        judge: lane.judge,
        remote: lane
            .remote
            .as_ref()
            .map(|remote| Box::new(remote.row.clone())),
        budget: LaneBudget {
            max_requests: lane.budget.max_requests,
            max_input_tokens: lane.budget.max_input_tokens,
            max_output_tokens: lane.budget.max_output_tokens,
            max_usd_micros: lane.budget.max_usd_micros,
            max_wall_secs: lane.budget.max_wall.map(|wall| wall.as_secs()),
            max_account_usage: lane.budget.max_account_usage,
        },
        // The step lives on the runtime's live entry, which `row` does not read: its callers set it.
        step: None,
        experiment: tags.and_then(|tags| tags.experiment.clone()),
        arm: tags.and_then(|tags| tags.arm.clone()),
        plan: tags.and_then(|tags| tags.plan.clone()),
    }
}

