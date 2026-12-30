//! Holds the operator-revive admission: a settled child whose parent has settled keeps its parent link
//! at the depth its settled row stores. The tree admission it sits in lives here too.
//!
//! Moved out of `orch/mod.rs` to hold the bloat ratchet; `Orch::reserve` calls `admit_tree_lane`.

use frank_lanes::children::Reviver;

use super::tree::{TreeError, TreeLane};
use super::{Orch, SpawnError};

impl Orch {
    /// Holds the tree and the permits, which count the same lanes, to `max_total`: `lanes.maxTotal` as the
    /// live generation has it at this admission.
    pub(crate) fn set_max_total(&mut self, max_total: usize) {
        self.tree.set_max_total(max_total);
        self.permits.set_limit(max_total);
    }

    /// Admits lane `id` into the session tree: a child under `parent`, or a root when there is no parent.
    pub(super) fn admit_tree_lane(
        &mut self,
        id: &str,
        seat: &str,
        parent: Option<&str>,
        allow_self_seat: bool,
        revived_by: Option<Reviver>,
        revived_from: Option<&str>,
    ) -> Result<TreeLane, SpawnError> {
        let admitted = match parent {
            Some(parent) => match self.tree.register_child(id, parent, seat, allow_self_seat) {
                // An operator's revive of a settled child whose parent has settled keeps the parent link
                // at the depth the settled row stores, the same admission `rearm` takes.
                Err(TreeError::ParentGone(gone)) if revived_by == Some(Reviver::Operator) => {
                    let depth = revived_from
                        .and_then(|from| self.lane_or_archived(from))
                        .map(|row| row.depth);
                    match depth {
                        Some(depth) => self.tree.register_orphan(id, seat, parent, depth),
                        None => Err(TreeError::ParentGone(gone)),
                    }
                }
                admitted => admitted,
            },
            None => self.tree.register(id, seat, None),
        };
        admitted.map_err(SpawnError::from)
    }
}
