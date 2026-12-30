//! `[machines].slots`: the lanes a machine already holds for this daemon, the spawns still being
//! placed there included.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use frank_rpc::protocol::LaneRow;
use frank_settings::remote::{Machine, MachinesSettings};

use super::{
    ErrorCode, LaneRuntime, LaneState, SpawnFailure, balance_state_dir, now_secs, runs_on_peer,
};

/// The places taken on each machine by a spawn that passed its slot check and whose lane row does
/// not name the machine yet. The check awaits the login and relay shipments and the checkout probe
/// before the row does, so without this every spawn that arrives in that time reads the same count.
#[derive(Default)]
pub(in crate::lanes::runtime) struct Placing(Rc<RefCell<BTreeMap<String, usize>>>);

impl Placing {
    /// Takes a place on `machine`, held until the returned value is dropped. Take it with no await
    /// after the slot check.
    pub(super) fn hold(&self, machine: &str) -> SlotHold {
        *self.0.borrow_mut().entry(machine.to_owned()).or_default() += 1;
        SlotHold {
            placing: Rc::clone(&self.0),
            machine: machine.to_owned(),
        }
    }

    fn on(&self, machine: &str) -> usize {
        self.0.borrow().get(machine).copied().unwrap_or(0)
    }
}

/// One place taken on a machine by [`Placing::hold`].
pub(super) struct SlotHold {
    placing: Rc<RefCell<BTreeMap<String, usize>>>,
    machine: String,
}

impl Drop for SlotHold {
    fn drop(&mut self) {
        if let Some(held) = self.placing.borrow_mut().get_mut(&self.machine) {
            *held -= 1;
        }
    }
}

/// The lanes a machine's `[machines].slots` is checked against. `rows` is its last answered roster and
/// `held` has one entry per lane this daemon holds there, with the peer's lane id once it is known. The
/// count is the lanes the roster shows running, plus each held lane that is not one of them, so a lane
/// sent since that answer counts and none counts twice. With no answered roster it is the held lanes.
fn peer_lane_count<'a>(
    rows: Option<&[LaneRow]>,
    held: impl Iterator<Item = Option<&'a str>>,
) -> usize {
    let running: BTreeSet<&str> = rows
        .unwrap_or_default()
        .iter()
        .filter(|row| runs_on_peer(row))
        .map(|row| row.lane.as_str())
        .collect();
    let unlisted = held
        .filter(|lane| lane.is_none_or(|lane| !running.contains(lane)))
        .count();
    running.len() + unlisted
}

/// The refusal a spawn on a machine meets when `cap` (its effective lane cap) lanes already run
/// there.
pub(super) fn machine_slot_refusal(machine: &Machine, running: usize, cap: u32) -> Option<String> {
    (running >= usize::try_from(cap).unwrap_or(usize::MAX)).then(|| {
        format!(
            "{} already runs {running} lane(s), its [machines].slots = {cap}; no lane is placed there until one finishes or the setting is raised",
            machine.name
        )
    })
}

impl LaneRuntime {
    /// The lanes `machine` runs, the count `[machines].slots` is checked against (`peer_lane_count`):
    /// the lanes its last roster poll shows running, whoever started them, plus the lanes this daemon
    /// holds there that are not among them. This daemon holds a reservation still starting, and a
    /// started lane until the machine reports it ended, plus each spawn still being placed
    /// there (`Placing`). Starts a roster poll that is due.
    pub(in crate::lanes::runtime) fn running_on(&self, machine: &str) -> usize {
        self.peer_rosters();
        let roster = self
            .peer_rosters
            .last(machine)
            .filter(|roster| roster.answered.is_some());
        let orch = self.orch.borrow();
        let lanes = orch.roster();
        let held = lanes.iter().filter_map(|lane| {
            let remote = lane.remote.as_ref()?;
            (remote.row.machine == machine
                && (lane.state == LaneState::Running
                    || (remote.row.lane.is_some() && !remote.ended)))
                .then_some(remote.row.lane.as_deref())
        });
        peer_lane_count(roster.as_ref().map(|roster| roster.rows.as_slice()), held)
            + self.placing.on(machine)
    }

    /// `machine`'s lane cap with its live balance claims applied: `machine.slots` capped by any
    /// active inference claim. One state read per check; an unreadable state keeps `machine.slots`.
    pub(super) fn machine_lane_cap(&self, machine: &Machine) -> u32 {
        let dir = balance_state_dir(self.agent_dir());
        match frank_loadbalance::state::load(&dir, &machine.name) {
            Ok(state) => {
                frank_loadbalance::state::effective_lane_cap(machine.slots, &state, now_secs())
            }
            Err(error) => {
                eprintln!(
                    "frank-daemon: placement: {} balance state: {error}",
                    machine.name
                );
                machine.slots
            }
        }
    }

    /// Takes this spawn's place on `machine`, or refuses `busy` when its slots are full.
    pub(super) fn take_slot(&self, machine: &Machine) -> Result<SlotHold, SpawnFailure> {
        let cap = self.machine_lane_cap(machine);
        match machine_slot_refusal(machine, self.running_on(&machine.name), cap) {
            Some(message) => Err(SpawnFailure {
                code: Some(ErrorCode::Busy),
                message,
                refused: true,
            }),
            // No await since the count.
            None => Ok(self.placing.hold(&machine.name)),
        }
    }

    /// Whether `machine` has a slot free of lanes, so only spawns still being placed can fill it.
    pub(super) fn slot_free_of_lanes(&self, machine: &Machine) -> bool {
        let lanes = self.running_on(&machine.name) - self.placing.on(&machine.name);
        machine_slot_refusal(machine, lanes, self.machine_lane_cap(machine)).is_none()
    }

    /// Why a scheduled fire to `machine` waits now: its effective lane cap lanes already run there. The schedule checks
    /// this before it reserves a lane row, so a full peer costs no failed row per retry.
    pub(crate) fn machine_slot_hold(&self, machine: &str) -> Option<String> {
        let machine = self.settings.get::<MachinesSettings>().get(machine)?;
        machine_slot_refusal(
            &machine,
            self.running_on(&machine.name),
            self.machine_lane_cap(&machine),
        )
    }
}
