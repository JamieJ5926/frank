//! One top-level Agents node per Frank root. The host root's own Frank units, the lanes
//! whose row names a session, sit directly under the root row, ahead of its chat
//! tree. A root's own chat tree sits directly under the root row, already batched
//! by `make_lane`, except the root's quick sub-agents: they take the Workers section
//! above it. Other fold roots outside that tree are sectioned by their state:
//! Running, Waiting, Idle, Failed, Completed.

use std::collections::HashMap;

use crate::agent_tree_row::AgentTreeRow;
use super::agent_subscribe::{chat_node, chat_project, fold_agent_tree, is_active, is_running};
use super::agents::{ChatMeta, Kind, Node, node_state};
use crate::ui::config;
use crate::ui::projects::{canonical_project, project_label};

pub(super) const HOST_ROOT_ID: &str = "root/host";
const HOST_ROOT_NAME: &str = "frank root (this chat)";
const HOST_SEAT: &str = "chat-host";
const ROOT_LANE: &str = "main";
const DAEMON_SELF_PREFIX: &str = "daemon-daemon-";
pub(super) const REVIVE_HINT: &str = "send a message to revive";

/// Panel role families.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RoleFamily {
    Frank,
    Deep,
    Explorer,
    Implementer,
    Mechanical,
    Reviewer,
    Planner,
    Root,
    Other,
}

/// A seat name with the `⟨f·seat⟩` tag form, a `frank-` prefix and a model
/// suffix (`-native`, `-haiku`, `-ds`, `-glm`) stripped.
fn base_seat_name(seat: &str) -> &str {
    let mut name = seat.trim();
    if let Some(inner) = name
        .strip_prefix("⟨f·")
        .and_then(|rest| rest.strip_suffix('⟩'))
    {
        name = inner.trim();
    }
    if let Some(rest) = name.strip_prefix("frank-") {
        name = rest;
    }
    for suffix in ["-native", "-haiku", "-ds", "-glm"] {
        if let Some(rest) = name.strip_suffix(suffix) {
            name = rest;
            break;
        }
    }
    name
}

/// True when `seat` is a quick sub-agent the root chat spawns with the `task`
/// tool rather than a unit: every family but the Frank units, the deeps/leads and the root
/// seats. The families are the panel's seat table (`role_family`), so a new
/// seat needs no list here.
fn is_quick_worker(seat: &str) -> bool {
    !matches!(
        role_family(seat),
        RoleFamily::Frank | RoleFamily::Deep | RoleFamily::Root
    )
}

/// Maps a seat name (for example `frank-reviewer-native` or `⟨f·Frank unit⟩`)
/// to its role family.
fn role_family(seat: &str) -> RoleFamily {
    let name = base_seat_name(seat);
    let lower = name.to_lowercase();
    if lower == "lead" || lower.contains("deep") {
        RoleFamily::Deep
    } else if lower == "pot" || lower == "frank" || lower.contains("poteto") {
        RoleFamily::Frank
    } else if lower.contains("scout") || lower.contains("explorer") {
        RoleFamily::Explorer
    } else if lower.contains("worker") || lower.contains("implementer") {
        RoleFamily::Implementer
    } else if lower.contains("mechanical") {
        RoleFamily::Mechanical
    } else if lower.contains("critic") || lower.contains("reviewer") {
        RoleFamily::Reviewer
    } else if lower.contains("planner") {
        RoleFamily::Planner
    } else if lower.contains("main") || lower.contains("root") {
        RoleFamily::Root
    } else {
        RoleFamily::Other
    }
}

#[derive(Clone, Copy)]
enum Section {
    Running = 0,
    Waiting = 1,
    Idle = 2,
    Failed = 3,
    Completed = 4,
    /// The root chat's own quick sub-agents. `root_kids` builds it above the
    /// state sections, so it never reaches their buckets.
    Workers = 5,
}

/// The Workers section's id tail, which `agents` matches to fold it.
pub(super) const WORKERS_SECTION: &str = "/section/workers";

