//! Running rows that wait for room to start: listed, but holding no place, so they block neither
//! each other nor a lane that has room.
//!
//! Source: none (new code)

use super::Orch;

impl Orch {
    pub fn is_waiting(&self, lane: &str) -> bool {
        self.waiting.contains(lane)
    }

    pub(super) fn mark_waiting(&mut self, lane: &str) {
        self.waiting.insert(lane.to_owned());
        self.tree.set_waiting(self.waiting.len());
    }

    /// Takes the lane out of the places and says why in its `action`.
    pub fn wait_for(&mut self, lane: &str, why: String) {
        self.mark_waiting(lane);
        // A lane that found no room after its reservation gives its permit back until a worker claims it.
        if self.lanes.get(lane).is_some_and(|row| !row.active) {
            self.held.remove(lane);
        }
        self.set_action(lane, why);
    }

    /// Whether the lane was waiting; it counts against the places again.
    pub fn stop_waiting(&mut self, lane: &str) -> bool {
        if !self.waiting.remove(lane) {
            return false;
        }
        self.tree.set_waiting(self.waiting.len());
        self.set_action(lane, "starting".to_owned());
        true
    }
}
