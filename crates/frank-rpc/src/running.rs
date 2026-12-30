//! The one count of running lanes. The daemon counts its wire rows, a client counts either row form, and the panel
//! document carries the result as [`LaneTally`]; every surface prints the [`Running`] made here.

use frank_fmt::Running;
use frank_panel_wire::{LaneActivity, LaneInfo, LaneTally, LaneTier};
use frank_types::LaneState;

use crate::protocol::{LaneRow, RowKind};

/// The running lanes among the panel document's lanes.
pub fn of_infos<'a>(lanes: impl IntoIterator<Item = &'a LaneInfo>) -> Running {
    let mut count = Running::default();
    for lane in lanes {
        let reason = lane.wait_reason.as_deref();
        add(
            &mut count,
            lane.state,
            lane.tier,
            lane.activity.as_ref(),
            reason,
            &lane.host,
        );
    }
    count
}

/// The running lanes among the rows of a lanes reply; a job row is not a lane.
pub fn of_rows<'a>(rows: impl IntoIterator<Item = &'a LaneRow>) -> Running {
    let mut count = Running::default();
    for row in rows.into_iter().filter(|row| row.kind == RowKind::Lane) {
        let reason = row.wait_reason.as_deref();
        add(
            &mut count,
            row.state,
            row.tier,
            row.activity.as_ref(),
            reason,
            &row.host,
        );
    }
    count
}

/// Counts one lane when it runs. A running row with no activity, from an older daemon, waits when it names a reason.
fn add(
    count: &mut Running,
    state: LaneState,
    tier: LaneTier,
    activity: Option<&LaneActivity>,
    reason: Option<&str>,
    host: &str,
) {
    if state != LaneState::Running {
        return;
    }
    match tier {
        LaneTier::Lead => count.leads += 1,
        LaneTier::Unit => count.units += 1,
        LaneTier::Worker => count.workers += 1,
    }
    if activity.map_or(reason.is_some(), |activity| activity.waits(reason)) {
        count.waiting += 1;
    }
    if let Some(lanes) = count.machines.get_mut(host) {
        *lanes += 1;
    } else if !host.is_empty() {
        count.machines.insert(host.to_owned(), 1);
    }
}

/// The count a daemon's tally carries.
pub fn from_wire(tally: &LaneTally) -> Running {
    Running {
        leads: tally.leads,
        units: tally.units,
        workers: tally.workers,
        waiting: tally.waiting,
        machines: tally.machines.clone(),
    }
}

/// The tally a daemon sends: the running count with the lanes it settled since local midnight.
pub fn to_wire(count: Running, finished_today: usize, failed_today: usize) -> LaneTally {
    LaneTally {
        leads: count.leads,
        units: count.units,
        workers: count.workers,
        waiting: count.waiting,
        machines: count.machines,
        finished_today,
        failed_today,
    }
}
