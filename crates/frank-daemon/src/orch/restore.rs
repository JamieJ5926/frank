//! Bringing an archived lane back into the roster, so a revive or a resume can read its row.

use super::{Orch, TokenSplit, lane_seq};

impl Orch {
    /// Bring an archived lane back into the roster at its admission position, so a revive can read
    /// it. The archive keeps its line; the roster row is the one `lanes.tsv` holds from here on. Returns
    /// false when the roster already holds the lane or the archive has no row for it.
    pub fn restore(&mut self, lane: &str) -> bool {
        if self.lanes.get(lane).is_some() {
            return false;
        }
        let Some(mut row) = self.archive.get(lane) else {
            return false;
        };
        if let Some(mode) = self.handoff.get(lane) {
            row.gate_handoff = *mode;
        }
        if row.start_head.is_none() {
            row.start_head = self.sidecar_start(lane);
        }
        let at = self
            .order
            .iter()
            .position(|other| lane_seq(other) > lane_seq(lane))
            .unwrap_or(self.order.len());
        // The counters of a lane this process retired are still here; after a restart they are not.
        if !self.accounting.knows(&row.id) {
            self.accounting.ensure(&row.id);
            self.accounting.record_restored(
                &row.id,
                row.tokens.unwrap_or(0),
                TokenSplit::from_counts(row.input_tokens, row.output_tokens, row.cached_tokens),
            );
            self.accounting
                .record_cost(&row.id, row.cost_micros.unwrap_or(0));
        }
        // The runtime drops the per-lane state of an id it is handed as retired; this lane is live again.
        self.retired.retain(|id| id != lane);
        self.insert_row(at, row);
        self.persist(lane);
        true
    }
}
