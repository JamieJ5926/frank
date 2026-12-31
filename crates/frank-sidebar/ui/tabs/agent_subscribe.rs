use std::collections::{BTreeMap, HashMap};
use std::sync::{OnceLock, RwLock};

use chrono::{DateTime, Utc};
use crate::agent_tree_row::AgentTreeRow;

use super::agent_roots::build_root_nodes;
use super::agents::{ChatMeta, Kind, Node, derive_state};
use crate::ui::projects::{canonical_project, project_label};

#[derive(Default)]
struct Cache {
    nodes: Option<Vec<Node>>,
    /// Set once the daemon has answered. An empty roster before that is still loading.
    answered: bool,
    /// Last daemon failure while a tree was on screen; while set, the published rows are stale and not drawn.
    stale: Option<String>,
    /// Bumped when the accepted `nodes` change, so an unchanged roster is one integer to the Agents cache.
    generation: u64,
    /// The wall-clock second the row times in `nodes` were last brought up to date.
    aged_at: i64,
    /// The running lanes each peer machine runs, as `(host, glyph, rows)`, from the last publish.
    machines: Vec<(String, String, Vec<AgentTreeRow>)>,
    /// The registered root chats other than the chat on screen, one row each, from the last publish.
    roots: Vec<AgentTreeRow>,
    /// The chat on screen's own registered root row, from the last publish: the host root's row. None when it is not one.
    current: Option<AgentTreeRow>,
}

static CACHE: OnceLock<RwLock<Cache>> = OnceLock::new();
static HOST_ROWS: OnceLock<RwLock<Vec<AgentTreeRow>>> = OnceLock::new();

/// Publishes the host orchestration roster for the Agents tab.
pub fn publish_host_snapshot(rows: Vec<crate::orchestration::OrchestratedAgentSnapshot>) {
    publish_host_rows(rows.into_iter().map(snapshot_tree_row).collect());
}

/// Publishes the registered root chats, each drawn as a row of its own. `current` is the chat on screen's own
/// registered root row, which the host root draws. Each publish replaces the last.
pub fn publish_root_snapshots(
    rows: Vec<crate::orchestration::OrchestratedAgentSnapshot>,
    current: Option<crate::orchestration::OrchestratedAgentSnapshot>,
) {
    let rows: Vec<AgentTreeRow> = rows.into_iter().map(snapshot_tree_row).collect();
    let current = current.map(snapshot_tree_row);
    if let Ok(mut cache) = CACHE.get_or_init(|| RwLock::new(Cache::default())).write() {
        if cache.roots == rows && cache.current == current {
            return;
        }
        cache.roots = rows;
        cache.current = current;
    }
    rebuild_cache();
}

/// Publishes the running lanes each peer machine runs, as `(host, glyph, rows)`, beside the host rows.
/// Each publish replaces the last, and the machine roots follow the host root.
pub fn publish_machine_rows(
    machines: Vec<(String, String, Vec<crate::orchestration::OrchestratedAgentSnapshot>)>,
) {
    let machines = machines
        .into_iter()
        .map(|(host, glyph, rows)| {
            (host, glyph, rows.into_iter().map(snapshot_tree_row).collect())
        })
        .collect();
    if let Ok(mut cache) = CACHE.get_or_init(|| RwLock::new(Cache::default())).write() {
        cache.machines = machines;
    }
    rebuild_cache();
}

/// What the lane view's meta row shows for one lane beside its header: its model, its time (`row_time`, the same
/// time the Agents row draws) and its token total, read from the row the feed published.
pub struct LaneMeta {
    pub model: Option<String>,
    pub time: String,
    pub tokens: Option<u64>,
}

/// The meta of the published Agents row for `lane`, when the feed holds one.
pub fn lane_meta(lane: &str) -> Option<LaneMeta> {
    HOST_ROWS
        .get_or_init(|| RwLock::new(Vec::new()))
        .read()
        .ok()?
        .iter()
        .find(|row| row.lane == lane)
        .map(|row| LaneMeta {
            model: row.model.clone(),
            time: row_time(&row.state, row.dispatched_at, row.duration_ms, row.last_activity_at),
            tokens: sum_tokens(row.input_tokens, row.output_tokens),
        })
}

