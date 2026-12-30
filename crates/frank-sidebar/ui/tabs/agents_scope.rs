use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::super::agent_roots::{HOST_ROOT_ID, WORKERS_SECTION};
use super::{group_by_playbook, is_structure, ChatMeta, Kind, Node, STATE};
use crate::ui::config;
use crate::ui::projects::{canonical_project, project_label};

/// The header name of the lanes that name no project.
const NO_PROJECT: &str = "no project";

/// What the last tree paint put on screen: its first and last entry (1-based) and the entry count. `None` when it
/// painted no entry.
pub(crate) fn rows_on_screen() -> Option<(usize, usize, usize)> {
    STATE.with(|cell| {
        let st = cell.borrow();
        if st.hit_room == 0 {
            return None;
        }
        let (first, last) = (st.hit_rows.first()?.0, st.hit_rows.last()?.0);
        Some((first + 1, last + 1, st.prepared.as_ref()?.flat.len()))
    })
}

/// The start dir the tab scopes its rows to. `None` when `panel.agentsScope` is `all` or no start dir is set.
pub(super) fn scope_dir() -> Option<PathBuf> {
    if config::agents_scope_all() { None } else { config::start_dir() }
}

/// The rows the start dir keeps. The host root is never dropped: its Workers section and its direct lanes stay
/// whole, and its state sections are scoped. A standing chat's row is never dropped, and neither is its subtree: the
/// agents under it stay under it whatever their cwd, so its row's count and its rows agree. Every other root is dropped
/// when nothing in it is kept.
pub(super) fn scope_nodes(roots: Vec<Node>, dir: &Path) -> Vec<Node> {
    roots
        .into_iter()
        .filter_map(|root| {
            if root.id == HOST_ROOT_ID {
                Some(scope_host(root, dir))
            } else if root.chat.is_some() {
                Some(root)
            } else {
                scope_node(root, dir)
            }
        })
        .collect()
}

fn scope_host(mut root: Node, dir: &Path) -> Node {
    root.kids = root
        .kids
        .into_iter()
        .filter_map(|kid| {
            if kid.id.contains("/section/") && !kid.id.ends_with(WORKERS_SECTION) {
                scope_node(kid, dir)
            } else {
                Some(kid)
            }
        })
        .collect();
    root
}

/// One row under the scope. A lane whose project or session cwd is under `dir` keeps its whole subtree. A lane with
/// neither field fails open and stays. Any other lane stays only while a kid does, and so does every structure row
/// (a root, a section, a batch).
fn scope_node(mut node: Node, dir: &Path) -> Option<Node> {
    let structure = is_structure(&node.id) || node.kind == Kind::Batch;
    if !structure && [&node.project, &node.session_cwd].into_iter().flatten().any(|path| under_dir(path, dir)) {
        return Some(node);
    }
    node.kids = node.kids.into_iter().filter_map(|kid| scope_node(kid, dir)).collect();
    let fails_open = !structure && node.project.is_none() && node.session_cwd.is_none();
    (fails_open || !node.kids.is_empty()).then_some(node)
}

/// The distinct projects the lanes under `nodes` name, at any depth.
pub(super) fn distinct_projects(nodes: &[Node]) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    for node in nodes {
        // A standing chat's row names a project, but it does not switch grouping on for the lanes.
        if node.chat.is_none() {
            seen.extend(node.project.as_deref().map(canonical_project));
        }
        seen.extend(distinct_projects(&node.kids));
    }
    seen
}

/// Whether the Agents tree groups its rows by project: a scoped tab whose lanes span more than one project, or whose
/// standing chat has an agent working in another project than the chat's own, even when that is the only other project.
pub(super) fn groups_by_project(nodes: &[Node]) -> bool {
    scope_dir().is_some()
        && (distinct_projects(nodes).len() > 1
            || nodes.iter().any(|root| {
                chat_project_key(root.chat.as_ref()).is_some_and(|own| {
                    let own = canonical_project(own);
                    distinct_projects(&root.kids).iter().any(|project| *project != own)
                })
            }))
}

/// The project colour keys `project_colour` resolves against: the path of every project header of the whole scoped tree
/// `nodes`, at any depth. Only project headers name a colour: the headers `group_by_project` makes, which `visible` makes
/// only when `groups_by_project` holds. The keys read the whole scoped tree, not the view, the folds or the pane,
/// so every process over one tree agrees.
pub(super) fn project_colour_keys(nodes: &[Node]) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    if groups_by_project(nodes) {
        let grouped: Vec<Node> = nodes
            .iter()
            .map(|root| {
                let mut root = root.clone();
                root.kids = group_by_project(&root.id, std::mem::take(&mut root.kids), false, chat_project_key(root.chat.as_ref()));
                root
            })
            .collect();
        collect_project_headers(&grouped, &mut keys);
        // A standing chat's own project has no header: its row names it. The row still draws in that colour, so its key stays.
        keys.extend(nodes.iter().filter_map(|root| chat_project_key(root.chat.as_ref())).map(str::to_owned));
    }
    keys
}

/// Walks `nodes` at any depth and adds each project header's path to `keys`.
fn collect_project_headers(nodes: &[Node], keys: &mut BTreeSet<String>) {
    for node in nodes {
        if let (Some(_), Some(project)) = (project_header_name(&node.id), node.project.as_deref()) {
            keys.insert(project.to_owned());
        }
        collect_project_headers(&node.kids, keys);
    }
}

