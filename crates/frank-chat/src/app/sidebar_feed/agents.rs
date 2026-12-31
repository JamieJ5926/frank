//! v2's agent roster as old Frank's Agents tab: this session's own tree, then every other lane the
//! daemon holds, published through the tab's own snapshot entry point.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use chrono::{DateTime, Duration, Utc};
use frank_chat_look::ChatLook;
use frank_panel::tabs::agents::request_text;
use frank_panel_wire::listed::{listed_lanes, newest};
use frank_panel_wire::model_with_thinking;
use frank_panel_wire::{
    AgentInfo, AgentRequest, BuildStep, LaneActivity, LaneInfo, ProjectInfo, SessionPhase,
    SessionRowView, SubagentState, WhereRuns,
};
use frank_sidebar::{
    OrchestratedAgentSnapshot, FrankStage, publish_host_snapshot, publish_machine_rows,
    publish_root_snapshots,
};
use frank_tools_lanes::tools::task::tool_summary;
use frank_types::AgentSection;
use frank_types::LaneState;
use frank_types::LaneTool;

use super::super::Ui;
use crate::tab_mode::lane_view;

mod cache;
mod inputs;
mod roster;
use cache::RowCache;
use inputs::Inputs;
use roster::{lane_times, local_start, note_machine, roster_row};

/// Old Frank's root lane id. `agent_roots::build_root_nodes` reads it for the host root's model
/// and never lists it as a Frank unit, so the session's own lane takes it rather than its session id.
const ROOT_LANE: &str = "main";

/// What the feed holds between paints.
struct Held {
    /// The start each child was first seen with, keyed by its lane id. v2 reports how long a child
    /// has run, not when it started, so the start is estimated once and then held: re-deriving it
    /// on every paint would walk the dispatch time the detail strip draws forward as the clock
    /// moves.
    starts: BTreeMap<String, Start>,
    /// What the rows on the tab were built from. The rows are a function of these, `starts` and the
    /// live waits, so a paint whose inputs equal them has nothing new to publish.
    built_from: Option<Inputs>,
    /// Each lane's built row, so a rebuild formats only the rows whose own records moved.
    cache: RowCache,
    /// The Frank unit lanes this feed has published, so a Frank unit row that first appears later can flash once.
    /// None until the first publish.
    frank_seen: Option<HashSet<String>>,
    /// This process's `machine.name`, empty when unset.
    machine_name: String,
}

static HELD: LazyLock<Mutex<Held>> = LazyLock::new(|| {
    Mutex::new(Held {
        starts: BTreeMap::new(),
        built_from: None,
        cache: RowCache::default(),
        frank_seen: None,
        machine_name: String::new(),
    })
});

/// Records this machine's `machine.name` for a host with no docked chat (`frank panel`, `frank --tab`).
pub(crate) fn record_machine(settings: &frank_settings::Settings) {
    note_machine(&HELD, settings);
}

/// Publishes the Agents rows. Returns true when a Frank unit row first appeared (see `note_frank_rows`).
pub(super) fn publish(ui: &Ui<'_>, waiting_view: bool) -> bool {
    let Some(document) = ui.document.as_ref() else {
        return false;
    };
    let model = model_with_thinking(&document.model.id, document.model.thinking_level.as_deref());
    note_machine(&HELD, ui.loaded_settings);
    // The daemon's held sessions come from the feed, not the chat's own document, which lists the
    // chat's saved sessions. Only the registered roots become rows (`ui.daemon_roots`). The chat's own
    // root, when it is one, is the host root's row (`publish_state` takes it out of the rest).
    let own = document.session.id.as_deref();
    // A finished lane whose result nobody needs any more is not listed: the rule Home shares (`listed_lanes`).
    let listed = listed(
        document.lanes.as_deref().unwrap_or_default(),
        &ui.daemon_lanes,
        document.agents.as_deref().unwrap_or_default(),
    );
    let appeared = publish_state(
        own,
        Some(model.as_str()),
        Sources {
            lanes: &listed.lanes,
            agents: &listed.agents,
            roster: &listed.roster,
            index_lanes: document.lanes.as_deref().unwrap_or_default(),
            index_agents: document.agents.as_deref().unwrap_or_default(),
            sessions: ui.daemon_roots.as_slice(),
            projects: document.projects.as_deref().unwrap_or_default(),
            waiting_view,
        },
        document.where_runs.as_ref(),
        &ui.look.theme,
    );
    publish_progress(ui);
    appeared
}

/// Publishes only the Frank unit stages the progress display reads (the Agents bars or rail, and the Strip-mode
/// HUD line). The Agents tab rows are not touched. Runs when something shows progress (`progress_wanted`)
/// even while the Agents tab is not drawn, so the strip never freezes at a value the column last painted.
pub(super) fn publish_progress(ui: &Ui<'_>) {
    let Some(document) = ui.document.as_ref() else {
        return;
    };
    produce_progress(
        document.lanes.as_deref().unwrap_or_default(),
        document.agents.as_deref().unwrap_or_default(),
    );
}

/// The lanes one publish reads: the daemon's lanes and agents, and the roster the tab lists besides. `index_*`
/// is the whole feed the transcript index reads, unfiltered, so a hidden lane still links its revive.
pub(crate) struct Sources<'a> {
    pub(crate) lanes: &'a [LaneInfo],
    pub(crate) agents: &'a [AgentInfo],
    pub(crate) roster: &'a [LaneInfo],
    pub(crate) index_lanes: &'a [LaneInfo],
    pub(crate) index_agents: &'a [AgentInfo],
    /// The registered roots the daemon holds (see `root_sessions`), each listed as a row.
    pub(crate) sessions: &'a [SessionRowView],
    /// The daemon feed's resolved project table: each project's name and colour, and its owning chat.
    pub(crate) projects: &'a [ProjectInfo],
    /// Whether the Waiting view is on (`panel.waitingView`): the rows name each lane's activity only then.
    pub(crate) waiting_view: bool,
}