/// The daemon answered: sets `answered`, clears any stale mark, rebuilds on first/stale answer.
pub fn daemon_answered() {
    let (first, was_stale) = CACHE.get_or_init(|| RwLock::new(Cache::default())).write()
        .map(|mut c| (!std::mem::replace(&mut c.answered, true), c.stale.take().is_some()))
        .unwrap_or((false, false));
    if first || was_stale { rebuild_cache(); }
}

fn snapshot_tree_row(row: crate::orchestration::OrchestratedAgentSnapshot) -> AgentTreeRow {
    AgentTreeRow {
        lane: row.lane,
        parent: row.parent,
        seat: row.seat,
        model: row.model,
        step: row.step,
        cost_usd: row.cost_usd,
        state: row.state,
        done_age_s: None,
        input_tokens: row.input_tokens,
        output_tokens: row.output_tokens,
        cached_tokens: row.cached_tokens,
        display_name: row.display_name,
        dispatched_at: row.dispatched_at,
        duration_ms: row.duration_ms,
        action: row.action,
        last_tool: row.last_tool,
        streaming: row.streaming,
        section: row.section,
        error: row.error,
        revivable: row.revivable,
        playbook: row.playbook, machine: row.machine, project: row.project, session_cwd: row.session_cwd,
        session_id: row.session_id,
        last_activity_at: row.last_activity_at,
    }
}

fn publish_host_rows(rows: Vec<AgentTreeRow>) {
    let mut current = HOST_ROWS.get_or_init(|| RwLock::new(Vec::new()))
        .write().unwrap_or_else(|poisoned| poisoned.into_inner());
    if !rows_equal(&current, &rows) {
        *current = rows;
        drop(current);
        rebuild_cache();
    }
}
fn rows_equal(left: &[AgentTreeRow], right: &[AgentTreeRow]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(a, b)| {
        a.lane == b.lane && a.parent == b.parent && a.session_id == b.session_id && a.seat == b.seat
            && a.model == b.model && a.step == b.step && a.cost_usd == b.cost_usd && a.state == b.state
            && a.input_tokens == b.input_tokens && a.output_tokens == b.output_tokens
            && a.cached_tokens == b.cached_tokens && a.dispatched_at == b.dispatched_at
            && a.duration_ms == b.duration_ms && a.last_activity_at == b.last_activity_at
            && a.action == b.action && a.display_name == b.display_name
            && a.section == b.section && a.error == b.error && a.last_tool == b.last_tool && a.streaming == b.streaming && a.machine == b.machine
    })
}

fn current_host_rows() -> Vec<AgentTreeRow> {
    HOST_ROWS.get_or_init(|| RwLock::new(Vec::new()))
        .read().map(|rows| rows.clone()).unwrap_or_default()
}

pub(crate) fn rebuild_cache() {
    if let Ok(mut cache) = CACHE.get_or_init(|| RwLock::new(Cache::default())).write() {
        refresh_nodes(&mut cache);
    }
}

/// Returns the latest tree built from the published rows.
pub(super) fn cached_nodes() -> Option<Vec<Node>> {
    CACHE.get_or_init(|| RwLock::new(Cache::default()))
        .read().ok().and_then(|cache| cache.nodes.clone())
}

/// Why: an unchanged roster must not deep-clone or regroup in the Agents tab, so this is the cache key.
/// Row times are text inside the nodes, so a running row grows only by a rebuild: at most one a second.
/// Not before an answer or a host row: there is no row to age.
pub(crate) fn snapshot_generation() -> u64 {
    let cache = CACHE.get_or_init(|| RwLock::new(Cache::default()));
    let now = Utc::now().timestamp();
    // The write lock ends with this statement; `rebuild_cache` takes it again.
    let due = cache.write().is_ok_and(|mut c| {
        std::mem::replace(&mut c.aged_at, now) != now && (c.answered || !current_host_rows().is_empty())
    });
    if due {
        rebuild_cache();
    }
    cache.read().map(|cache| cache.generation).unwrap_or(0)
}

/// Marks the cache stale; returns true when it newly did so. Caller holds the lock.
fn mark_stale(cache: &mut Cache, message: &str) -> bool {
    let fresh = cache.stale.as_deref() != Some(message);
    if fresh { cache.stale = Some(message.to_owned()); }
    fresh
}