const SECTIONS: [Section; 5] = [
    Section::Running,
    Section::Waiting,
    Section::Idle,
    Section::Failed,
    Section::Completed,
];

impl Section {
    fn name(self) -> &'static str {
        match self {
            Section::Running => "running",
            Section::Waiting => "waiting",
            Section::Idle => "idle",
            Section::Failed => "failed",
            Section::Completed => "completed",
            Section::Workers => "workers",
        }
    }

    /// Root-prefixed section id, unique per root: `<root>/section/<name>`.
    fn id(self, root: &str) -> String {
        format!("{root}/section/{}", self.name())
    }

    fn title(self) -> &'static str {
        match self {
            Section::Running => "Running",
            Section::Waiting => "Waiting",
            Section::Idle => "Idle",
            Section::Failed => "Failed",
            Section::Completed => "Completed",
            Section::Workers => "Workers",
        }
    }

    /// The glyph state the section heading renders with.
    fn glyph_state(self) -> &'static str {
        match self {
            Section::Running => "run",
            Section::Waiting => "wait",
            Section::Idle => "idle",
            Section::Completed => "done",
            Section::Failed => "fail",
            Section::Workers => "run",
        }
    }
}

/// Builds the Agents tree. The standing chats come first, one top-level row each: `roots` are the chats other than
/// the chat on screen, and `current` is that chat's own row when it is one. Then the host root, which is the chat on
/// screen, then one root per peer machine that runs a lane. `machines` is `(host, glyph, rows)`; a machine root's name
/// is its glyph and host, or the host alone when the glyph is empty. The host root's model and machine are its `main`
/// row's. With no standing chat the tree is the host root and the machine roots alone. A standing chat row names itself
/// by its own root label when another standing chat shares its project, else by the project's name (chat_node).
pub(super) fn build_root_nodes(
    host: &[AgentTreeRow],
    machines: &[(String, String, Vec<AgentTreeRow>)],
    roots: &[AgentTreeRow],
    current: Option<&AgentTreeRow>,
) -> Vec<Node> {
    let shared = shared_chat_projects(roots, current);
    let mut chats: Vec<Node> = roots
        .iter()
        .map(|row| {
            let mut chat = chat_node(row, false);
            if shared.contains(&canonical_project(chat_project(row)))
                && let Some(label) = own_chat_label(row)
            {
                chat.name = label;
            }
            chat
        })
        .collect();
    let host_root = root_node(
        HOST_ROOT_ID.into(),
        HOST_ROOT_NAME.into(),
        String::new(),
        root_model(host),
        root_machine(host),
        HOST_SEAT.into(),
        root_kids(HOST_ROOT_ID, host, &mut chats),
    );
    let host_root = if chats.is_empty() && current.is_none() {
        host_root
    } else {
        this_chat_node(host_root, host, current, &shared)
    };
    let machine_roots = machines.iter().map(|(host, glyph, rows)| {
        let id = format!("root/machine/{host}");
        let name = if glyph.is_empty() {
            host.clone()
        } else {
            format!("{glyph} {host}")
        };
        root_node(
            id.clone(),
            name,
            String::new(),
            String::new(),
            None,
            String::new(),
            root_kids(&id, rows, &mut []),
        )
    });
    chats
        .into_iter()
        .chain(std::iter::once(host_root))
        .chain(machine_roots)
        .collect()
}

/// The project keys that more than one standing chat calls its own (`roots` plus `current`). A shared project has
/// no one chat name to lend its rows, so each of those rows is named by its own root label instead.
fn shared_chat_projects(roots: &[AgentTreeRow], current: Option<&AgentTreeRow>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut shared: Vec<String> = Vec::new();
    for row in roots.iter().chain(current) {
        let project = canonical_project(chat_project(row));
        if project.is_empty() {
            continue;
        }
        if seen.contains(&project) {
            if !shared.contains(&project) {
                shared.push(project);
            }
        } else {
            seen.push(project);
        }
    }
    shared
}

/// A standing chat row's own label: its registered root label (`display_name`) when it has one.
fn own_chat_label(row: &AgentTreeRow) -> Option<String> {
    row.display_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
}

