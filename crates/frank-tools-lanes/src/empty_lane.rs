//! Empty-lane prose classifier shared across agent loop, orchestrator yield,
//! and envelope generation.
//!
//! Source: old Frank `earlier Frank release/crates/frank_contracts/src/empty_lane.rs` @ 362917b0, verbatim.

/// Sentinel string emitted for a lane with no assistant report.
pub const EMPTY_LANE_SENTINEL: &str = "(empty lane report)";

/// True when the assistant emitted no actionable prose.
pub fn is_empty_prose(text: &str) -> bool {
    let text = text.trim();
    text.is_empty() || text == EMPTY_LANE_SENTINEL
}