/// The daemon feed is gone: marks the cached tree stale. No-op before the first tree.
pub fn daemon_unavailable(message: &str) {
    let Ok(mut cache) = CACHE.get_or_init(|| RwLock::new(Cache::default())).write() else { return; };
    if cache.nodes.is_some() && mark_stale(&mut cache, message) { refresh_nodes(&mut cache); }
}

/// Rebuilds the cached tree from the published host and machine rows, only when the rebuilt nodes
/// differ from it. A stale cache draws no rows. Callers hold the cache write lock.
fn refresh_nodes(cache: &mut Cache) {
    let mut host_rows = if cache.stale.is_some() { Vec::new() } else { current_host_rows() };
    host_rows.sort_by(|a, b| a.lane.cmp(&b.lane));
    let machines: &[_] = if cache.stale.is_some() { &[] } else { &cache.machines };
    let roots: &[_] = if cache.stale.is_some() { &[] } else { &cache.roots };
    let current = if cache.stale.is_some() { None } else { cache.current.as_ref() };
    let nodes = build_root_nodes(&host_rows, machines, roots, current);
    let nodes = if nodes.is_empty() && !cache.answered {
        None
    } else {
        Some(nodes)
    };
    if cache.nodes == nodes {
        return;
    }
    cache.nodes = nodes;
    cache.generation = cache.generation.wrapping_add(1);
}

/// Folds published rows into the Agents tab's lane/batch/worker renderer model.
///
/// A row links under its parent only when that parent exists, is a different
/// lane, and does not itself sit below this row. A self-parent or a cycle is
/// therefore surfaced as a root instead of being recursed into: `make_lane`
/// would otherwise re-enter itself forever (stack overflow), or every lane would
/// stay parented and `roots` would be empty, blanking the tab.
// this fn is pub(crate) and returns agents.rs's pub(super) Node, which the lint rejects. The panel-parity lane makes this fn pub(super) and removes the allow.
#[allow(private_interfaces)]
#[allow(clippy::explicit_auto_deref)] // The panel-parity lane owns this file; remove with the deref fixed there.
pub(crate) fn fold_agent_tree(rows: &[AgentTreeRow]) -> Vec<Node> {
    let by_lane: BTreeMap<&str, &AgentTreeRow> = rows.iter().map(|row| (row.lane.as_str(), row)).collect();
    let mut children: HashMap<&str, Vec<&AgentTreeRow>> = HashMap::new();
    let mut roots = Vec::new();
    for row in rows {
        let parent = row.parent.as_deref().filter(|parent| {
            *parent != row.lane.as_str()
                && by_lane.contains_key(parent)
                && !parent_chain_reaches(row.lane.as_str(), *parent, &by_lane)
        });
        if let Some(parent) = parent {
            children.entry(parent).or_default().push(row);
        } else {
            roots.push(row);
        }
    }
    roots.sort_by_key(|row| status_rank(row_state(row)));
    roots.into_iter().map(|row| make_lane(row, &children)).collect()
}

/// True when `lane` appears on the parent chain starting at `parent`, i.e.
/// linking `lane` under `parent` would close a cycle. The walk is capped at the
/// row count so a cycle that does not involve `lane` still terminates.
fn parent_chain_reaches<'a>(
    lane: &str,
    parent: &'a str,
    by_lane: &BTreeMap<&'a str, &'a AgentTreeRow>,
) -> bool {
    let mut current = Some(parent);
    let mut steps = 0;
    while let Some(id) = current {
        if id == lane {
            return true;
        }
        steps += 1;
        if steps > by_lane.len() {
            return false;
        }
        current = by_lane.get(id).and_then(|row| row.parent.as_deref());
    }
    false
}

