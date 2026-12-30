//! One row per balance machine, saying where build and lane work goes and why. The `balance NAME`
//! line of `frank host status` and `balance.machines[]` of its JSON both render from it.

use std::collections::BTreeMap;
use std::fmt;
use std::time::SystemTime;

use frank_loadbalance::placements::{Outcome, Placement};
use frank_loadbalance::shape::{Machine, ResourceKind};
use frank_loadbalance::state::{AutoHold, Sample};
use frank_loadbalance::{placements, slots, state};
use frank_rpc::peers::PeerLoad;
use frank_runtime::runtime::setup::Setup;
use frank_settings::devices::MachineSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::remote::LOCAL;
use serde::Serialize;

use super::Located;

/// What one machine holds now. A figure nothing could read is `None`, printed `null` or `-`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BalanceRow {
    #[serde(flatten)]
    pub machine: Machine,
    pub build: BuildUse,
    pub queue: QueueUse,
    pub load_per_core: Option<f64>,
    /// PSI cpu `some avg10`, percent; not divided by cores.
    pub cpu_pressure: Option<f64>,
    pub lanes: LaneUse,
    /// `None` when the balance state is unreadable, empty when nothing holds the machine.
    pub holds: Option<Vec<HoldKind>>,
    /// What the balancer loop last read.
    pub sample: Option<Sample>,
    /// The balancer's own hold while it is live.
    pub hold: Option<AutoHold>,
    /// Seconds from the sample to this reading, for the text line.
    #[serde(skip)]
    sampled_ago: Option<u64>,
    pub last_placement: Option<Placement>,
}

/// Build slots in use and the enforced limit. On `local`, `used` is every live slot and may exceed
/// `total`. On a remote it is the builds bound there that are not waiting, at most `total`.
#[derive(Debug, Clone, Serialize)]
pub(super) struct BuildUse {
    pub used: Option<usize>,
    pub total: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct QueueUse {
    pub waiting: Option<usize>,
    pub kind: QueueKind,
}

/// What `waiting` counts: this Mac's build queue tickets, or the builds that wait for a remote's
/// slot or memory.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum QueueKind {
    BuildTickets,
    RemoteWait,
}

