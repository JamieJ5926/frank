use super::*;

impl LaneRuntime {
    /// Whether a journal belongs to a lane that is live, or to a stopped lane a revive can continue.
    /// A journal file is named by its lane id.
    pub(super) fn journal_owned(&self, path: &Path) -> bool {
        let Some(lane) = path.file_stem().and_then(|name| name.to_str()) else {
            return false;
        };
        if self.live.borrow().contains_key(lane) {
            return true;
        }
        self.orch
            .borrow()
            .lane_or_archived(lane)
            .is_some_and(|row| self.revive_refusal(&row).is_none())
    }
}