/// The Agents rows' inputs at this moment, through the `listed_lanes` rule Home shares. A lane the rule hides
/// takes its agent records with it, so no hidden row comes back from an agent record.
pub(crate) struct Listed {
    pub(crate) lanes: Vec<LaneInfo>,
    pub(crate) roster: Vec<LaneInfo>,
    pub(crate) agents: Vec<AgentInfo>,
}

/// Runs the rule once, over the daemon's roster, or over the document's lanes while there is no roster. Each kept
/// lane carries the parent the rule draws it under. A lane the rule did not read, the chat's own row, stays as it is.
pub(crate) fn listed(lanes: &[LaneInfo], roster: &[LaneInfo], agents: &[AgentInfo]) -> Listed {
    let feed = if roster.is_empty() { lanes } else { roster };
    let shown: HashMap<&str, Option<&str>> =
        listed_lanes(feed, &lane_view::opened(), super::home::now_ms())
            .into_iter()
            .map(|row| (row.lane.id.as_str(), row.parent))
            .collect();
    let read: HashMap<&str, &LaneInfo> =
        feed.iter().map(|lane| (lane.id.as_str(), lane)).collect();
    let kept = |all: &[LaneInfo]| -> Vec<LaneInfo> {
        all.iter()
            .filter_map(|lane| {
                let parent = match shown.get(lane.id.as_str()) {
                    Some(parent) => parent.map(str::to_owned),
                    None if read.contains_key(lane.id.as_str()) => return None,
                    None => lane.parent.clone(),
                };
                Some(LaneInfo {
                    parent,
                    ..lane.clone()
                })
            })
            .collect()
    };
    let successor = successors(lanes, roster);
    let agents = agents
        .iter()
        .filter_map(|agent| {
            let own = agent_lane(agent);
            let last = newest(&successor, own);
            let Some(parent) = shown.get(last) else {
                // A child just started runs before the feed holds its lane, and a `task` child with no lane has no
                // lane row to judge it by: the daemon's roster keeps it. A settled record whose lane the feed has
                // dropped goes with it.
                let starting =
                    matches!(agent.state, SubagentState::Running) && !read.contains_key(last);
                return (agent.lane.is_none() || starting).then(|| agent.clone());
            };
            let mut agent = agent.clone();
            // A row takes its record's parent before its lane's, so a record that named the lane's parent moves too.
            if read
                .get(own)
                .or_else(|| read.get(last))
                .is_some_and(|lane| lane.parent == agent.parent)
            {
                agent.parent = parent.map(str::to_owned);
            }
            Some(agent)
        })
        .collect();
    Listed {
        lanes: kept(lanes),
        roster: kept(roster),
        agents,
    }
}

/// The Agents tab's rows from one feed: the session, its model and its `Sources`. The chat's paint and
/// `frank --tab` both publish through here. Returns true when a Frank unit row first appeared since the last publish.
pub(crate) fn publish_state(
    session: Option<&str>,
    model: Option<&str>,
    sources: Sources<'_>,
    where_runs: Option<&WhereRuns>,
    look: &ChatLook,
) -> bool {
    let Sources {
        lanes,
        agents,
        roster,
        index_lanes,
        index_agents,
        sessions,
        projects,
        waiting_view,
    } = sources;
    // The project registry the sidebar names and colours its rows by. Set before the unchanged-rows
    // return below, so every publish carries the daemon's current table.
    frank_sidebar::set_projects(
        projects
            .iter()
            .map(|project| frank_sidebar::ProjectEntry {
                folder: project.folder.clone(),
                folders: project.folders.clone(),
                name: project.name.clone(),
                colour: project.colour,
                chat: project.chat.clone(),
            })
            .collect(),
    );
    // The column's lane view reads each row's transcript path from this feed. Rebuilt before the
    // unchanged-rows return below, so the index follows every publish.
    lane_view::remember(index_lanes, index_agents, sessions);
    let root = Root {
        session,
        model: model.filter(|id| !id.trim().is_empty()),
        waiting_view,
        roots: sessions,
    };
    // The host model is set on every publish, so a model that disappears clears.
    frank_sidebar::set_host_model(root.model.map(str::to_owned));
    // The clock the rows' ages are read from.
    let now = Utc::now();
    let mut guard = HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let held = &mut *guard;
    if held
        .built_from
        .as_ref()
        .is_some_and(|inputs| inputs.are(&root, &sources, where_runs, &held.starts, now, look))
    {
        return false;
    }
    held.cache.cut_at(look.task_last_tool_chars);
    let rows = rows(held, &root, lanes, agents, roster, now, look);
    let machines = machine_rows(held, lanes, &rows, where_runs, look, root.waiting_view, now);
    // Each registered root is a row of its own, not a lane: a root no lane or agent is. The caller leaves out
    // a docked chat's own root, which is its ROOT_LANE row.
    let registered: Vec<OrchestratedAgentSnapshot> = sessions
        .iter()
        .filter(|row| {
            Some(row.id.as_str()) != session
                && !lanes.iter().chain(roster).any(|lane| lane.id == row.id)
                && !agents.iter().any(|agent| agent_lane(agent) == row.id)
        })
        .map(session_row)
        .collect();
    let current = sessions
        .iter()
        .find(|row| Some(row.id.as_str()) == session)
        .map(session_row);
    // A child the roster has dropped takes its estimate with it, so the map cannot grow across a
    // session's whole run.
    let live = rows
        .iter()
        .map(|row| row.lane.as_str())
        .chain(
            machines
                .iter()
                .flat_map(|(_, _, rows)| rows.iter().map(|row| row.lane.as_str())),
        )
        .collect::<HashSet<_>>();
    held.starts.retain(|lane, _| live.contains(lane.as_str()));
    held.cache.retain(&live);
    // Read after the rows, which may have added or dropped a start.
    held.built_from = Some(Inputs::of(
        &root,
        &sources,
        where_runs,
        &held.starts,
        now,
        look,
    ));
    let appeared = note_frank_rows(&mut held.frank_seen, &rows);
    drop(guard);
    publish_machine_rows(machines);
    publish_host_snapshot(rows);
    publish_root_snapshots(registered, current);
    appeared
}