// Roster role names an old daemon sends as display_name.
const ROLE_SEATS: [&str; 22] = [
    "frank-poteto-agent",
    "frank-poteto-agent-deep",
    "frank-lead",
    "lead",
    "frank-explorer",
    "frank-implementer",
    "frank-planner",
    "frank-reviewer-fast",
    "frank-reviewer",
    "frank-mechanical",
    "frank-owner",
    "frank-researcher",
    "frank-scout",
    "frank-diagnose",
    "frank-verifier",
    "frank-verifier-pot",
    "frank-report-writer",
    "frank-flake-triager",
    "frank",
    "poteto-agent",
    "frank-deep",
    "poteto-agent-deep",
];
fn effective_seat(row: &AgentTreeRow) -> Option<String> {
    row.seat.as_deref()
        .filter(|seat| !seat.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            row.display_name.as_deref().map(str::trim)
                .filter(|name| ROLE_SEATS.contains(name))
                .map(str::to_owned)
        })
}
fn make_lane(row: &AgentTreeRow, children: &HashMap<&str, Vec<&AgentTreeRow>>) -> Node {
    let mut nested = children.get(row.lane.as_str()).cloned().unwrap_or_default();
    nested.sort_by_key(|row| status_rank(row_state(row)));
    // Group the seat-bearing leaf children by seat. A seat with two or more
    // children becomes one batch line; a single child is its own named row. A
    // bare `task` child with no lane label is not an agent row and is dropped.
    let mut kids = Vec::new();
    let mut by_seat: BTreeMap<String, Vec<&AgentTreeRow>> = BTreeMap::new();
    for child in nested.iter().copied() {
        if is_nested_lane(child, children) {
            continue;
        }
        match effective_seat(child) {
            Some(seat) if seat == "task" && !has_lane_label(child) => {}
            Some(seat) => by_seat.entry(seat).or_default().push(child),
            // A seatless child is its own row (the mock shows empty-seat lanes
            // individually, `.design/mock-agents-tab.txt:18-22`).
            None => kids.push(worker_row(child)),
        }
    }
    for (seat, workers) in by_seat {
        match workers.as_slice() {
            [only] => kids.push(worker_row(only)),
            _ => kids.push(batch_node(row.lane.as_str(), &seat, workers)),
        }
    }
    // Lanes that carry their own children nest below the leaf rows.
    for child in nested.iter().copied() {
        if is_nested_lane(child, children) {
            kids.push(make_lane(child, children));
        }
    }
    kids.sort_by_cached_key(display_status_rank);
    node(row, Kind::Lane, kids)
}

/// True when `row` has children or is a Frank unit (a Frank unit is never folded into a
/// seat batch, so its task name stays visible).
fn is_nested_lane(row: &AgentTreeRow, children: &HashMap<&str, Vec<&AgentTreeRow>>) -> bool {
    children.get(row.lane.as_str()).is_some_and(|items| !items.is_empty())
        || effective_seat(row).is_some_and(|seat| seat.contains("poteto-agent") || seat == "frank" || seat == "frank-deep" || seat == "lead" || seat == "frank-lead")
}

/// A leaf child with no seat renders as its own row: the mock shows empty-seat
/// lanes individually (`.design/mock-agents-tab.txt:18-22`), so it is never
/// folded into a shared batch.
fn worker_row(row: &AgentTreeRow) -> Node {
    node(row, Kind::Worker, Vec::new())
}

/// A batch (Frank unit) node is synthetic: the daemon sends no row for it, so the
/// fields the batch row shows come from the workers it groups. `lane` is the
/// lane that owns the batch, so the id is unique per lane.
fn batch_node(lane: &str, seat: &str, mut workers: Vec<&AgentTreeRow>) -> Node {
    // The batch's state dots are its workers' dots in this order, so sort the
    // workers to put running first and completed last.
    workers.sort_by_key(|row| dot_rank(row_state(row)));
    let count = workers.len();
    // The batch's time is its members' time, shown as the row's age (see `batch_time`).
    let time = batch_time(&workers);
    // The strip renders `model <model>`, so borrow the first real model a worker
    // carries; a batch whose workers are all unmetered leaves the field empty.
    let model = workers.iter()
        .find_map(|row| row.model.clone().filter(|model| !model.is_empty()))
        .unwrap_or_default();
    let total = workers.iter().filter_map(|row| total_tokens(row)).reduce(u64::saturating_add);
    let short_seat = seat.strip_prefix("frank-").unwrap_or(seat);
    let worker_nodes = workers.into_iter()
        .map(|row| node(row, Kind::Worker, Vec::new()))
        .collect::<Vec<_>>();
    let state = derive_state(&worker_nodes.iter().map(|worker| worker.state).collect::<Vec<_>>());
    let id_seat = if seat.is_empty() { "-" } else { seat };
    Node {
        id: format!("batch/{lane}/{id_seat}/{count}"),
        kind: Kind::Batch,
        // Plain name only: `node_label` never reads a batch's `name`; it recomputes the drawn label
        // (with the progress counts) from the kids, so no count is computed here.
        name: format!("{count}x {short_seat}"),
        seat: short_seat.into(),
        state,
        tokens: total.map(compact_count).unwrap_or_default(),
        model,
        step: None,
        // `action` stays unused per Main's ruling: the batch strip shows
        // `dispatched <HH:MM>  seat <seat>  model <model>`, never an action.
        action: String::new(),
        error: String::new(),
        age: time,
        kids: worker_nodes,
        playbook: None,
        last_tool: None, streaming: None, machine: None, project: None, session_cwd: None,
        chat: None,
    }
}

