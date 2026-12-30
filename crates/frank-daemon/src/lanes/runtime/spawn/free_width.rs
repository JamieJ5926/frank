//! A parent lane's width cap, as the spawn check reads it, and the slots a `task wait` reports free.

use super::*;

impl LaneRuntime {
    /// The cap on `parent`'s children and how many of them run now, `None` for a lane this daemon
    /// does not know.
    pub(super) fn parent_cap(&self, parent: &str) -> Option<ParentCap> {
        let orch = self.orch.borrow();
        let lane = orch.lane(parent)?;
        let (key, count) = match lane.width_cap.as_ref() {
            Some(cap) => (cap.key.clone(), cap.count),
            None => (
                "task.width.med".to_owned(),
                self.settings.get::<TaskSettings>().width.med,
            ),
        };
        Some(ParentCap {
            key,
            count,
            running_children: orch.running_children(parent),
        })
    }

    /// `lane`'s `(running children, width)` when a child it asked for now would pass the stop, pause,
    /// lane-limit, tree-budget, lane-cap and width checks of admission.
    pub(crate) fn free_width(&self, lane: &str) -> Option<(usize, usize)> {
        let cap = self.parent_cap(lane)?;
        let width = (cap.running_children, cap.count);
        let lanes = self.settings.get::<LanesSettings>();
        let orch = self.orch.borrow();
        let refused = self.is_stopping()
            || pause_refusal(&self.daemon_dir).is_some()
            || crate::admission::lane_limit_refusal(&self.daemon_dir, orch.running_child_count())
                .is_some()
            || orch.spent_usd_ancestor(Some(lane)).is_some()
            || lane_cap_refusal(
                orch.running_count(),
                crate::admission::effective_lane_max(self, lanes.max_total),
                lanes.root_reserve,
                true,
                Some(cap),
            )
            .is_some();
        (!refused).then_some(width)
    }
}
