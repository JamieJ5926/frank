//! The Agents tree's navigation keys: Home's `g` and `G` jump to the first and last row. `agents.rs`
//! declares this module and re-exports `jump_to_end` for its other tabs. The same module holds the
//! `a` lift and the `z` fold of the tree's rows.

use super::agent_subscribe;
use super::agents::{
    AgentsView, Flat, Kind, Node, STATE, State, current_view, derive_state, flatten_roots, is_structure,
    node_state, restore_selection, settle_on_row, visible_roots,
};
use crate::ui::config;
use std::collections::BTreeMap;

/// Home's `g` (first row) and `G` (last row): the Agents tab's own keys stay as they are, so classic is unchanged.
pub(super) fn jump_to_end(last: bool) -> bool {
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let Some(roots) = visible_roots(&st) else {
            return false;
        };
        let mut flat: Flat = Vec::new();
        flatten_roots(&roots, &st, &mut flat);
        if flat.is_empty() {
            return false;
        }
        restore_selection(&flat, &mut st);
        // Settle on a real row and re-sync the identity, as the Agents tab's own moves do, so the next paint keeps it.
        let target = if last { flat.len() - 1 } else { 0 };
        st.selected = settle_on_row(&flat, target, !last);
        st.selected_id = flat[st.selected].0.id.clone();
        true
    })
}
/// `a`: each Frank unit, batch and section keeps its rows in order, with the rows that hold work moved to the top. Drops no row.
pub(super) fn lift_active_rows(roots: Vec<Node>) -> Vec<Node> {
    roots.into_iter().map(lift_node).collect()
}

fn lift_node(mut node: Node) -> Node {
    node.kids = node.kids.into_iter().map(lift_node).collect();
    node.kids.sort_by_cached_key(|kid| !holds_active(kid));
    node
}

/// A row that is doing work, or has one under it.
fn holds_active(node: &Node) -> bool {
    agent_subscribe::is_active(node_state(node)) || node.kids.iter().any(holds_active)
}

/// `z`: a Frank unit folds its settled children, one seat at a time, into one closed batch row per seat (a seat of one
/// too); its active children stay open. Recurses through the tree; roots and sections are not Frank units.
pub(super) fn fold_settled_rows(roots: Vec<Node>) -> Vec<Node> {
    roots.into_iter().map(fold_settled_node).collect()
}

fn fold_settled_node(mut node: Node) -> Node {
    node.kids = node.kids.into_iter().map(fold_settled_node).collect();
    let is_frank = node.kind == Kind::Lane && !is_structure(&node.id);
    if is_frank && !node.kids.is_empty() {
        node.kids = batch_by_seat(&node.id, node.kids);
    }
    node
}

/// Active kids and existing batches stay as they are; the settled kids of each seat become one closed batch row.
fn batch_by_seat(frank_id: &str, kids: Vec<Node>) -> Vec<Node> {
    let mut out = Vec::with_capacity(kids.len());
    let mut groups: BTreeMap<String, Vec<Node>> = BTreeMap::new();
    for kid in kids {
        if kid.kind != Kind::Batch && !holds_active(&kid) {
            groups.entry(kid.seat.clone()).or_default().push(kid);
        } else {
            out.push(kid);
        }
    }
    for (seat, members) in groups {
        out.push(settled_batch(frank_id, &seat, members));
    }
    out
}

fn settled_batch(frank_id: &str, seat: &str, members: Vec<Node>) -> Node {
    let count = members.len();
    let short_seat = seat.strip_prefix("frank-").unwrap_or(seat);
    let model = members.iter().find(|member| !member.model.is_empty()).map(|member| member.model.clone()).unwrap_or_default();
    Node {
        id: format!("batch/{frank_id}/{short_seat}/{count}"),
        kind: Kind::Batch,
        name: format!("{count}x {short_seat}"),
        seat: short_seat.into(),
        state: derive_state(&members.iter().map(|member| member.state).collect::<Vec<_>>()),
        tokens: String::new(),
        model,
        step: None,
        action: String::new(),
        error: String::new(),
        age: String::new(),
        kids: members,
        playbook: None,
        last_tool: None,
        streaming: None,
        machine: None,
        project: None,
        session_cwd: None,
        chat: None,
    }
}

/// Cycles the Agents tab through every agent and the active view, and through the waiting view too
/// when `panel.waitingView` is on.
pub fn toggle_agents_active_only() {
    STATE.with(|cell| step_view(&mut cell.borrow_mut()));
}

/// One step of the view cycle, on a state the caller already holds borrowed. `a` and
/// `toggle_agents_active_only` both call it.
pub(super) fn step_view(st: &mut State) {
    st.view = Some(match current_view(st) {
        AgentsView::All => AgentsView::Active,
        AgentsView::Active if config::waiting_view() => AgentsView::Waiting,
        AgentsView::Active | AgentsView::Waiting => AgentsView::All,
    });
}

/// Drops settled lanes and workers, and any batch or section left with no row under it. Roots always
/// stay, and so does a standing chat's row whatever its state.
pub(super) fn active_view(roots: Vec<Node>) -> Vec<Node> {
    roots
        .into_iter()
        .map(|mut root| {
            root.kids = prune_kids(root.kids);
            root
        })
        .collect()
}

/// Keeps the lanes in state `wait` and the batches, sections and roots still holding one.
pub(super) fn waiting_view(roots: Vec<Node>) -> Vec<Node> {
    roots.into_iter().filter_map(waiting).collect()
}

fn waiting(mut node: Node) -> Option<Node> {
    // Read before the kids are filtered: a Frank unit whose child runs shows run (`node_state`), not wait.
    let shows_wait = !node.id.contains("/section/") && agent_subscribe::is_waiting(node_state(&node));
    node.kids = node.kids.into_iter().filter_map(waiting).collect();
    // A lane is kept in its own `wait` state, and every row above one stays so the wait sits under
    // its batch, section or Frank unit.
    // A standing chat's row stays in this view too, quiet or not.
    let keep = !node.kids.is_empty() || shows_wait || node.chat.is_some();
    keep.then(|| single_row(node))
}

/// A batch left holding one row after a view dropped the rest is that row: `1x implementer` over a
/// single worker says nothing the worker's own row does not, and the count reads `2x` only while
/// two remain (the user, 2026-11-23).
fn single_row(mut node: Node) -> Node {
    if node.kind == Kind::Batch && node.kids.len() == 1 {
        node.kids.remove(0)
    } else {
        node
    }
}

fn prune_kids(kids: Vec<Node>) -> Vec<Node> {
    kids.into_iter().filter_map(prune).collect()
}

fn prune(mut node: Node) -> Option<Node> {
    node.kids = prune_kids(node.kids);
    let keep = if node.kind == Kind::Batch || node.id.contains("/section/") {
        !node.kids.is_empty()
    } else {
        !node.kids.is_empty() || agent_subscribe::is_active(node.state) || node.chat.is_some()
    };
    keep.then(|| single_row(node))
}