/// The running top-level peer lanes that the chat's own tree does not list (`listed` is the tree's
/// rows), grouped by host in name order as `(host, glyph, rows)`. A peer child is not drawn here: it
/// nests under its placed row in `rows`. A row's start is held on the child clock, so it reads the
/// time since this chat first saw the lane running. The glyph is the machine's `WhereRuns` entry,
/// empty when it has none. With `panel.waitingView` on each peer row takes its lane's activity projection.
fn machine_rows(
    held: &mut Held,
    lanes: &[LaneInfo],
    listed: &[OrchestratedAgentSnapshot],
    where_runs: Option<&WhereRuns>,
    look: &ChatLook,
    waiting_view: bool,
    now: DateTime<Utc>,
) -> Vec<(String, String, Vec<OrchestratedAgentSnapshot>)> {
    let own: HashSet<&str> = listed.iter().map(|row| row.lane.as_str()).collect();
    let mut groups: BTreeMap<&str, Vec<OrchestratedAgentSnapshot>> = BTreeMap::new();
    for lane in lanes {
        if !(lane.is_peer() && lane.parent.is_none())
            || own.contains(lane.id.as_str())
            || lane_state(lane.state) != "running"
        {
            continue;
        }
        let mut row = held.cache.row(&lane.id, false, Some(lane), None, None, || {
            roster_row(lane, look)
        });
        row.dispatched_at = start_in(&mut held.starts, &lane.id, None, true, None);
        if waiting_view {
            if let Some(activity) = lane.activity.as_ref() {
                activity_row(&mut row, activity, waiting_view, lane.wait_reason.as_deref(), false, now);
            }
            if row.last_tool.is_none() {
                row.last_tool = lane.wait_reason.clone();
            }
        }
        groups.entry(lane.host.as_str()).or_default().push(row);
    }
    groups
        .into_iter()
        .map(|(host, rows)| {
            let glyph = where_runs
                .and_then(|runs| runs.lanes.iter().find(|count| count.host == host))
                .map(|count| count.glyph.clone())
                .unwrap_or_default();
            (host.to_owned(), glyph, rows)
        })
        .collect()
}

/// Records the Frank unit lanes in `rows` and reports whether one is new. A Frank unit row is one whose seat is a
/// Frank unit seat. The first call stores the Frank unit lanes it sees and reports nothing, so rows already there
/// at the first publish do not flash; a later call reports true when it adds a Frank unit lane the set
/// lacks.
fn note_frank_rows(seen: &mut Option<HashSet<String>>, rows: &[OrchestratedAgentSnapshot]) -> bool {
    let frank_units = rows
        .iter()
        .filter(|row| row.seat.as_deref().is_some_and(frank_sidebar::is_unit_seat));
    let Some(seen) = seen else {
        *seen = Some(frank_units.map(|row| row.lane.clone()).collect());
        return false;
    };
    let mut appeared = false;
    for row in frank_units {
        appeared |= seen.insert(row.lane.clone());
    }
    appeared
}

/// The chat this column belongs to: its session id and the model it runs. The document's lanes are
/// the daemon's whole roster in admission order, so the chat's own row is found by this id, never
/// by position.
struct Root<'a> {
    session: Option<&'a str>,
    model: Option<&'a str>,
    waiting_view: bool,
    /// The daemon's held sessions: a registered root is a chat row a top-level agent row can nest under.
    roots: &'a [SessionRowView],
}

