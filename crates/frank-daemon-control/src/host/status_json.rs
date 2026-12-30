//! The JSON shapes of `frank host status --json`: the daemon's status, the machines with their
//! load and disk, and the `balance` object: one [`BalanceRow`] per balance machine, with the
//! balancer's last sample and live hold, and the live memory claims on the gate slot directory.
//! The `machines` array lists the `local` machine first, then
//! each configured `[machines.<name>]` row.

use std::path::Path;
use std::time::Duration;

use frank_loadbalance::memory::Claim;
use frank_loadbalance::shape::Machine;
use frank_machine::machine::Sampler;
use frank_rpc::peers::PeerLoad;
use frank_rpc::protocol::DaemonStatus;
use frank_settings::remote::LOCAL;
use serde::Serialize;

use super::balance_row::BalanceRow;
use super::{Disk, Located};

/// This machine's load for the `local` row, from the host sampler the daemon's Devices tab runs,
/// on the blocking pool so the status call never waits on a host read.
pub(super) async fn local_load() -> PeerLoad {
    let sampled = tokio::task::spawn_blocking(|| {
        let mut sampler = Sampler::new(String::new(), Duration::MAX);
        sampler.sample_both().1
    })
    .await;
    match sampled {
        Ok(info) => PeerLoad::from_host(LOCAL, &info),
        Err(error) => PeerLoad::unreachable(LOCAL, format!("local sampler failed: {error}")),
    }
}

/// A balance entry's `build_slot` capacity, or `None` when it has no such resource.
pub(super) fn build_slot_capacity(machine: &Machine) -> Option<u32> {
    machine
        .resources
        .iter()
        .find(|resource| matches!(resource.kind, frank_loadbalance::shape::ResourceKind::BuildSlot))
        .map(|resource| u32::try_from(resource.capacity).unwrap_or(0))
}

/// The `build_slot` capacity of the balance entry named `id`, or `None` when it has none.
pub(super) fn build_slots_of(balance: &[Machine], id: &str) -> Option<u32> {
    balance
        .iter()
        .find(|row| row.id == id)
        .and_then(build_slot_capacity)
}

/// Peer lane cap in `machines.<name>.slots` of the JSON status: the effective lane cap its
/// `BalanceRow` computed from the machine's balance state, or `configured` without one.
pub(super) fn effective_machine_lane_cap(rows: &[BalanceRow], name: &str, configured: u32) -> u32 {
    rows.iter()
        .find(|row| row.machine.id == name)
        .and_then(|row| row.lanes.cap)
        .and_then(|cap| u32::try_from(cap).ok())
        .unwrap_or(configured)
}

/// The local machine's gate slot count: the capacity `balance_machines` gives its `local` entry
/// from the device roster, or 0 when the roster names no `local` row.
pub(super) fn local_slots(located: &Located) -> u32 {
    build_slots_of(&located.balance, LOCAL).unwrap_or(0)
}

/// The `local` row of `machines`, in the same shape as a peer row. Its daemon, approval mode and
/// anthropic accounts are this machine's own; credentials, repo mapping and disk are peer probes
/// and are not probed for the local machine.
pub(super) fn local_machine<'a>(
    load: &'a PeerLoad,
    slots: u32,
    daemon: Option<&'a DaemonStatus>,
    here_accounts: &'a [String],
) -> MachineJson<'a> {
    let (daemon_text, approval_mode) = match daemon {
        Some(status) => (
            local_daemon_text(status),
            status.approval_mode.map(|mode| mode.as_str()),
        ),
        None => ("daemon not answering".to_owned(), None),
    };
    MachineJson {
        ssh: "",
        slots,
        build_slots: None,
        load,
        daemon: daemon_text,
        credentials: "credentials not probed: local machine".to_owned(),
        approval_mode,
        anthropic_accounts: here_accounts,
        repo: None,
        disk: DiskJson {
            disk: None,
            error: Some("not probed for the local machine"),
        },
    }
}

/// The local daemon's text, worded as `PeerDaemon::text` words an answering peer.
fn local_daemon_text(status: &DaemonStatus) -> String {
    if status.missing_tools.is_empty() {
        format!("daemon answering (build {})", status.build)
    } else if frank_rpc::peer_tools::tools_unprobed(&status.missing_tools) {
        format!(
            "daemon answering (build {}); still checking its tools, try again in a moment",
            status.build
        )
    } else {
        format!(
            "daemon answering (build {}); its own PATH lacks {}",
            status.build,
            status.missing_tools.join(", ")
        )
    }
}

#[derive(Serialize)]
pub(super) struct StatusJson<'a> {
    #[serde(flatten)]
    pub(super) daemon: Option<&'a DaemonStatus>,
    pub(super) machines: Vec<MachineJson<'a>>,
    pub(super) balance: BalanceJson,
}

#[derive(Serialize)]
pub(super) struct BalanceJson {
    /// The newest sample over `machines`, so a reader sees whether the balancer loop still runs.
    sampled_at: Option<u64>,
    machines: Vec<BalanceRow>,
    claims: Vec<Claim>,
}

impl BalanceJson {
    /// `rows` with their newest sample time and the live memory claims of the gate slot directory.
    pub(super) fn new(rows: Vec<BalanceRow>, slot_dir: Option<&Path>) -> Self {
        Self {
            sampled_at: rows
                .iter()
                .filter_map(|row| row.sample.as_ref())
                .map(|sample| sample.at_unix)
                .max(),
            machines: rows,
            claims: slot_dir
                .map(|dir| frank_loadbalance::memory::live_claims(dir, None, None))
                .unwrap_or_default(),
        }
    }
}

#[derive(Serialize)]
pub(super) struct MachineJson<'a> {
    pub(super) ssh: &'a str,
    /// The machine's effective lane cap (`machines.<name>.slots` after live inference claims).
    pub(super) slots: u32,
    /// The machine's enforced build slot limit, absent on the local row.
    #[serde(rename = "buildSlots", skip_serializing_if = "Option::is_none")]
    pub(super) build_slots: Option<u32>,
    #[serde(flatten)]
    pub(super) load: &'a PeerLoad,
    pub(super) daemon: String,
    pub(super) credentials: String,
    #[serde(rename = "approvalMode", skip_serializing_if = "Option::is_none")]
    pub(super) approval_mode: Option<&'a str>,
    #[serde(rename = "anthropicAccounts")]
    pub(super) anthropic_accounts: &'a [String],
    #[serde(rename = "repo", skip_serializing_if = "Option::is_none")]
    pub(super) repo: Option<&'a str>,
    pub(super) disk: DiskJson<'a>,
}

#[derive(Serialize)]
pub(super) struct DiskJson<'a> {
    #[serde(flatten)]
    pub(super) disk: Option<&'a Disk>,
    pub(super) error: Option<&'a str>,
}
