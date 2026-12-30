use super::*;

impl LaneRuntime {
    pub(super) fn real_depth(&self, lane: &str) -> u16 {
        real_depth(&self.orch.borrow(), lane)
    }

    /// The settle path's cancellations for a lane that settles cancelled or failed. The chat's own
    /// children are cancelled first. `chat.cancel_children()` stops this chat session's own
    /// children, not this lane's child lanes: those keep running (and hold this lane's worktree)
    /// unless each is cancelled here. `cancel` cascades to descendants itself, so only direct children
    /// are named. The ids are collected into owned strings first: `cancel` borrows the
    /// orch mutably, so no borrow may be live across the calls. A child already settled
    /// (a race with its own settle) errors and is noted, never failing this settle.
    /// A finished, non-held child with a descendant run still in this process is named too: a lane
    /// revived below it would otherwise keep running with nobody following it.
    pub(super) fn cancel_settled_children(
        self: &Rc<Self>,
        lane: &str,
        chat: Option<&Chat>,
        cancelled_or_failed: bool,
    ) {
        if !cancelled_or_failed {
            return;
        }
        if let Some(chat) = chat {
            chat.cancel_children();
        }
        let parent_reason = self.cancelled_reason(lane);
        let reason = if parent_reason.is_empty() {
            crate::orch::CANCELLED_BY_PARENT
        } else {
            parent_reason.as_str()
        };
        let children: Vec<String> = {
            let orch = self.orch.borrow();
            let live = self.live.borrow();
            orch.children_of(lane)
                .into_iter()
                .map(|child| child.id.clone())
                .filter(|child| {
                    let child = child.as_str();
                    child != lane
                        && (orch
                            .lane(child)
                            .is_some_and(|row| row.state == LaneState::Running)
                            || live.get(child).is_some_and(|entry| entry.held)
                            || descendants_in_live(&orch, |id| live.contains_key(id), child))
                })
                .collect()
        };
        for child in children {
            if let Err(error) = self.cancel(&child, reason, None) {
                eprintln!(
                    "frank-daemon: lane {lane} settled cancelled/failed: child {child} cancel failed: {error}"
                );
            }
        }
    }
}

/// Whether a lane still has work in its worktree: its chat has children running, or a child lane of
/// `lane` is still active, or a descendant run is still in this process. A child's registry entry
/// settles before its lane stops, so a cancelled lane waits on both.
/// The chat's effective thinking level as its lane records it: `None` when the model has no reasoning.
pub(super) fn effective_thinking(chat: &Chat) -> Option<String> {
    let (reasoning, level) = chat.thinking();
    reasoning.then(|| level.name().to_owned())
}

pub(super) fn children_busy(orch: &Orch, lane: &str, chat: &Chat, live_ids: &[String]) -> bool {
    chat.running_children() > 0
        || descendants_in_live(orch, |id| live_ids.iter().any(|live| live == id), lane)
        || orch.children_of(lane).iter().any(|row| row.active)
}

/// True when a descendant lane's run is still in this process. `orch.cancel` clears `active`
/// at the signal, before the run returns, and a grandchild is not in this chat's registry, so
/// the hold waits on the live map: a lane is inserted there at spawn and removed only when its
/// run finishes teardown.
pub(super) fn descendants_in_live(orch: &Orch, is_live: impl Fn(&str) -> bool, lane: &str) -> bool {
    let mut stack = orch.children_of(lane);
    let mut seen = 0usize;
    // Bound by every child edge in the roster, not by the number of parents. A parent-count
    // cap stops the walk before an early child's grandchild when later siblings fill the slots.
    let cap = orch.child_edge_bound();
    while let Some(row) = stack.pop() {
        if seen >= cap {
            break;
        }
        seen += 1;
        if is_live(&row.id) {
            return true;
        }
        stack.extend(orch.children_of(&row.id));
    }
    false
}

/// The depth a lane's tools are built at: one below its requester. Every lane is a child agent
/// whatever spawned it — a `task` call from the chat, a `lane spawn` request (parent null), or a
/// resumed session — so every lane's tools sit at its tree depth plus one, and only the root chat
/// itself builds at 0. Before the rule was uniform, a lane with no `task`-call ancestor and no
/// session built at 0, mounted no `yield`, and settled `completed` with its last prose as the
/// report.
fn real_depth(orch: &Orch, lane: &str) -> u16 {
    orch.lane(lane).map_or(0, |found| found.depth) + 1
}

/// Whether a task revive's lane parent is the reviewer, or a lane the reviewer's `revived_from` chain
/// reaches: a child of an operator-revived parent is revived by the revive of that parent. The chain
/// is acyclic, but a bad row must not loop, so the walk is bounded by the lanes the orch holds.
pub(super) fn task_parent_accepts(
    orch: &Orch,
    lane_parent: Option<&str>,
    reviewer: Option<&str>,
) -> bool {
    // A lane with no parent is revived only by a reviewer with none: the chain below ends in `None`,
    // which must not match it.
    if lane_parent.is_none() {
        return reviewer.is_none();
    }
    let mut current = reviewer;
    for _ in 0..=orch.roster().len() {
        if current == lane_parent {
            return true;
        }
        let Some(id) = current else {
            return false;
        };
        current = orch.lane(id).and_then(|row| row.revived_from.as_deref());
    }
    false
}