/// State-dot order inside a batch: running, waiting, failed, completed.
fn dot_rank(state_value: &str) -> u8 {
    let key = state(state_value);
    if is_running(key) {
        return 0;
    }
    if is_waiting(key) {
        return 1;
    }
    match key {
        "fail" => 2,
        _ => 3,
    }
}

/// True when the row carries a lane label (a non-blank display name).
fn has_lane_label(row: &AgentTreeRow) -> bool {
    row.display_name.as_deref().is_some_and(|name| !name.trim().is_empty())
}

fn node(row: &AgentTreeRow, kind: Kind, kids: Vec<Node>) -> Node {
    let state = row_state(row);
    let error = row.error.as_deref()
        .filter(|error| !error.trim().is_empty())
        .map(frank_lanes::children::one_line)
        .unwrap_or_default();
    let action = match row.action.clone().filter(|action| !action.trim().is_empty()) {
        Some(action) => action,
        None if state == "fail" && !error.is_empty() => error.clone(),
        None => String::new(),
    };
    Node {
        id: row.lane.clone(),
        kind,
        name: row.display_name.as_deref().filter(|name| !name.trim().is_empty()).unwrap_or(&row.lane).to_owned(),
        seat: effective_seat(row).unwrap_or_default(),
        state,
        tokens: tokens(row),
        model: row.model.clone().unwrap_or_default(),
        step: row.step.clone(),
        action,
        error,
        age: row_time(&row.state, row.dispatched_at, row.duration_ms, row.last_activity_at),
        kids,
        playbook: row.playbook.clone(), project: row.project.clone(), session_cwd: row.session_cwd.clone(),
        last_tool: row.last_tool.clone(), streaming: row.streaming.clone(), machine: row.machine.clone(),
        chat: None,
    }
}

/// A standing chat's row (`frank roots add`): its label names it, its feed words and age are its action and age, and its
/// project colours it. `current` marks the chat on screen. Its agents are nested under it by `agent_roots`.
pub(super) fn chat_node(row: &AgentTreeRow, current: bool) -> Node {
    let mut chat = node(row, Kind::Lane, Vec::new());
    let project = chat_project(row);
    if let Some(label) = project_label(project) {
        chat.name = label;
    }
    chat.chat = Some(ChatMeta { project: canonical_project(project), current, session: row.lane.clone(), running: 0 });
    chat
}

/// The folder a standing chat's row takes its project from: its cwd, which the feed files the chat under, else its repo
/// folder (`row.project`) when it has no cwd.
pub(super) fn chat_project(row: &AgentTreeRow) -> &str {
    row.session_cwd.as_deref().or(row.project.as_deref()).unwrap_or_default()
}

/// Maps every lifecycle string the daemon can put on a row's `state` field to
/// the key `agents.rs` renders it by.
///
/// The daemon's canonical vocabulary is `running`/`completed`/`failed`
/// (`agent_tree.rs:41-44`, mirrored by
/// `orchestration.rs:1898-1915`). The tab also keeps the older spellings
/// (`answer`, `budgetexceeded`, `error`, `cancelled`, `streaming`) so a daemon
/// that predates the canonicalization still renders correctly instead of falling
/// through to `done`.
///
/// The terminal non-successes
/// `failed`/`error`/`budgetexceeded` take the failed `✗`, the same
/// classification `agent_tree.rs:53-54` makes for a non-`Answer` terminal. A
/// `cancelled` row keeps its own key, so the header does not count it as failed. A
/// word this build does not know — and `registered`, which no v2 daemon puts on
/// a row: an admission failure settles the lane `failed`, and a refusal before
/// admission leaves no row — is not evidence of a live lane, so it reads `done`
/// and cannot hold the Active view open; the All view still lists the row.
fn status_rank(state_value: &str) -> u8 {
    let key = state(state_value);
    if is_active(key) {
        return 0;
    }
    match key {
        "done" | "idle" => 1,
        "fail" => 2,
        _ => 3,
    }
}
/// A row that has not finished, or has one anywhere under it, ranks as active. A settled subtree ranks by its
/// children, or by its own state when it has none.
fn display_status_rank(node: &Node) -> u8 {
    if is_active(node.state) || node.kids.iter().any(|kid| display_status_rank(kid) == 0) {
        return 0;
    }
    node.kids.iter().map(|worker| status_rank(worker.state)).min().unwrap_or_else(|| status_rank(node.state))
}
/// The feed keys that draw a row as doing work: only an actively working lane (`run`).
pub(crate) fn is_running(key: &str) -> bool {
    matches!(key, "run")
}

