//! The close a lane's own settle could not write, made by the first pass that reads the store after
//! it: the unit still reads `running` while the roster says its lane is settled.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use chrono::DateTime;
use frank_orch::pool::{self, Close};
use frank_types::LaneState;

use super::{finish_unit, is_outage_end, running_unit_id};
use crate::lanes::runtime::LaneRuntime;
use crate::orch::registry::Lane;

thread_local! {
    /// By lane id, a missed `landed` or refused close: the roster row does not say how a landing
    /// ended. A restart loses it, and the unit then closes by its row's state.
    static LANDINGS: RefCell<HashMap<String, Close>> = RefCell::default();
}

/// Keep what `lane`'s landing decided, after its close failed.
pub(super) fn remember_landing(lane: &str, close: &Close) {
    if matches!(close, Close::Landed(_) | Close::Refused(_)) {
        LANDINGS.with_borrow_mut(|missed| missed.insert(lane.to_owned(), close.clone()));
    }
}

/// One close [`settled_closes`] decided on. The unit is resolved there, once, and the write takes
/// that id as it is.
pub(super) struct Closing {
    unit: String,
    lane: String,
    settled_at: u64,
    close: Close,
    counts: bool,
}

/// What [`write_closes`] did.
#[derive(Default)]
pub(super) struct Settled {
    /// The units whose lane is settled, closed now or not: none of them is to be released.
    pub(super) units: BTreeSet<String>,
    /// The lanes whose close wrote. Any means a units snapshot read before the call is stale.
    pub(super) closed: Vec<String>,
    /// Whether a close failed again.
    pub(super) failed: bool,
}

/// The close each `running` unit whose last lane settled takes, from that lane's outcome, read from
/// the roster alone. A unit is left alone while any lane for it runs or is parked, when a restart
/// ended its lane (that one is revived or released) and when its lane never built a chat (its launch
/// failed, so the unit goes back). The caller owns the pool.
pub(super) fn settled_closes(rt: &LaneRuntime, units: &[pool::Unit]) -> Vec<Closing> {
    let running: Vec<pool::Unit> = units
        .iter()
        .filter(|unit| unit.state == pool::RUNNING)
        .cloned()
        .collect();
    if running.is_empty() {
        return Vec::new();
    }
    // A label that is another unit's whole id names that unit's lane, not a retry of a running one.
    let unit_of = |label: &str| {
        let other = units
            .iter()
            .any(|unit| unit.id == label && unit.state != pool::RUNNING);
        (!other).then(|| running_unit_id(&running, label)).flatten()
    };
    let orch = rt.orch();
    let parked = rt.parked_lanes();
    let roster = orch.roster();
    let mut busy: BTreeSet<&str> = BTreeSet::new();
    // The roster is in lane order, so a unit keeps its last lane.
    let mut last: BTreeMap<&str, &Lane> = BTreeMap::new();
    let live = rt.live_lanes();
    for (_, label) in &live {
        busy.extend(unit_of(label));
    }
    for row in roster.iter() {
        let row: &Lane = row;
        let Some(id) = row.label.as_deref().and_then(&unit_of) else {
            continue;
        };
        if matches!(row.state, LaneState::Running | LaneState::Unknown) || parked.contains(&row.id)
        {
            busy.insert(id);
        }
        last.insert(id, row);
    }
    let mut closes = Vec::new();
    for (id, row) in last {
        let error = row.error.as_deref().unwrap_or("");
        let Some(settled_at) = row.settled_at else {
            continue;
        };
        // A revived lane keeps its `casualty_at`, so only its last error says a restart ended it.
        if busy.contains(id)
            || super::super::revive::is_restart_end(error)
            || (row.state != LaneState::Completed
                && row.transcript.is_none()
                && row.remote.is_none())
        {
            continue;
        }
        let close = LANDINGS
            .with_borrow(|missed| missed.get(&row.id).cloned())
            .unwrap_or(match row.state {
                LaneState::Completed => Close::Done,
                _ => Close::Failed,
            });
        let counts = matches!(close, Close::Failed)
            && row.state != LaneState::Cancelled
            && !(row.state == LaneState::Failed && is_outage_end(error));
        closes.push(Closing {
            unit: id.to_owned(),
            lane: row.id.clone(),
            settled_at,
            close,
            counts,
        });
    }
    closes
}

/// Write `closes`, for a thread off the daemon's loop. A unit that entered `running` after its lane
/// settled is left alone: someone claimed it again. The caller holds the store turn.
pub(super) fn write_closes(root: &Path, closes: Vec<Closing>, cap: u32) -> Settled {
    let mut found = Settled::default();
    let audit = pool::Audit::new(root);
    for Closing {
        unit: id,
        lane,
        settled_at,
        close,
        counts,
    } in closes
    {
        let claimed_since = match audit.entered_at(&id, pool::RUNNING) {
            Ok(entered) => entered
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                .is_some_and(|at| u64::try_from(at.timestamp()).is_ok_and(|at| at > settled_at)),
            Err(error) => {
                eprintln!("frank-daemon: refill: unit {id} stayed running: {error}");
                true
            }
        };
        if claimed_since {
            continue;
        }
        match finish_unit(root, &lane, &id, &close, counts, cap) {
            Ok(true) => {
                eprintln!(
                    "frank-daemon: refill: unit {id} was still running after lane {lane} settled; closed as {close:?}"
                );
                found.closed.push(lane);
            }
            // Another writer moved the unit first.
            Ok(false) => {}
            Err(error) => {
                eprintln!("frank-daemon: refill: unit {id} did not close as {close:?}: {error}");
                found.failed = true;
            }
        }
        found.units.insert(id);
    }
    found
}

/// Drop the landings whose close is now written. They are kept on the daemon's loop thread, so the
/// caller of [`write_closes`] runs this there.
pub(super) fn forget_landings(settled: &Settled) {
    LANDINGS.with_borrow_mut(|missed| {
        for lane in &settled.closed {
            missed.remove(lane);
        }
    });
}
