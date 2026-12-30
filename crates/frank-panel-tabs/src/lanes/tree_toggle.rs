//! The Lanes tab's tree view and the state a folded run shows.
//!
//! The view flag is `LaneView.tree`, which the chat sidebar holds, so the mode survives `/new`. A
//! parent's children fold into one row when they outnumber `panel.treeCollapseThreshold`
//! (`LaneView.collapse`), applied in `lane_tree::flatten`.
//!
//! Source: `crates/frank_tui/src/panel_tree_toggle.rs` at b134a9536 (the batch state rule).

use frank_types::LaneState;

/// The state a folded run shows: Failed if any lane failed, else Running if any lane runs, else
/// Completed when every lane completed, else Cancelled when any lane was cancelled, else Budget when
/// any lane ended on a spent budget, else Unknown.
pub fn aggregate(states: impl IntoIterator<Item = LaneState>) -> LaneState {
    let mut running = false;
    let mut all_completed = true;
    let mut cancelled = false;
    let mut budget = false;
    for state in states {
        match state {
            LaneState::Failed => return LaneState::Failed,
            LaneState::Running => running = true,
            LaneState::Cancelled => {
                cancelled = true;
                all_completed = false;
            }
            LaneState::Completed => {}
            LaneState::Budget => {
                budget = true;
                all_completed = false;
            }
            LaneState::Unknown => all_completed = false,
        }
    }
    if running {
        LaneState::Running
    } else if all_completed {
        LaneState::Completed
    } else if cancelled {
        LaneState::Cancelled
    } else if budget {
        LaneState::Budget
    } else {
        LaneState::Unknown
    }
}