/// The keys that draw a row as waiting outside its own work: children wait, build/gate/land wait,
/// a provider retry, an ask, or a stale working row.
pub(crate) fn is_waiting(key: &str) -> bool {
    matches!(key, "wait" | "retry" | "ask" | "children" | "build" | "gate" | "land" | "stale")
}

/// The keys of a row that has not finished: doing work or waiting. Such rows sort first, and a heading over
/// one never draws the done mark.
pub(crate) fn is_active(key: &str) -> bool {
    is_running(key) || is_waiting(key)
}

pub(crate) fn state(state: &str) -> &'static str {
    match state {
        "running" | "streaming" | "run" => "run",
        "gate" => "gate",
        // The feed's own word for a build-slot or gate wait keeps the wait glyph: the Waiting view,
        // the daemon tally supplies the `N waiting` count; rows retain the `waiting for …` phrase.
        "wait" => "wait",
        "children" => "children",
        "build" => "build",
        "land" => "land",
        "retry" => "retry",
        "ask" => "ask",
        "stale" => "stale",
        "idle" => "idle",
        "answer" | "done" | "completed" => "done",
        "cancelled" => "cancelled",
        "failed" | "error" | "fail" | "budget" | "budgetexceeded" => "fail",
        _ => "done",
    }
}

/// Per-row TOTAL tokens: input + output only. `cached_tokens` is deliberately
/// excluded — it is a subset of the input count on the wire, so adding it would
/// double count, and Main ruled it is not displayed. It is not dropped: the
/// value lives on `AgentTreeRow::cached_tokens`, the row data the daemon sends
/// and this fold reads. `Node` has no field for it and this lane may not edit
/// `agents.rs` to add one.
fn tokens(row: &AgentTreeRow) -> String {
    total_tokens(row).map(compact_count).unwrap_or_default()
}

fn total_tokens(row: &AgentTreeRow) -> Option<u64> {
    sum_tokens(row.input_tokens, row.output_tokens)
}

/// A row's total tokens: both counts summed (saturating), or the one that is present, or `None`.
pub fn sum_tokens(input: Option<u64>, output: Option<u64>) -> Option<u64> {
    match (input, output) {
        (Some(input), Some(output)) => Some(input.saturating_add(output)),
        (Some(input), None) => Some(input),
        (None, Some(output)) => Some(output),
        (None, None) => None,
    }
}

pub(super) fn compact_count(value: u64) -> String {
    if value >= 1_000_000 { format!("{:.1}m", value as f64 / 1_000_000.0) }
    else if value >= 1_000 { format!("{:.1}k", value as f64 / 1_000.0) }
    else { value.to_string() }
}

pub fn age(dispatched_at: Option<DateTime<Utc>>) -> String {
    dispatched_at.map(|at| {
        let seconds = Utc::now().signed_duration_since(at).num_seconds().max(0) as u64;
        span_text(seconds)
    }).unwrap_or_default()
}

/// A span in whole seconds as the Agents tab writes a time: `{n}s` under a minute, then `{m}m`.
fn span_text(seconds: u64) -> String {
    if seconds < 60 { format!("{seconds}s") } else { format!("{}m", seconds / 60) }
}

/// Whether a row's run is over, by the state word the feed gives it.
fn settled(state: &str) -> bool {
    matches!(state, "completed" | "failed" | "cancelled" | "budget")
}

fn quiet_secs(last_activity_at: Option<DateTime<Utc>>) -> Option<u64> {
    last_activity_at.map(|at| Utc::now().signed_duration_since(at).num_seconds().max(0) as u64)
}