/// The chat's own tree: its session as ROOT_LANE, then every child whose parent chain reaches the
/// session. A `task` child of the chat reaches the document twice: the daemon lane it runs on, and
/// the session's agent row naming that lane (`PanelFeed::agents`). The lane carries cost and the
/// last lifecycle word; the agent row carries the role, the last event and how long it has run.
/// One row per child, keyed by the child's lane id so a child both sides know is listed once.
/// With no session id it lists the roster only (see the no-session comment in `rows`).
fn rows(
    held: &mut Held,
    root: &Root<'_>,
    lanes: &[LaneInfo],
    agents: &[AgentInfo],
    roster: &[LaneInfo],
    now: DateTime<Utc>,
    look: &ChatLook,
) -> Vec<OrchestratedAgentSnapshot> {
    // No session id is the `frank --tab` feed: its document names no chat, so the root row is
    // left out and every lane is listed as a roster row.
    let own = root
        .session
        .and_then(|session| lanes.iter().find(|lane| lane.id == session));
    let successor = successors(lanes, roster);
    let mut tree: Vec<&str> = root.session.into_iter().collect();
    for agent in agents {
        let id = newest(&successor, agent_lane(agent));
        if agent
            .parent
            .as_deref()
            .is_some_and(|parent| tree.contains(&parent))
            && !tree.contains(&id)
        {
            tree.push(id);
        }
    }
    // Lanes arrive in admission order, so a parent is in the tree before its children are read.
    for lane in lanes {
        let id = newest(&successor, lane.id.as_str());
        if lane
            .parent
            .as_deref()
            .is_some_and(|parent| tree.contains(&parent))
            && !tree.contains(&id)
        {
            tree.push(id);
        }
    }
    let (input_tokens, output_tokens, cached_tokens) = token_split(own);
    let (dispatched_at, duration_ms) = own.map(lane_times).unwrap_or_default();
    let mut rows = Vec::with_capacity(tree.len() + roster.len());
    if root.session.is_some() {
        rows.push(OrchestratedAgentSnapshot {
            lane: ROOT_LANE.to_owned(),
            parent: None,
            session_id: None,
            seat: own.map(|lane| lane.seat.clone()),
            model: own
                .and_then(lane_model)
                .or_else(|| root.model.map(str::to_owned)),
            step: own.and_then(step_mark),
            // No lane row backs the session yet, so this placeholder is a synthetic row with no
            // real lane: it reads settled, so it cannot hold the Active view open. When the session's
            // lane arrives, the row carries its state again.
            state: own
                .map_or("completed", |lane| lane_state(lane.state))
                .to_owned(),
            input_tokens,
            output_tokens,
            cached_tokens,
            cost_usd: own.and_then(|lane| lane.cost_micros).map(micros_usd),
            dispatched_at,
            duration_ms,
            last_activity_at: own
                .and_then(|lane| lane.last_activity_ms)
                .and_then(activity_at),
            action: own.and_then(|lane| non_empty(&lane.action)),
            last_tool: last_tool(own.and_then(|lane| lane.last_tool.as_ref()), look),
            streaming: None,
            display_name: None,
            section: AgentSection::default(),
            error: own
                .and_then(|lane| lane.error.as_deref())
                .and_then(non_empty),
            revivable: own.is_some_and(|lane| lane.revivable),
            playbook: own.and_then(|lane| lane.playbook.clone()),
            machine: own.and_then(|lane| non_empty(&lane.host)),
            project: own.and_then(|lane| lane.project.clone()),
            session_cwd: own.and_then(|lane| lane.session_cwd.clone()),
        });
    }
    let mut listed: HashSet<&str> = HashSet::with_capacity(tree.len() + roster.len());
    listed.insert(ROOT_LANE);
    // The session's own lane is the root row, so it is not listed again as a roster row.
    listed.extend(root.session);
    // The first record of each lane id, the roster's lane ahead of the document's.
    let mut lane_of: HashMap<&str, &LaneInfo> = HashMap::new();
    for lane in roster.iter().chain(lanes) {
        lane_of.entry(lane.id.as_str()).or_insert(lane);
    }
    let mut agent_of: HashMap<&str, &AgentInfo> = HashMap::new();
    for agent in agents {
        agent_of
            .entry(newest(&successor, agent_lane(agent)))
            .or_insert(agent);
    }
    for id in tree.iter().skip(1) {
        let lane = lane_of.get(id).copied();
        let agent = agent_of.get(id).copied();
        let running = lane.is_some_and(|lane| lane_state(lane.state) == "running");
        let lane_start = lane.and_then(|lane| local_start(lane, &held.machine_name));
        let start = start_in(
            &mut held.starts,
            id,
            own_record(agent, id).and_then(|own| own.duration_ms),
            running,
            lane_start,
        );
        listed.insert(id);
        rows.push(held.cache.row(id, true, lane, agent, start, || {
            child_row(id, start, lane, agent, look)
        }));
    }
    // Every lane outside the chat's own tree is a roster row after the tree: the document's lanes, then
    // the roster's lanes it lacks. A top-level peer lane is drawn under its machine root instead
    // (`machine_rows`); a peer child is a roster row and nests under its parent row in the fold. Each
    // lane is listed once; `listed` holds the ids already in `rows`, so the check is a lookup and not a
    // scan of every row.
    // A lane a revive replaced is not listed: its successor is, in the place the chain holds in the tree.
    for lane in lanes
        .iter()
        .chain(roster)
        .filter(|lane| !(lane.is_peer() && lane.parent.is_none()))
        .filter(|lane| !successor.contains_key(lane.id.as_str()))
    {
        if listed.insert(lane.id.as_str()) {
            let mut row = held.cache.row(&lane.id, false, Some(lane), None, None, || {
                roster_row(lane, look)
            });
            if lane.is_peer() {
                let running = lane_state(lane.state) == "running";
                row.dispatched_at = start_in(&mut held.starts, &lane.id, None, running, None);
            }
            rows.push(row);
        }
    }
    // The session's own row is published as ROOT_LANE, so a row parented on the session's id has
    // no parent row to hang under. The session link moves from `parent` to `session_id`, and the
    // tab groups these rows under `This chat`.
    for row in rows.iter_mut().filter(|row| {
        root.session
            .is_some_and(|session| row.parent.as_deref() == Some(session))
    }) {
        row.session_id = row.parent.take();
    }
    // A top-level row the daemon says a chat started belongs to that chat's row, so it nests under it. An owner
    // that is neither this chat nor a registered root stays unowned: the row remains in Running.
    for row in rows.iter_mut().filter(|row| row.session_id.is_none() && row.parent.is_none()) {
        let owner = lane_of
            .get(row.lane.as_str())
            .and_then(|lane| lane.session.clone())
            .or_else(|| {
                agent_of
                    .get(row.lane.as_str())
                    .and_then(|agent| agent.session.clone())
            });
        if let Some(o) = owner.filter(|o| {
            Some(o.as_str()) == root.session
                || root
                    .roots
                    .iter()
                    .any(|session| session.root.is_some() && session.id == *o)
        }) {
            row.session_id = Some(o);
        }
    }
    // A running lane's activity is the state it is in now; a settled row keeps its word. The session's own lane
    // is the root row. A child reads its lane's activity first, then its agent row's.
    let mut activities: HashMap<&str, &LaneActivity> = HashMap::new();
    for lane in lanes.iter().chain(roster) {
        if let Some(activity) = &lane.activity {
            activities.insert(lane.id.as_str(), activity);
        }
    }
    for agent in agents {
        if let Some(activity) = &agent.activity {
            activities
                .entry(agent.lane.as_deref().unwrap_or(agent.id.as_str()))
                .or_insert(activity);
        }
    }
    for row in rows.iter_mut().filter(|row| row.state == "running") {
        let id = if row.lane == ROOT_LANE {
            root.session
        } else {
            Some(row.lane.as_str())
        };
        // The root row is listed under ROOT_LANE, so it finds no lane here: no reply line, no wait reason.
        let lane = lane_of.get(row.lane.as_str()).copied();
        let reason = lane.and_then(|lane| lane.wait_reason.as_deref());
        if let Some(activity) = id.and_then(|id| activities.get(id).copied()) {
            let replying = lane.and_then(super::home::live_tail).is_some();
            activity_row(row, activity, root.waiting_view, reason, replying, now);
        }
        // A row with no tool call draws its wait reason on the tool line, with the Waiting view on or off.
        if row.last_tool.is_none() {
            row.last_tool = reason.map(str::to_owned);
        }
    }
    rows
}