/// The host root as the chat on screen: named by its project's name, else its own label, when it is a standing chat
/// (`current`), else `frank root (this chat)`. When several standing chats share its project it takes its own root
/// label instead of the shared project name, as the other standing chats' rows do. Its state, words and age are those of
/// its own row, the `main` row when it is not a standing chat, and its words there come from that row's state. Its
/// project colours it.
fn this_chat_node(mut host: Node, rows: &[AgentTreeRow], current: Option<&AgentTreeRow>, shared: &[String]) -> Node {
    let main = rows.iter().find(|row| row.lane == ROOT_LANE);
    let row = current.or(main);
    host.name = match current {
        Some(row) => {
            let own = shared
                .contains(&canonical_project(chat_project(row)))
                .then(|| own_chat_label(row))
                .flatten();
            let label = own.or_else(|| project_label(chat_project(row))).or_else(|| own_chat_label(row));
            match label {
                Some(label) => format!("{label} (this chat)"),
                None => HOST_ROOT_NAME.into(),
            }
        }
        None => HOST_ROOT_NAME.into(),
    };
    if let Some(row) = row {
        let shown = chat_node(row, true);
        host.state = shown.state;
        host.age = shown.age;
        host.action = match current {
            Some(_) => shown.action,
            None => main_words(shown.state).into(),
        };
    }
    // The current row is a registered chat's session; a host root that is not a registered chat names no session
    // and Enter leaves it to the column's fold.
    let session = current.map(|row| row.lane.clone()).unwrap_or_default();
    host.chat = Some(ChatMeta {
        project: row.map(chat_project).map(canonical_project).unwrap_or_default(),
        current: true,
        session,
        running: 0,
    });
    host
}

/// The few words the `main` row of a chat that is not a standing chat says it is doing, from its state. Empty when
/// its state names no work, so the row reads `quiet` or `waiting on agents`.
fn main_words(state: &str) -> &'static str {
    if !config::waiting_view() {
        return match state {
            "run" | "gate" | "children" | "build" | "land" => "working",
            "wait" | "ask" => "waiting for you",
            "fail" => "stopped on an error",
            _ => "",
        };
    }
    match state {
        "run" => "working",
        "children" => "waiting on agents",
        "build" | "gate" | "land" | "retry" => "waiting",
        "wait" | "ask" => "waiting for you",
        "stale" => "stalled",
        "fail" => "stopped on an error",
        _ => "",
    }
}

fn root_model(rows: &[AgentTreeRow]) -> String {
    rows.iter()
        .find(|row| row.lane == ROOT_LANE)
        .and_then(|row| row.model.clone())
        .unwrap_or_default()
}

fn root_machine(rows: &[AgentTreeRow]) -> Option<String> {
    rows.iter()
        .find(|row| row.lane == ROOT_LANE)
        .and_then(|row| row.machine.clone())
}