/// True when the configured idle threshold is on and `last_activity_at` is at least that old.
fn stale(last_activity_at: Option<DateTime<Utc>>) -> bool {
    let idle = crate::ui::config::agents_idle_secs();
    idle > 0 && quiet_secs(last_activity_at).is_some_and(|secs| secs >= idle)
}

/// The display state key for a row: its normalized feed state, with a working (`run`) row that has been
/// quiet past `panel.agentsIdleSecs` shown as `stale` when `panel.waitingView` is on.
pub(crate) fn row_state(row: &AgentTreeRow) -> &'static str {
    if !crate::ui::config::waiting_view() {
        return state(&row.state);
    }
    let key = state(&row.state);
    if key == "run" && stale(row.last_activity_at) { "stale" } else { key }
}

/// A working row's time: how long ago its lane last did something, or its dispatch age while no activity is known.
fn working_time(dispatched_at: Option<DateTime<Utc>>, last_activity: Option<DateTime<Utc>>) -> String {
    quiet_secs(last_activity).map_or_else(|| age(dispatched_at), span_text)
}

/// A row's time. With `panel.waitingView` off, a settled row shows its final run time, a working row its
/// `working_time` and any other row its dispatch age. With it on, a working row shows its `working_time` unless
/// it is stale; a waiting row shows `wait`, or `idle <span>` once it is stale. A settled row with no final time
/// shows none.
fn row_time(
    raw_state: &str,
    dispatched_at: Option<DateTime<Utc>>,
    duration_ms: Option<u64>,
    last_activity: Option<DateTime<Utc>>,
) -> String {
    if !crate::ui::config::waiting_view() {
        if state(raw_state) == "run" {
            return working_time(dispatched_at, last_activity);
        }
        if !settled(raw_state) {
            return age(dispatched_at);
        }
        return duration_ms.map(|ms| span_text(ms / 1000)).unwrap_or_default();
    }
    if settled(raw_state) {
        return duration_ms.map(|ms| span_text(ms / 1000)).unwrap_or_default();
    }
    let key = state(raw_state);
    match key {
        "run" | "stale" => match quiet_secs(last_activity) {
            Some(secs) if stale(last_activity) || key == "stale" => format!("idle {}", span_text(secs)),
            _ if key == "stale" => "idle".to_owned(),
            _ => working_time(dispatched_at, last_activity),
        },
        key if is_waiting(key) => match quiet_secs(last_activity) {
            Some(secs) if stale(last_activity) => format!("idle {}", span_text(secs)),
            _ => "wait".to_owned(),
        },
        _ => age(dispatched_at),
    }
}

/// A batch's time. Once every member has settled it is the span from the oldest dispatch to the last member's
/// final time, so it stops with the batch. With `panel.waitingView` off it is otherwise the age of the oldest
/// member's dispatch. With it on, it is the age of the oldest working member's dispatch while one works; when
/// the unsettled members all wait or are stale, it is `idle <span>` once the newest activity among the unsettled
/// members is past the idle threshold, else `wait`.
fn batch_time(workers: &[&AgentTreeRow]) -> String {
    if workers.iter().all(|row| settled(&row.state)) {
        let start = workers.iter().filter_map(|row| row.dispatched_at).min();
        let end = workers.iter()
            .filter_map(|row| row.dispatched_at.zip(row.duration_ms))
            .map(|(at, ms)| at + chrono::Duration::milliseconds(ms as i64))
            .max();
        return match (start, end) {
            (Some(start), Some(end)) => span_text((end - start).num_seconds().max(0) as u64),
            _ => String::new(),
        };
    }
    if !crate::ui::config::waiting_view() {
        return age(workers.iter().filter_map(|row| row.dispatched_at).min());
    }
    if workers.iter().any(|row| row_state(row) == "run") {
        let oldest_working = workers
            .iter()
            .filter(|row| row_state(row) == "run")
            .filter_map(|row| row.dispatched_at)
            .min();
        return age(oldest_working);
    }
    match workers.iter()
        .filter(|row| !settled(&row.state))
        .filter_map(|row| row.last_activity_at)
        .max()
    {
        Some(newest) => match quiet_secs(Some(newest)) {
            Some(secs) if stale(Some(newest)) => format!("idle {}", span_text(secs)),
            _ => "wait".to_owned(),
        },
        None => "wait".to_owned(),
    }
}