/// The daemon's held sessions that are registered roots: the only sessions the Agents tab lists. The
/// feed carries every held session, so this keeps the few roots and drops the rest once per publish.
pub(crate) fn root_sessions(sessions: &[SessionRowView]) -> Vec<SessionRowView> {
    sessions
        .iter()
        .filter(|session| session.root.is_some())
        .cloned()
        .collect()
}

/// A held root session as a parentless Agents row, named by its root's label. Its state word is `wait`
/// for a question or an approval, `running` while its phase is active, else `idle`, the word that draws
/// the idle mark.
pub(super) fn activity_at(ms: u64) -> Option<DateTime<Utc>> {
    i64::try_from(ms)
        .ok()
        .and_then(DateTime::<Utc>::from_timestamp_millis)
}

fn session_row(session: &SessionRowView) -> OrchestratedAgentSnapshot {
    // The row's colour key is its repository root; `session_cwd` stays the chat's own directory.
    let cwd = session.project.clone();
    let project = session.repo_dir.clone().unwrap_or_else(|| {
        if cwd.is_empty() {
            String::new()
        } else {
            frank_rpc::project::project_root(std::path::Path::new(&cwd))
                .to_string_lossy()
                .into_owned()
        }
    });
    let state = if session.asking
        || matches!(
            session.state,
            SessionPhase::AwaitingApproval | SessionPhase::WaitingOnAsk
        ) {
        "wait"
    } else if session.state.is_active() {
        "running"
    } else {
        "idle"
    };
    OrchestratedAgentSnapshot {
        lane: session.id.clone(),
        parent: None,
        session_id: None,
        seat: None,
        model: session.model.clone(),
        step: None,
        state: state.to_owned(),
        input_tokens: None,
        output_tokens: None,
        cached_tokens: None,
        cost_usd: None,
        // The row's age counts from the session's last activity, idle or not.
        dispatched_at: i64::try_from(session.last_event_ms)
            .ok()
            .filter(|ms| *ms > 0)
            .and_then(DateTime::<Utc>::from_timestamp_millis),
        duration_ms: None,
        last_activity_at: None,
        action: phase_words(session).map(str::to_owned),
        last_tool: None,
        streaming: None,
        display_name: session.root.as_ref().map(|root| root.label.clone()),
        section: AgentSection::default(),
        error: None,
        revivable: false,
        playbook: None,
        machine: None,
        project: Some(project),
        session_cwd: Some(cwd),
    }
}

/// The few plain words a standing chat's row says it is doing, from its phase. Idle and unloaded say nothing: the
/// row then reads `waiting on agents` while it has agents running, else `quiet`.
fn phase_words(session: &SessionRowView) -> Option<&'static str> {
    match session.state {
        SessionPhase::AwaitingApproval => Some("needs your approval"),
        SessionPhase::WaitingOnAsk => Some("waiting for you"),
        _ if session.asking => Some("waiting for you"),
        SessionPhase::Generating => Some("replying"),
        SessionPhase::Reading => Some("reading"),
        SessionPhase::Running => Some("working"),
        SessionPhase::Queued => Some("queued"),
        SessionPhase::Error => Some("stopped on an error"),
        SessionPhase::CutOff => Some("reply cut off"),
        SessionPhase::Idle | SessionPhase::Unloaded | SessionPhase::Unknown => None,
    }
}

/// What a running lane's activity shows as. The Agents rows and Home's state column both take it from
/// `ActivityWord::of`, so one lane reads alike in both.
pub(super) enum ActivityWord {
    Running,
    Wait,
    Children,
    Build,
    Gate,
    Land,
    Retry,
    Ask,
}

impl ActivityWord {
    /// A wait reason stands for plain work: the lane waits now.
    pub(super) fn of(activity: &LaneActivity, reason: Option<&str>) -> Self {
        match activity {
            LaneActivity::Working { job: None } if reason.is_none() => Self::Running,
            LaneActivity::Working { .. } | LaneActivity::QueuedBuildSlot { .. } => Self::Wait,
            LaneActivity::WaitingChildren { .. } => Self::Children,
            LaneActivity::Building { .. } => Self::Build,
            LaneActivity::Gating { .. } => Self::Gate,
            LaneActivity::Landing => Self::Land,
            LaneActivity::WaitingProvider { .. } => Self::Retry,
            LaneActivity::WaitingUser => Self::Ask,
        }
    }