/// The project a standing chat's row names, as the key its own rows group under: None for a row that is no chat, and for
/// a chat with no project.
pub(super) fn chat_project_key(chat: Option<&ChatMeta>) -> Option<&str> {
    chat.map(|chat| chat.project.as_str()).filter(|project| !project.is_empty())
}

/// Groups sibling rows of `parent` under one header per project, sorted, `no project` last; a section keeps its
/// place, its own rows grouped the same way. With `by_playbook`, each project's rows group by playbook in turn.
/// `own_project` is the project of `parent` when it is a standing chat: those rows sit first under `parent` with no
/// header, since the chat's row already names the project. Their playbook groups hang under `parent` too.
pub(super) fn group_by_project(parent: &str, nodes: Vec<Node>, by_playbook: bool, own_project: Option<&str>) -> Vec<Node> {
    let mut out = Vec::with_capacity(nodes.len());
    let mut groups: BTreeMap<(bool, String), Vec<Node>> = BTreeMap::new();
    let mut chats = Vec::new();
    let mut first_row = None;
    for mut node in nodes {
        if node.id.contains("/section/") {
            node.kids = group_by_project(&node.id, node.kids, by_playbook, None);
            out.push(node);
        } else if node.chat.is_some() {
            first_row.get_or_insert(out.len());
            chats.push(node);
        } else {
            first_row.get_or_insert(out.len());
            let project = project_of(&node);
            groups.entry((project.is_empty(), project)).or_default().push(node);
        }
    }
    // The groups take the place of the first row; the sections after it keep their order behind them.
    let tail = out.split_off(first_row.unwrap_or(out.len()));
    // Each group's rows, under `under`: grouped by playbook under it when `by_playbook`.
    let emit = |out: &mut Vec<Node>, under: &str, rows: Vec<Node>| {
        if by_playbook {
            out.extend(group_by_playbook(under, rows));
        } else {
            out.extend(rows);
        }
    };
    if let Some(rows) = own_project.and_then(|own| groups.remove(&(false, own.to_owned()))) {
        emit(&mut out, parent, rows);
    }
    for ((_, project), rows) in groups {
        let header = project_header(parent, &project, rows.len());
        let id = header.id.clone();
        out.push(header);
        emit(&mut out, &id, rows);
    }
    // A standing chat row has no project heading: it sits after the groups, ahead of the sections.
    out.extend(chats);
    out.extend(tail);
    out
}

/// A row's project as its canonical key: its own, or for a batch its first kid's. Empty when it names none.
fn project_of(node: &Node) -> String {
    let project = match node.kind {
        Kind::Batch => node.kids.first().and_then(|kid| kid.project.as_deref()),
        _ => node.project.as_deref(),
    };
    project.map(canonical_project).unwrap_or_default()
}

/// A project group's name: its registry name, else the last component of its path. A row with no project reads `no project`.
fn project_name(project: &str) -> String {
    if project.is_empty() {
        return NO_PROJECT.to_owned();
    }
    project_label(project).unwrap_or_else(|| {
        Path::new(project).file_name().and_then(|name| name.to_str()).unwrap_or(project).to_owned()
    })
}

/// The last component of a project's path, the key its header id carries. Empty for no project.
fn project_basename(project: &str) -> &str {
    if project.is_empty() {
        return "";
    }
    Path::new(project).file_name().and_then(|name| name.to_str()).unwrap_or(project)
}

/// The header row over one project group: `name ●N`, under the parent's id with `/project/`. It carries the project's
/// path, the key its colour is drawn by, so two projects with one basename keep two colours.
fn project_header(parent: &str, project: &str, count: usize) -> Node {
    let name = project_name(project);
    // The header id carries the project's basename, not its display name, so a header id keeps the path's own name. The
    // `no project` group's id carries no name, so a real folder called `no project` keeps a header id of its own.
    let key = project_basename(project);
    Node {
        id: format!("{parent}/project/{key}"),
        kind: Kind::Worker,
        name: format!("{name} ●{count}"),
        seat: String::new(),
        state: "idle",
        tokens: String::new(),
        model: String::new(),
        step: None,
        action: String::new(),
        error: String::new(),
        age: String::new(),
        kids: Vec::new(),
        playbook: None,
        last_tool: None,
        streaming: None,
        machine: None,
        project: (!project.is_empty()).then(|| project.to_owned()),
        session_cwd: None,
        chat: None,
    }
}

/// Whether `path` sits under `dir`, component by component: `/a/bc` is not under `/a/b`.
fn under_dir(path: &str, dir: &Path) -> bool {
    Path::new(path).starts_with(dir)
}

/// The project name a project header's id names (`…/project/<name>`, as `project_header` sets it). None for any other row.
/// The `no project` group names no project in its id (empty), so it is told from a real folder by its node's `project`, which
/// is None for it.
pub(super) fn project_header_name(id: &str) -> Option<&str> {
    let (_, name) = id.rsplit_once("/project/")?;
    (!name.contains('/')).then_some(name)
}

/// A group header row's id: a playbook header or a project header, as `is_playbook_header` and `project_header` set it.
pub(super) fn is_group_header(id: &str) -> bool {
    ["/playbook/", "/project/"]
        .into_iter()
        .any(|marker| id.rsplit_once(marker).is_some_and(|(_, name)| !name.contains('/')))
}