/// One root's rows, the host root's own Frank units first. `main` stays in the fold, so the session's own children
/// link under it and `make_lane` batches same-seat leaves into one row; the
/// root row hangs those kids directly under itself, except the root's quick
/// sub-agents, which take the Workers section above them. Fold roots outside
/// that tree (another session's lanes, a parentless `frank lane spawn`) fall
/// back to the state sections, unless the chat on screen is their parent. A fold root whose owning chat is a
/// standing chat in `chats` nests under that chat's row, whatever its state, and leaves the sections. The owning chat is
/// the row's `session_id` (the chat session frank-chat publishes), else its `parent` (a task child's parent).
fn root_kids(root: &str, rows: &[AgentTreeRow], chats: &mut [Node]) -> Vec<Node> {
    let kept: Vec<AgentTreeRow> = rows
        .iter()
        .filter(|row| !(row.lane.starts_with(DAEMON_SELF_PREFIX) && row.dispatched_at.is_none()))
        .cloned()
        .collect();
    let by_lane: HashMap<&str, &AgentTreeRow> = kept
        .iter()
        .map(|row| (row.lane.as_str(), row))
        .collect();
    let mut kids: Vec<Node> = Vec::new();
    let mut orphans: Vec<Node> = Vec::new();
    for node in fold_agent_tree(&kept) {
        if node.id == ROOT_LANE {
            // The root's own quick sub-agents take the Workers section at the
            // top of the root's rows; the rest of its chat tree stays unsectioned.
            let (workers, rest) = split_workers(node.kids);
            if !workers.is_empty() {
                kids.push(section_node(root, Section::Workers, workers, 0));
            }
            kids.extend(rest);
        } else {
            orphans.push(node);
        }
    }
    let mut rest: Vec<Node> = Vec::new();
    for frank_unit in orphans {
        let owner = by_lane
            .get(frank_unit.id.as_str())
            .and_then(|row| row.session_id.as_deref().or(row.parent.as_deref()))
            .and_then(|owner| chats.iter().position(|chat| chat.id == owner));
        match owner {
            Some(index) => chats[index].kids.push(frank_unit),
            None => rest.push(frank_unit),
        }
    }
    let (direct, sections) = section_orphans(root, rest, &by_lane);
    direct.into_iter().chain(kids).chain(sections).collect()
}

/// Splits a root chat lane's children into the quick sub-agents it spawned and
/// everything else. A seat batch is unwrapped to one row per worker, so each
/// worker gets its own line; a worker that carries children of its own keeps
/// its row. A row's own seat names each worker in its label.
fn split_workers(kids: Vec<Node>) -> (Vec<Node>, Vec<Node>) {
    let mut workers = Vec::new();
    let mut rest = Vec::new();
    for kid in kids {
        if !is_quick_worker(&kid.seat) {
            rest.push(kid);
        } else if kid.kind == Kind::Batch {
            workers.extend(kid.kids.into_iter().map(worker_line));
        } else {
            workers.push(worker_line(kid));
        }
    }
    (workers, rest)
}

/// A worker row names its seat beside its label: `label  ⟨seat⟩`, unless the
/// label already is the seat.
fn worker_line(mut node: Node) -> Node {
    let seat = node.seat.trim().to_owned();
    if !seat.is_empty() && node.name.trim() != seat {
        node.name = format!("{}  ⟨{seat}⟩", node.name.trim_end());
    }
    node
}

/// Buckets fold roots by their own row state, with the idle and failed hints
/// `root_sections` applied. Empty sections are omitted; order is fixed. The
/// Workers section is built from the root's own kids, so it has no bucket. On
/// the host root, a Frank unit whose row has a `session_id` is returned apart from the
/// sections, in arrival order: it sits directly under the root, with no section.
fn section_orphans(
    root: &str,
    orphans: Vec<Node>,
    by_lane: &HashMap<&str, &AgentTreeRow>,
) -> (Vec<Node>, Vec<Node>) {
    let mut buckets: [Vec<Node>; 5] = Default::default();
    let mut direct: Vec<Node> = Vec::new();
    for mut frank_unit in orphans {
        let shown = node_state(&frank_unit);
        let Some((row, section)) = by_lane
            .get(frank_unit.id.as_str())
            .and_then(|row| Some((*row, frank_section(row, shown)?)))
        else {
            continue;
        };
        if matches!(section, Section::Idle) && frank_unit.action.is_empty() {
            frank_unit.action = REVIVE_HINT.into();
        }
        if matches!(section, Section::Failed) && frank_unit.action.is_empty() && !frank_unit.error.is_empty() {
            frank_unit.action = frank_unit.error.clone();
        }
        if root == HOST_ROOT_ID && row.session_id.is_some() {
            direct.push(frank_unit);
        } else {
            buckets[section as usize].push(frank_unit);
        }
    }
    let waiting_on_queue = if config::waiting_view() {
        buckets[Section::Waiting as usize].iter().filter(|frank_unit| frank_unit.state == "wait").count()
    } else {
        0
    };
    let sections = SECTIONS
        .into_iter()
        .zip(buckets)
        .filter(|(_, frank_units)| !frank_units.is_empty())
        .map(|(section, frank_units)| section_node(root, section, frank_units, waiting_on_queue))
        .collect();
    (direct, sections)
}

