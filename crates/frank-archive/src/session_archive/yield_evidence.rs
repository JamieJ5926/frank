//! Accepted-yield evidence for a lane row: whether the lane yielded at all, and whether the
//! yield was the capped BLOCKED one. `lane_runs.accepted_yield` holds it (`NULL` = none or
//! silence, `blocked`, `yielded`), and `SET_OUTCOME` maps it only after the stronger classes,
//! so a delivered writer stops falling through to `no-result`.

use super::lane_run::classification_line;
use super::*;

/// `accepted_yield_in` over entries already read, so `lane_run` reuses the parse it made.
pub(super) fn accepted_yield_in<'a>(entries: impl Iterator<Item = &'a SessionEntry>, shown: Option<&str>) -> Option<&'static str> {
    let mut yielded = false;
    for entry in entries {
        let SessionEntry::Message(message) = entry else { continue };
        let Message::ToolResult(result) = &message.message else { continue };
        // An errored yield was refused, not accepted: `accepted_yield_datas` does not check
        // `is_error`, so the filter lives here, as at `delivered_in`'s capped-BLOCKED arm.
        if result.is_error || result.tool_name != "yield" {
            continue;
        }
        if result
            .details
            .as_ref()
            .and_then(|details| details.get("yield"))
            .and_then(|yielded| yielded.get("blocked_accepted_over"))
            .is_some()
        {
            return Some("blocked");
        }
        yielded = true;
    }
    let shown = shown.filter(|text| !text.trim().is_empty());
    if !yielded && shown.is_none() {
        return None;
    }
    match shown.and_then(|text| classification_line(text)) {
        Some((word, _, _)) if word == "BLOCKED" => Some("blocked"),
        _ => Some("yielded"),
    }
}

/// `accepted_yield_in` for a row built from its store record alone: the record's report IS the
/// delivered report, so its classification is the evidence (`BLOCKED` blocked, any other
/// non-empty text yielded, nothing `None`).
pub(super) fn accepted_yield_of_report(report: Option<&str>) -> Option<&'static str> {
    let report = report.filter(|text| !text.trim().is_empty())?;
    match classification_line(report) {
        Some((word, _, _)) if word == "BLOCKED" => Some("blocked"),
        _ => Some("yielded"),
    }
}
