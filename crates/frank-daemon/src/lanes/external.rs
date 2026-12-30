//! Lanes in flight for the daemon's concurrency limit.

use crate::orch::Orch;

/// Lanes counted against the daemon's concurrency: running lanes.
pub fn lanes_in_flight(orch: &Orch) -> usize {
    // The rows `Orch::roster` adds from the archive are settled, so they never count.
    orch.running_count()
}