    /// The Agents row's feed word.
    fn feed(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Wait => "wait",
            Self::Children => "children",
            Self::Build => "build",
            Self::Gate => "gate",
            Self::Land => "land",
            Self::Retry => "retry",
            Self::Ask => "ask",
        }
    }
}

/// The feed word and action a row shows for its lane's activity. With the Waiting view on, every activity
/// names its state, and its action is `LaneActivity::text`, which carries the wait reason where one is set. Plain
/// work on a lane writing a reply keeps the row's own line, unless a wait reason is set: the lane waits now, so a
/// reply line still on its row is from before the wait. Off, the
/// approved look keeps the two words it always drew: a gate hold, and a landing wait on a running lane.
fn activity_row(
    row: &mut OrchestratedAgentSnapshot,
    activity: &LaneActivity,
    waiting_view: bool,
    reason: Option<&str>,
    replying: bool,
    now: DateTime<Utc>,
) {
    if !waiting_view {
        match activity {
            LaneActivity::Landing if row.state == "running" => {
                row.state = "wait".to_owned();
                row.action = Some("waiting for landing".to_owned());
            }
            _ => {}
        }
        return;
    }
    row.state = ActivityWord::of(activity, reason).feed().to_owned();
    if replying && reason.is_none() && matches!(activity, LaneActivity::Working { job: None }) {
        return;
    }
    row.action = Some(activity.text(reason, now.timestamp_millis().max(0) as u64));
}

/// The lane an agent record speaks for: its lane, or its own id for a record with no lane.
fn agent_lane(agent: &AgentInfo) -> &str {
    agent.lane.as_deref().unwrap_or(agent.id.as_str())
}

/// The record a child row speaks for: the one whose own lane is `id`. A record that names a lane a revive
/// replaced describes that older run, so it gives the row its parent and seat but no state or progress.
fn own_record<'a>(agent: Option<&'a AgentInfo>, id: &str) -> Option<&'a AgentInfo> {
    agent.filter(|agent| agent_lane(agent) == id)
}

/// A child's state word: a running roster lane outranks a settled record.
fn child_state(own: Option<&AgentInfo>, lane: Option<&LaneInfo>) -> &'static str {
    match (own, lane) {
        (_, Some(lane)) if lane.state == LaneState::Running => "running",
        (Some(own), _) if !matches!(own.state, SubagentState::Running) => agent_state(own.state),
        (_, Some(lane)) => lane_state(lane.state),
        (_, None) => "completed",
    }
}

/// Each lane a revive replaced, keyed by that lane and valued by the lane that revived it. A revive names the
/// lane it replaced, so the Agents tab draws the newest lane of a chain once, in place of the lanes before it.
fn successors<'a>(lanes: &'a [LaneInfo], roster: &'a [LaneInfo]) -> HashMap<&'a str, &'a str> {
    let mut successor = HashMap::new();
    for lane in lanes.iter().chain(roster) {
        if let Some(replaced) = lane.revived_from.as_deref() {
            successor.insert(replaced, lane.id.as_str());
        }
    }
    successor
}

/// A child's clock: when its run started, and whether that run is still going.
struct Start {
    at: DateTime<Utc>,
    running: bool,
    /// Seen running again after it settled. The daemon re-arms a lane under the same id and keeps its
    /// original start, so a `lane_start` no longer describes this run.
    rerun: bool,
}

/// A child's start: kept from the first paint that saw it, estimated from how long the daemon says it has
/// run. A running child not yet measured (`0ms` or no duration) starts at that first paint, so its elapsed
/// time shows from the first frame. A settled child keeps its clock, so a batch whose children all settled
/// still reads its dispatch time. A child seen running again after it settled is a new run and starts again.
/// A running child on its first run with no recorded duration takes its `lane_start`, over an estimate already
/// held too, so a chat that reattached does not count from its own first paint.
fn start_in(
    starts: &mut BTreeMap<String, Start>,
    lane: &str,
    duration_ms: Option<u64>,
    running: bool,
    lane_start: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let ms = match duration_ms.filter(|ms| *ms > 0) {
        Some(ms) => ms,
        None if running => 0,
        None => {
            return starts.get_mut(lane).map(|start| {
                start.running = false;
                start.at
            });
        }
    };
    let start = starts.entry(lane.to_owned()).or_insert_with(|| Start {
        at: started_ago(ms),
        running,
        rerun: false,
    });
    if running && !start.running {
        *start = Start {
            at: started_ago(ms),
            running,
            rerun: true,
        };
    }
    start.running = running;
    if let Some(at) = lane_start.filter(|_| running && ms == 0 && !start.rerun) {
        start.at = at;
    }
    Some(start.at)
}

