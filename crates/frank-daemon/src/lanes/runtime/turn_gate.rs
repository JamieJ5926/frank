use super::*;

impl LaneRuntime {
    /// Whether `lane`'s READY claim is a handoff to the parent that owns its gate, rather than a
    /// landing claim the lane must gate itself. The spawner set this from its own effective
    /// delegation level (already capped at its parent), and a remote placement carries it on the
    /// wire. A parent delegating exactly at the level below orchestrate runs its unit to a gated
    /// branch, so its children hand off. A parent at orchestrate owns the track and gates its
    /// units' merged heads itself, so its children stay `Final`.
    /// Whether the lane is a result check's box, from its row.
    pub(super) fn result_check(&self, lane: &str) -> bool {
        self.orch.borrow().lane(lane).is_some_and(|row| row.result_check)
    }

    pub(super) fn gate_handoff(&self, lane: &str) -> bool {
        self.orch.borrow().lane(lane).is_some_and(|row| row.gate_handoff)
    }
}
