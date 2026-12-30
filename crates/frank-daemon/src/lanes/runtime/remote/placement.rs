//! Balance placement for a lane that runs on a peer machine: where each machine's lanes pause is
//! read, the order a placed spawn tries machines in, the load that feeds it, and the wire caps
//! a remote spawn carries.

use super::*;
use crate::ssh_polls::Sample;

use frank_rpc::protocol::LaneBudget;

/// The directory holding one `<machine>.balance.json` per machine: `data/balance` under the agent
/// directory, the path `frank balance pause` writes.
pub(in crate::lanes::runtime) fn balance_state_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("data").join("balance")
}

/// What `machine`'s balance state puts on placement at `now_unix`, from one read: the hold of a live
/// lanes pause, then the balancer's busy hold, which only ranks the machine later. A state file that
/// cannot be read holds the machine.
pub(super) fn machine_holds(
    dir: &Path,
    machine: &str,
    now_unix: u64,
) -> (Option<String>, Option<String>) {
    match frank_loadbalance::state::load(dir, machine) {
        Ok(state) => (
            frank_loadbalance::state::lanes_hold(&state, now_unix),
            frank_loadbalance::state::busy_hold(&state, now_unix),
        ),
        Err(error) => (Some(format!("balance state unreadable: {error}")), None),
    }
}

/// The machines a placed spawn tries, best first, with this machine as `local`: `rank_lanes` ranks
/// the machines that answered their last poll first, then those with no answer yet or a failed poll
/// in the order given, then draining peers last. The pre-flight in `place` is the reachability gate.
/// A machine is left out for `repo` when it cannot map `repo`; with no `repo` it is never left out.
/// Each peer's `hold` and `busy` come from that machine's balance state; `local` arrives with its
/// own.
pub(super) fn placement_order(
    peers: &[PeerLoad],
    local: LaneCandidate,
    refusals: &Refusals,
    repo: Option<&str>,
    now: Instant,
    balance_dir: &Path,
    now_unix: u64,
) -> Vec<Ranked> {
    let candidates = peers
        .iter()
        .filter(|peer| !refusals.unmapped(&peer.machine, repo))
        .map(|peer| {
            let (hold, busy) = machine_holds(balance_dir, &peer.machine, now_unix);
            LaneCandidate {
                machine: peer.machine.clone(),
                priority: peer.priority,
                local: false,
                hold,
                busy,
                answered: peer.reachable == Reachability::Reachable,
                lanes: peer.lanes_running,
                build_slots: peer.busy_slots,
                mem: peer.mem,
                cpu: peer.cpu,
                draining: refusals.state(&peer.machine, now),
            }
        })
        .collect();
    rank_lanes(Some(local), candidates)
}

/// `machine`'s load from its last ssh sample, carrying the `running` lanes this daemon holds there.
/// A poll that failed is the machine unreachable, never a zero load; so is one with no sample yet,
/// with the reason [`NOT_POLLED`].
pub(super) fn peer_load(machine: &str, running: usize, sample: Option<&Sample>) -> PeerLoad {
    let Some(sample) = sample else {
        return PeerLoad::unreachable(machine, NOT_POLLED.to_owned());
    };
    let load = match &sample.result {
        Ok(info) => PeerLoad::from_host(machine, info),
        Err(error) => PeerLoad::unreachable(machine, error.clone()),
    };
    PeerLoad {
        lanes_running: u32::try_from(running).ok(),
        ..load
    }
}

/// The caps a remote spawn carries to the machine: the same six axes, the wall time in seconds.
pub(super) fn wire_budget(budget: &Budget) -> LaneBudget {
    LaneBudget {
        max_requests: budget.max_requests,
        max_input_tokens: budget.max_input_tokens,
        max_output_tokens: budget.max_output_tokens,
        max_usd_micros: budget.max_usd_micros,
        max_wall_secs: budget.max_wall.map(|wall| wall.as_secs()),
        max_account_usage: budget.max_account_usage,
    }
}