/// A Frank unit's section, from its derived state `shown`, its roster state string and `revivable` flag.
/// With `panel.waitingView` off the old mapping holds: `running`, `gate`, `children`, `build` and `land` are
/// Running and `registered`, `wait`, `retry` and `ask` are Waiting. With it on, an actively working row
/// (`shown == "run"`) and raw `running` are Running, and the waiting activity words and `stale` are Waiting.
/// `failed` and `cancelled` are Failed (a cancelled Frank unit is a terminal that did
/// not complete, so it stays visible in the same section as a failure). A
/// `completed` Frank unit is Idle when it can be revived (it has a recipe), else Completed.
fn frank_section(row: &AgentTreeRow, shown: &str) -> Option<Section> {
    if shown == "run" {
        return Some(Section::Running);
    }
    if !config::waiting_view() {
        return match row.state.as_str() {
            "running" | "gate" | "children" | "build" | "land" => Some(Section::Running),
            "registered" | "wait" | "retry" | "ask" => Some(Section::Waiting),
            "failed" | "cancelled" | "budget" => Some(Section::Failed),
            "completed" if row.revivable => Some(Section::Idle),
            "completed" => Some(Section::Completed),
            _ => None,
        };
    }
    if shown == "stale" {
        return Some(Section::Waiting);
    }
    match row.state.as_str() {
        "running" => Some(Section::Running),
        "gate" | "children" | "build" | "land" | "registered" | "wait" | "retry" | "ask" | "stale" => Some(Section::Waiting),
        "failed" | "cancelled" | "budget" => Some(Section::Failed),
        "completed" if row.revivable => Some(Section::Idle),
        "completed" => Some(Section::Completed),
        _ => None,
    }
}

fn section_node(root: &str, section: Section, frank_units: Vec<Node>, waiting_on_queue: usize) -> Node {
    let count = frank_units.len();
    let title = if matches!(section, Section::Running) && waiting_on_queue > 0 {
        format!("{} ●{count} · {waiting_on_queue} waiting on a queue", section.title())
    } else {
        section.title_with_count(count)
    };
    plain_node(
        section.id(root),
        title,
        section.glyph_state(),
        String::new(),
        frank_units,
    )
}

impl Section {
    fn title_with_count(self, count: usize) -> String {
        format!("{} ●{count}", self.title())
    }
}

fn root_node(
    id: String,
    name: String,
    tokens: String,
    model: String,
    machine: Option<String>,
    seat: String,
    kids: Vec<Node>,
) -> Node {
    let state = heading_state(&kids);
    Node {
        tokens,
        model,
        machine,
        seat,
        ..plain_node(id, name, state, String::new(), kids)
    }
}

/// The mark of a heading over `nodes`: `run` while a row under it works, `wait` while every unfinished one
/// waits, else `done`.
fn heading_state(nodes: &[Node]) -> &'static str {
    if nodes.iter().any(|node| subtree_any(node, is_running)) {
        "run"
    } else if nodes.iter().any(|node| subtree_any(node, is_active)) {
        "wait"
    } else {
        "done"
    }
}

/// Whether `node` or a row under it passes `test`. A batch's own state is `queue`, so its workers are found
/// only by walking the subtree.
fn subtree_any(node: &Node, test: fn(&str) -> bool) -> bool {
    test(node.state) || node.kids.iter().any(|kid| subtree_any(kid, test))
}

fn plain_node(
    id: String,
    name: String,
    state: &'static str,
    model: String,
    kids: Vec<Node>,
) -> Node {
    Node {
        id,
        kind: Kind::Lane,
        name,
        seat: String::new(),
        state,
        tokens: String::new(),
        model,
        step: None,
        action: String::new(),
        error: String::new(),
        age: String::new(),
        kids,
        playbook: None,
        last_tool: None,
        streaming: None,
        machine: None,
        project: None,
        session_cwd: None,
        chat: None,
    }
}