fn child_row(
    id: &str,
    start: Option<DateTime<Utc>>,
    lane: Option<&LaneInfo>,
    agent: Option<&AgentInfo>,
    look: &ChatLook,
) -> OrchestratedAgentSnapshot {
    let (input_tokens, output_tokens, cached_tokens) = token_split(lane);
    let own = own_record(agent, id);
    let state = child_state(own, lane);
    // A record that still reads running describes a run in flight. Once the child settled without that record
    // ending, its progress words are stale and are not drawn.
    let record =
        own.filter(|own| !matches!(own.state, SubagentState::Running) || state == "running");
    let last_event = record
        .and_then(|own| own.last_event.as_deref())
        .and_then(non_empty);
    let request = record
        .and_then(|own| own.request.as_ref())
        .or_else(|| lane.and_then(|lane| lane.request.as_ref()));
    let error = lane
        .and_then(|lane| lane.error.as_deref())
        .and_then(non_empty)
        .or_else(|| (state == "failed").then(|| last_event.clone()).flatten());
    OrchestratedAgentSnapshot {
        lane: id.to_owned(),
        parent: agent
            .and_then(|agent| agent.parent.clone())
            .or_else(|| lane.and_then(|lane| lane.parent.clone())),
        session_id: None,
        seat: agent
            .map(|agent| agent.role.clone())
            .or_else(|| lane.map(|lane| lane.seat.clone())),
        model: lane
            .and_then(lane_model)
            .or_else(|| agent.and_then(|agent| agent.model.clone())),
        step: lane.and_then(step_mark),
        state: state.to_owned(),
        input_tokens,
        output_tokens,
        cached_tokens,
        cost_usd: lane.and_then(|lane| lane.cost_micros).map(micros_usd),
        dispatched_at: start,
        duration_ms: record.and_then(|own| own.duration_ms),
        last_activity_at: lane
            .and_then(|lane| lane.last_activity_ms)
            .and_then(activity_at),
        action: action(lane, last_event, request),
        last_tool: last_tool(
            record
                .and_then(|own| own.last_tool.as_ref())
                .or(lane.and_then(|lane| lane.last_tool.as_ref())),
            look,
        ),
        streaming: lane.and_then(reply_rows),
        display_name: Some(lane_name(
            id,
            lane.and_then(|lane| lane.label.as_deref()),
            agent.and_then(|agent| agent.label.as_deref()),
        )),
        section: AgentSection::default(),
        error,
        revivable: lane.is_some_and(|lane| lane.revivable),
        playbook: lane.and_then(|lane| lane.playbook.clone()),
        project: lane.and_then(|lane| lane.project.clone()),
        session_cwd: lane.and_then(|lane| lane.session_cwd.clone()),
        // A child with no lane row, or a lane row with no host, takes the machine its agent record names.
        machine: lane
            .and_then(|lane| non_empty(&lane.host))
            .or_else(|| agent.and_then(|agent| non_empty(&agent.host))),
    }
}

/// The reply text a lane's row draws its last lines of: the whole text of a tiled lane, else the end of it the
/// daemon sends for the tree. `None` for a lane an open lane view does not tile.
fn reply_rows(lane: &LaneInfo) -> Option<String> {
    lane.streaming
        .as_ref()
        .or(lane.reply_rows.as_ref())
        .filter(|text| !text.trim().is_empty() && lane_view::streams(&lane.id))
        .cloned()
}

/// The line the tab paints as a row's `now`: the first line of the report the lane settled with,
/// else the open model request as the Agents tab words it, else the latest line of the reply a
/// running lane is writing, else the last event the tree saw the child doing, else the lane's own
/// word. Old Frank's row carried the child's own action text rather than a lifecycle word, so a lane
/// that left a report reads that instead of the bare `settled`; the lifted snapshot has no report
/// field of its own.
fn action(
    lane: Option<&LaneInfo>,
    last_event: Option<String>,
    request: Option<&AgentRequest>,
) -> Option<String> {
    report_line(lane.and_then(|lane| lane.report.as_deref()))
        .or_else(|| request.map(request_text))
        .or_else(|| lane.and_then(super::home::live_tail))
        .or(last_event)
        .or_else(|| lane.and_then(|lane| non_empty(&lane.action)))
}

/// A report's first line with text, in the child registry's one-line clip. The registry's `one_line`
/// answers `(empty error)` for an empty string, and a report may open with a blank line, so the
/// line is picked here and only its length is the registry's.
fn report_line(report: Option<&str>) -> Option<String> {
    let first = report?.lines().find(|line| !line.trim().is_empty())?;
    non_empty(&frank_lanes::children::one_line(first))
}

/// A lane's tokens as the three counts the painter reads. A lane the daemon metered gives its
/// fresh input, its output and its cached prompt tokens; a lane that only reports a grand total
/// (an older daemon, or a row restored before the daemon split it) carries that total as the row's
/// input, the one number there is to draw. Never the total in the input slot beside a real output:
/// that would count the cache reads twice.
fn token_split(lane: Option<&LaneInfo>) -> (Option<u64>, Option<u64>, Option<u64>) {
    let Some(lane) = lane else {
        return (None, None, None);
    };
    let split = (lane.input_tokens, lane.output_tokens, lane.cached_tokens);
    if split == (None, None, None) {
        (lane.tokens, None, None)
    } else {
        split
    }
}

/// A lane's row model: `provider/model:thinking`, or the model alone when the lane has no
/// thinking level.
fn lane_model(lane: &LaneInfo) -> Option<String> {
    Some(model_with_thinking(
        lane.model.as_deref()?,
        lane.thinking.as_deref(),
    ))
}

/// The mark of the step the lane is on, `None` for a lane that does not step.
fn step_mark(lane: &LaneInfo) -> Option<String> {
    lane.step.map(|step| step.mark().to_owned())
}

/// A lane's last tool call as the Agents row's `↳` line reads it: the task card's `name arg`, cut
/// to the theme's `taskLastToolChars`.
fn last_tool(tool: Option<&LaneTool>, look: &ChatLook) -> Option<String> {
    tool.map(|tool| {
        let mut args = tool.args.clone();
        if let Some(command) = args
            .get("command")
            .and_then(serde_json::Value::as_str)
            .filter(|_| tool.name == "bash")
        {
            let stripped = frank_sidebar::strip_cd(command).to_owned();
            args.insert("command".to_owned(), serde_json::Value::String(stripped));
        }
        tool_summary(&tool.name, &args, look)
    })
}

/// A child's state in the vocabulary `agent_roots::frank_section` sections on.
fn agent_state(state: SubagentState) -> &'static str {
    match state {
        SubagentState::Running => "running",
        SubagentState::Completed => "completed",
        SubagentState::Failed => "failed",
        SubagentState::Cancelled => "cancelled",
    }
}

