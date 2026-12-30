use frank_lanes::board::{Status, shared};
use frank_panel_wire::{LaneInfo, UnitInfo, UnitState};
use frank_types::LaneState;

/// The tasks on every task board the process holds, in snapshot order, that the panel lists as open:
/// every Done task, and a Claimed task only while a live agent holds it. A Pending task is not open.
/// A live agent is a lane the roster lists as running, or a session in `live_sessions` (a root claim names
/// its session id). Board records are not changed. Absent when no task is listed, so a chat with none
/// carries no `units` key.
pub fn units_section(lanes: &[LaneInfo], live_sessions: &[String]) -> Option<Vec<UnitInfo>> {
    let units: Vec<UnitInfo> = shared()
        .snapshot()
        .into_iter()
        .flat_map(move |board| {
            let parent = board.parent;
            board.tasks.into_iter().filter_map(move |view| {
                let state = match view.task.status {
                    Status::Pending => return None,
                    Status::Claimed if !held_by_live_agent(view.task.claimant.as_deref(), lanes, live_sessions) => {
                        return None;
                    }
                    Status::Claimed => UnitState::Claimed,
                    Status::Done => UnitState::Done,
                    Status::Dropped => return None,
                };
                Some(UnitInfo {
                    parent: parent.clone(),
                    id: view.task.id,
                    title: view.task.title,
                    state,
                    claimant: view.task.claimant,
                    stage: None,
                    attempts: None,
                    last_verdict: None,
                    blocked_reason: None,
                })
            })
        })
        .collect();
    (!units.is_empty()).then_some(units)
}

/// Whether `claimant` is a live agent: a session in `live_sessions`, or a lane the roster lists as running.
fn held_by_live_agent(claimant: Option<&str>, lanes: &[LaneInfo], live_sessions: &[String]) -> bool {
    claimant.is_some_and(|claimant| {
        live_sessions.iter().any(|id| id == claimant)
            || lanes
                .iter()
                .any(|lane| lane.id == claimant && lane.state == LaneState::Running)
    })
}
