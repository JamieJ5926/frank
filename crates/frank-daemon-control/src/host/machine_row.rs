//! The one-line status row `frank host status` prints for one machine.

use frank_loadbalance::shape::MachineState;
use frank_rpc::peers::{PeerLoad, Reachability};
use frank_settings::remote::Machine;

use super::status_json::build_slot_capacity;

/// One status row: the machine, then either its load or why it did not answer.
pub(super) fn machine_row(
    machine: &Machine,
    load: &PeerLoad,
    forward: &str,
    balance: Option<&frank_loadbalance::shape::Machine>,
    slots: u32,
) -> String {
    let mut head = format!(
        "machine {} ssh {} lane slots {}",
        machine.name, machine.ssh, slots
    );
    if let Some(slots) = balance.and_then(build_slot_capacity) {
        head.push_str(&format!(" build slots {slots}"));
    }
    head.push_str(&format!(" forward {forward}"));
    if balance.is_some_and(|row| row.state == MachineState::Draining) {
        head.push_str(" draining");
    }
    match &load.reachable {
        Reachability::Reachable => format!(
            "{head} reachable cpu {} mem {} gpu {}",
            figure(load.cpu, |cpu| format!("{cpu:.2}/core")),
            figure(load.mem, percent),
            figure(load.gpu, percent),
        ),
        Reachability::Unreachable { error } => format!("{head} unreachable: {error}"),
    }
}

fn figure(value: Option<f64>, show: impl Fn(f64) -> String) -> String {
    value.map_or_else(|| "-".to_owned(), show)
}

fn percent(share: f64) -> String {
    format!("{:.0}%", share * 100.0)
}