/// A lane's state in the same vocabulary. `unknown` is a word this build does not know, so it is
/// still in flight and sections as running rather than reading as settled.
fn lane_state(state: LaneState) -> &'static str {
    match state {
        LaneState::Running | LaneState::Unknown => "running",
        LaneState::Completed => "completed",
        LaneState::Failed => "failed",
        LaneState::Cancelled => "cancelled",
        LaneState::Budget => "budget",
    }
}

fn micros_usd(micros: u64) -> f64 {
    micros as f64 / 1_000_000.0
}

fn started_ago(ms: u64) -> DateTime<Utc> {
    Utc::now() - Duration::milliseconds(ms as i64)
}

/// The one name rule for every Agents-tab row (Frank unit, task child, reviewer, planner, explorer): a
/// lane label of unit-id shape reads as its issue number and title words (`#671 frank update fails`),
/// else the task item's name, else the lane's label, else the lane id. Enter opens the row by its id.
fn lane_name(id: &str, lane_label: Option<&str>, task_label: Option<&str>) -> String {
    let lane_label = lane_label.map(str::trim).filter(|label| !label.is_empty());
    lane_label
        .and_then(unit_words)
        .or_else(|| {
            task_label
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| lane_label.map(str::to_owned))
        .unwrap_or_else(|| id.to_owned())
}

/// A pool lane is labelled with its unit id, `i671-frank-update-fails-...`. The row shows `#671`
/// and the title's words, `#671 frank update fails ...`. `None` when the label is not that shape.
fn unit_words(label: &str) -> Option<String> {
    let (issue, title) = label.split_once('-')?;
    let digits = issue.strip_prefix('i')?;
    let is_issue = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    is_issue.then(|| format!("#{digits} {}", title.replace('-', " ")))
}

fn non_empty(text: &str) -> Option<String> {
    (!text.trim().is_empty()).then(|| text.to_owned())
}

/// The Frank unit stage a feed row reads, on the fixed path. Only a Frank unit seat has one (`frank_sidebar::is_unit_seat`);
/// any other lane has none and draws no bar. A settled lane reads `Landed` when it completed and no stage
/// when it failed or was cancelled. A running lane reads its `activity`, which the caller takes from the lane
/// first and the agent second, as `activity_row` does; a running lane with no activity reads `Working`.
fn frank_stage(
    agent: &AgentInfo,
    agents: &[AgentInfo],
    activity: Option<&LaneActivity>,
) -> Option<FrankStage> {
    if !frank_sidebar::is_unit_seat(&agent.role) {
        return None;
    }
    match agent.state {
        SubagentState::Completed => Some(FrankStage::Landed),
        SubagentState::Failed | SubagentState::Cancelled => None,
        SubagentState::Running => Some(match activity {
            None
            | Some(
                LaneActivity::Working { .. }
                | LaneActivity::WaitingProvider { .. }
                | LaneActivity::WaitingUser,
            ) => FrankStage::Working,
            Some(LaneActivity::WaitingChildren { .. }) => {
                // A lane child's `parent` is its parent's daemon lane, so it is matched against this Frank unit's lane.
                // A task child carries its session id as `parent` and is not seen here, so a Frank unit whose only reviewer is a task child reads Working.
                let reviewing = agent.lane.is_some()
                    && agents.iter().any(|child| {
                        child.parent == agent.lane
                            && matches!(child.state, SubagentState::Running)
                            && frank_sidebar::is_reviewer_seat(&child.role)
                    });
                if reviewing {
                    FrankStage::Review
                } else {
                    FrankStage::Working
                }
            }
            Some(LaneActivity::QueuedBuildSlot { .. }) => FrankStage::Queued,
            Some(LaneActivity::Building { .. }) => FrankStage::Building,
            Some(LaneActivity::Gating { step, .. }) => {
                if matches!(step, BuildStep::Test) {
                    FrankStage::GateTest
                } else {
                    FrankStage::GateCheck
                }
            }
            Some(LaneActivity::Landing) => FrankStage::Landed,
        }),
    }
}

/// Each Frank unit's stage keyed by its lane, and the HUD strip line: the overall percent and the slowest running
/// Frank unit. A lane with no stage (not a Frank unit, or failed) has no measure and draws no bar.
pub(crate) fn produce_progress(lanes: &[LaneInfo], agents: &[AgentInfo]) {
    if !frank_sidebar::progress_wanted() {
        frank_sidebar::set_frank_progress(HashMap::new(), None);
        return;
    }
    let mut stages = HashMap::new();
    let mut rows: Vec<(bool, u32)> = Vec::new();
    for agent in agents {
        let Some(lane) = agent.lane.as_deref() else {
            continue;
        };
        let activity = lanes
            .iter()
            .find(|info| info.id == lane)
            .and_then(|info| info.activity.as_ref())
            .or(agent.activity.as_ref());
        let Some(stage) = frank_stage(agent, agents, activity) else {
            continue;
        };
        stages.insert(lane.to_owned(), stage);
        // The HUD strip reads the running Frank units only, as the overall bar does.
        if agent.state == SubagentState::Running {
            rows.push((true, stage.pct()));
        }
    }
    frank_sidebar::set_frank_progress(stages, frank_strip(&rows));
}

/// The mean percent over every Frank unit, and the running Frank unit with the lowest percent.
fn frank_strip(rows: &[(bool, u32)]) -> Option<frank_sidebar::FrankStrip> {
    if rows.is_empty() {
        return None;
    }
    let mean = rows.iter().map(|row| row.1).sum::<u32>() / rows.len() as u32;
    let slowest = rows.iter().filter(|row| row.0).map(|row| row.1).min();
    Some(frank_sidebar::FrankStrip { mean, slowest })
}
