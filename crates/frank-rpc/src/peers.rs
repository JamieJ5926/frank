//! What a root session knows about the machines it may host lanes on: whether each answers and how
//! loaded it is, and which one a placement picks.
//!
//! A `PeerLoad` is one machine's report. `Reachability` says whether the report is real: an
//! unreachable machine carries its error and no numbers, never zeros. The local machine reports
//! as the peer named `local`. A machine with the lowest `priority` comes first; this daemon decides
//! which machine that is.
//!
//! Source: old Frank `crates/frank_daemon/src/peers.rs` (`LoadReport`, `choose_peer`: fewest
//! running sessions, then lowest cpu, the local peer first) and `place.rs` (an unanswering peer is
//! never picked). The load numbers come from the Devices tab's one-shot ssh poll
//! (`frank-machine` `machine::remote`), not from a daemon connection.

use frank_panel_wire::HostInfo;
use serde::Serialize;

/// Whether a machine answered the load probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum Reachability {
    Reachable,
    Unreachable { error: String },
}

/// One machine's load. `cpu` is the one-minute load average per core (`1.0` means every core is
/// busy), `mem` the share of RAM in use from 0 to 1, `gpu` the busiest GPU's utilisation from 0
/// to 1. A figure the probe could not read is `None`. `lanes_running` is `None` until a daemon
/// connection reports it: the ssh poll cannot see lanes.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerLoad {
    pub machine: String,
    /// The `priority` of the machine's `[machines.<name>]` row, lower chosen first. A caller that
    /// does not set it leaves 0.
    #[serde(skip)]
    pub priority: u32,
    #[serde(flatten)]
    pub reachable: Reachability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lanes_running: Option<u32>,
    /// The build slots the machine's gate reports busy (`HostInfo.gate_slots_used`). `None` when the
    /// poll frame does not carry the gate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy_slots: Option<u32>,
    /// `HostInfo.cpu_pressure`. Skipped so the `machines[]` rows keep their keys.
    #[serde(skip)]
    pub cpu_pressure: Option<f64>,
}

impl PeerLoad {
    /// A machine that did not answer, with the reason.
    pub fn unreachable(machine: &str, error: String) -> Self {
        Self {
            machine: machine.to_owned(),
            priority: 0,
            reachable: Reachability::Unreachable { error },
            cpu: None,
            mem: None,
            gpu: None,
            lanes_running: None,
            busy_slots: None,
            cpu_pressure: None,
        }
    }

    /// A machine that answered, with the load one poll frame carried.
    pub fn from_host(machine: &str, info: &HostInfo) -> Self {
        let cpu = info
            .load_one
            .zip(info.cores.filter(|cores| *cores > 0))
            .map(|(load, cores)| load / f64::from(cores));
        let mem = info
            .ram_used_bytes
            .zip(info.ram_total_bytes.filter(|total| *total > 0))
            .map(|(used, total)| used as f64 / total as f64);
        let gpu = info
            .gpus
            .iter()
            .filter_map(|gpu| gpu.util_percent)
            .max()
            .map(|percent| f64::from(percent) / 100.0);
        Self {
            machine: machine.to_owned(),
            priority: 0,
            reachable: Reachability::Reachable,
            cpu,
            mem,
            gpu,
            lanes_running: None,
            busy_slots: info.gate_slots_used,
            cpu_pressure: info.cpu_pressure,
        }
    }
}