/// Running lanes and the lane cap, which is not the build slot limit.
#[derive(Debug, Clone, Serialize)]
pub(super) struct LaneUse {
    pub running: Option<usize>,
    pub cap: Option<usize>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum HoldKind {
    Pause,
    Drain,
    Shrink,
    Busy,
}

/// The rows of `located.balance`, local first. Each shared source is read once; `lanes` is the
/// running count per lane host, `None` when the daemon did not say.
pub(super) fn rows(
    setup: &Setup,
    located: &Located,
    local_load: &PeerLoad,
    loads: &[PeerLoad],
    lanes: Option<&BTreeMap<String, usize>>,
) -> Vec<BalanceRow> {
    let settings = &setup.global_only.settings;
    let dir = located.gate_slot_dir.as_deref();
    let alive = &frank_proc::process_groups::process_alive;
    let used = dir.and_then(|dir| slots::live_slots(dir, alive).ok());
    let tickets = dir.and_then(|dir| slots::live_tickets(dir, alive).ok());
    let waiters = dir.and_then(|dir| slots::memory_waiters(dir, alive).ok());
    let placed = dir.and_then(|dir| placements::last_placements(&dir.join("wait.log")).ok());
    let local_total = dir.and_then(|dir| {
        slots::local_total(
            dir,
            frank_settings::balance::configured_local_slots(&setup.loaded.settings),
            std::thread::available_parallelism()
                .ok()
                .map(std::num::NonZero::get),
        )
    });
    // A lane of this Mac reports `machine.name` when that is set.
    let local_name = &settings.get::<MachineSettings>().name;
    let configured_local_cap = settings.get::<LanesSettings>().max_total;
    let state_dir = setup.agent_dir.join("data").join("balance");
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    located
        .balance
        .iter()
        .cloned()
        .map(|mut machine| {
            let row = located.machines.iter().find(|row| row.name == machine.id);
            let local = machine.id == LOCAL;
            // build-slot.sh writes a remote's ssh destination, not its row name; wait.log uses
            // both names.
            let is_here = |host: &str| host == machine.id || row.is_some_and(|row| host == row.ssh);
            // An unreadable file leaves its three figures unknown, so status still answers.
            let held = state::load(&state_dir, &machine.id)
                .map_err(|error| eprintln!("frank: balance: {error}"))
                .ok();
            let effective_build =
                |configured: usize| match (held.as_ref(), u32::try_from(configured).ok()) {
                    (Some(held), Some(configured)) => {
                        state::effective_build_slots(configured, held, now) as usize
                    }
                    _ => configured,
                };
            let total = if local {
                local_total.map(effective_build)
            } else {
                machine
                    .resources
                    .iter()
                    .find(|resource| matches!(resource.kind, ResourceKind::BuildSlot))
                    .and_then(|resource| usize::try_from(resource.capacity).ok())
                    .map(effective_build)
            };
            let (taken, queue) = if local {
                let queue = QueueUse {
                    waiting: tickets.as_ref().map(Vec::len),
                    kind: QueueKind::BuildTickets,
                };
                (used.as_ref().map(Vec::len), queue)
            } else {
                // A Mac slot naming this machine is a build bound there, not one running there: a
                // bound build beyond the enforced limit cannot hold a slot on it. A memory waiter
                // may hold a Mac slot or none (it can wait while routing, before any claim), so it
                // is matched to its slot by holder: a remote runs one build per holder at a time.
                let split = used.as_ref().zip(waiters.as_ref()).map(|(slots, waiters)| {
                    let bound: Vec<&str> = slots
                        .iter()
                        .filter(|slot| slot.host.as_deref().is_some_and(is_here))
                        .map(|slot| slot.holder.as_str())
                        .collect();
                    let waiting_holders: Vec<&str> = waiters
                        .iter()
                        .filter(|waiter| is_here(&waiter.machine))
                        .map(|waiter| waiter.holder.as_str())
                        .collect();
                    let slotted = bound
                        .iter()
                        .filter(|holder| waiting_holders.contains(holder))
                        .count();
                    let unslotted = waiting_holders
                        .iter()
                        .filter(|holder| !bound.contains(holder))
                        .count();
                    let free_of_memory = bound.len() - slotted;
                    let running = total.map_or(free_of_memory, |total| free_of_memory.min(total));
                    (running, bound.len() - running + unslotted)
                });
                let queue = QueueUse {
                    waiting: split.map(|(_, waiting)| waiting),
                    kind: QueueKind::RemoteWait,
                };
                (split.map(|(running, _)| running), queue)
            };
            let build = BuildUse { used: taken, total };
            let running: Option<usize> = lanes.map(|lanes| {
                lanes
                    .iter()
                    .filter(|(host, _)| {
                        if local {
                            host.is_empty() || *host == LOCAL || *host == local_name
                        } else {
                            **host == machine.id
                        }
                    })
                    .map(|(_, count)| count)
                    .sum()
            });
            let cap = if local {
                match held.as_ref() {
                    Some(held) => {
                        let effective = state::effective_lane_cap(
                            u32::try_from(configured_local_cap).unwrap_or(u32::MAX),
                            held,
                            now,
                        ) as usize;
                        (effective > 0).then_some(effective)
                    }
                    None => (configured_local_cap > 0).then_some(configured_local_cap),
                }
            } else {
                row.and_then(|row| usize::try_from(row.slots).ok())
                    .map(|configured| match (held.as_ref(), u32::try_from(configured).ok()) {
                        (Some(held), Some(configured)) => {
                            state::effective_lane_cap(configured, held, now) as usize
                        }
                        _ => configured,
                    })
            };
            let busy = held
                .as_ref()
                .is_some_and(|held| state::busy_hold(held, now).is_some());
            let holds: Option<Vec<HoldKind>> = held.as_ref().map(|held| {
                [
                    state::paused_now(held, now).then_some(HoldKind::Pause),
                    held.drain.is_some().then_some(HoldKind::Drain),
                    (!held.live_claims(now).is_empty()).then_some(HoldKind::Shrink),
                    busy.then_some(HoldKind::Busy),
                ]
                .into_iter()
                .flatten()
                .collect()
            });
            let (sample, hold) = held.map_or((None, None), |held| {
                (held.sample, held.hold.filter(|_| busy))
            });
            let sampled_ago = sample
                .as_ref()
                .map(|sample| now.saturating_sub(sample.at_unix));
            let load = std::iter::once(local_load)
                .chain(loads)
                .find(|load| load.machine == machine.id);
            let last_placement = placed.as_ref().and_then(|placed| {
                placed
                    .iter()
                    .filter(|(host, _)| is_here(host))
                    .map(|(_, placement)| placement)
                    .max_by(|a, b| a.at.cmp(&b.at))
                    .cloned()
            });
            // One row never shows two limits.
            if local && let Some(total) = total {
                for resource in &mut machine.resources {
                    if matches!(resource.kind, ResourceKind::BuildSlot) {
                        resource.capacity = total as u64;
                    }
                }
            }
            BalanceRow {
                build,
                queue,
                load_per_core: load.and_then(|load| load.cpu),
                cpu_pressure: load.and_then(|load| load.cpu_pressure),
                lanes: LaneUse { running, cap },
                holds,
                sample,
                hold,
                sampled_ago,
                last_placement,
                machine,
            }
        })
        .collect()
}

/// A figure, or `-` when it is unknown.
fn known<T: fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}

impl fmt::Display for BalanceRow {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let queue_kind = match self.queue.kind {
            QueueKind::BuildTickets => "build tickets",
            QueueKind::RemoteWait => "remote wait",
        };
        let load = self
            .load_per_core
            .map_or_else(|| "-".to_owned(), |load| format!("{load:.2}/core"));
        let pressure = self
            .cpu_pressure
            .map_or_else(|| "-".to_owned(), |percent| format!("{percent:.2}%"));
        let hold = match &self.holds {
            None => "-".to_owned(),
            Some(kinds) if kinds.is_empty() => "open".to_owned(),
            Some(kinds) => kinds
                .iter()
                .map(|kind| match kind {
                    HoldKind::Pause => "pause",
                    HoldKind::Drain => "drain",
                    HoldKind::Shrink => "shrink",
                    HoldKind::Busy => "busy",
                })
                .collect::<Vec<_>>()
                .join(","),
        };
        write!(
            out,
            "balance {} build slots {}/{} queue {} ({queue_kind}) load {load} pressure {pressure} lanes {}/{} hold {hold} last ",
            self.machine.id,
            known(self.build.used),
            known(self.build.total),
            known(self.queue.waiting),
            known(self.lanes.running),
            known(self.lanes.cap),
        )?;
        match &self.last_placement {
            None => out.write_str("-"),
            Some(last) => {
                let outcome = match last.outcome {
                    Outcome::Taken => "taken",
                    Outcome::Refused => "refused",
                    Outcome::Waiting => "waiting",
                };
                write!(out, "{outcome}: {} at {}", last.reason, last.at)
            }
        }?;
        match self.sampled_ago {
            None => out.write_str(" sampled -"),
            Some(ago) => write!(out, " sampled {ago}s ago"),
        }
    }
}
