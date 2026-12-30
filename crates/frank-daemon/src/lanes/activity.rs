//! What a running lane is doing now: the closed `LaneActivity` the daemon derives from the lane's
//! counts, its build-slot holds and its queued tickets. The rules run in the order below and the
//! first that holds wins; a lane that is not running has none, and neither does a running lane
//! with no counts entry (counts is inserted with the live entry at admission, so its absence
//! means no live worker owns the lane; a resumed lane is handed a fresh entry by the resume
//! path, so after a restart it reads as counts-present even with no turns yet).

use std::path::Path;

use frank_types::LaneState;
use frank_panel_wire::LaneActivity;

use super::runtime::Counts;
use crate::build_slots::{self, Hold, Ticket, live_holds, live_tickets};

/// The build-slot records one roster read saw: the live holds and the waiting tickets.
#[derive(Debug, Default)]
pub struct Slots {
    pub holds: Vec<Hold>,
    pub tickets: Vec<Ticket>,
}

impl Slots {
    /// The records in `slot_dir` and its `queue` dir. A missing `slot_dir` (no path resolves) reads none.
    pub fn read(slot_dir: Option<&Path>, queue_dir: Option<&Path>) -> Self {
        Self {
            holds: slot_dir.map(live_holds).unwrap_or_default(),
            tickets: queue_dir.map(live_tickets).unwrap_or_default(),
        }
    }
}

/// The activity of `lane` in `state`. Rules, first match wins:
/// 1. A running build hold the lane's cwd attributes to it: `gate-`/`check-` holders are `Gating`, any
///    other `Building`; the earliest hold wins. A running hold wins over a waiting hold.
/// 2. A waiting hold the lane's cwd attributes to it: `QueuedBuildSlot` with `ahead: 0`; the earliest hold wins.
/// 3. A ticket the lane's cwd attributes to it: `QueuedBuildSlot` with `ahead` runnable tickets before
///    it, 0 for a ticket still being routed to a machine; the earliest ticket wins.
/// 4. A provider retry scheduled: `WaitingProvider`.
/// 5. Open `task` waits: `WaitingChildren` on every key they name.
/// 6. A wait another call open now holds (`Counts::open`): an `ask` before a landing before the oldest job wait.
/// 7. What the lane is held for after its turn ended (`Counts::hold`).
/// 8. `Working`. A running lane with no counts entry has none: counts lands with the live entry
///    at admission, so its absence means no live worker owns the lane (holds/tickets above still
///    apply, since slots are observed independently of counts).
///
/// Rules 2 and 3 carry whether a gate waits (rule 1's holders) and the reason the build-slot script wrote, which names
/// the machine.
pub fn derive(
    lane: &str,
    state: LaneState,
    counts: Option<&Counts>,
    slots: &Slots,
) -> Option<LaneActivity> {
    if state != LaneState::Running {
        return None;
    }
    if let Some(hold) = slots
        .holds
        .iter()
        .filter(|hold| !hold.waiting && attributed(hold.cwd.as_deref(), lane))
        .min_by_key(|hold| hold.since_ms)
    {
        return Some(
            if is_gate(&hold.holder) {
                LaneActivity::Gating {
                    step: hold.step,
                    since_ms: hold.since_ms,
                }
            } else {
                LaneActivity::Building {
                    step: hold.step,
                    machine: hold.remote.clone(),
                    since_ms: hold.since_ms,
                }
            },
        );
    }
    if let Some(hold) = slots
        .holds
        .iter()
        .filter(|hold| hold.waiting && attributed(hold.cwd.as_deref(), lane))
        .min_by_key(|hold| hold.since_ms)
    {
        return Some(LaneActivity::QueuedBuildSlot {
            ahead: 0,
            gate: is_gate(&hold.holder),
            // Between two reasons the claim has none; its machine is known all along.
            reason: hold.reason.clone().or_else(|| {
                hold.remote.as_ref().map(|machine| format!("a slot on {machine}"))
            }),
        });
    }
    if let Some(ticket) = slots
        .tickets
        .iter()
        .filter(|ticket| attributed(ticket.cwd.as_deref(), lane))
        .min_by_key(|ticket| ticket.since_ms)
    {
        return Some(LaneActivity::QueuedBuildSlot {
            // A ticket that is not runnable waits for its machine, not for the tickets before it.
            ahead: if ticket.runnable {
                build_slots::ahead(&slots.tickets, &ticket.name)
            } else {
                0
            },
            gate: is_gate(&ticket.holder),
            reason: ticket.reason.clone(),
        });
    }
    let Some(counts) = counts else {
        return None;
    };
    if let Some(retry) = &counts.retry {
        return Some(LaneActivity::WaitingProvider {
            attempt: retry.attempt,
            max_attempts: retry.max_attempts,
            delay_ms: retry.delay_ms,
            error: retry.error.clone(),
        });
    }
    if !counts.waits.is_empty() {
        return Some(LaneActivity::WaitingChildren {
            children: counts
                .waits
                .values()
                .flat_map(|wait| wait.keys.iter().cloned())
                .collect(),
        });
    }
    let open = counts.open.values().min_by_key(|wait| match wait {
        LaneActivity::WaitingUser => (0, 0),
        LaneActivity::Landing => (1, 0),
        LaneActivity::Working { job: Some(job) } => (2, job.since_ms),
        _ => (3, 0),
    });
    Some(
        open.or(counts.hold.as_ref())
            .cloned()
            .unwrap_or(LaneActivity::Working { job: None }),
    )
}

/// Whether a build-slot holder is a gate's: the names `tools/build-slot.sh` is given for one.
fn is_gate(holder: &str) -> bool {
    holder.starts_with("gate-") || holder.starts_with("check-")
}

/// Whether a record's working directory belongs to `lane`.
fn attributed(cwd: Option<&str>, lane: &str) -> bool {
    cwd.and_then(build_slots::lane_of) == Some(lane)
}
