use std::io;
use std::path::Path;

use frank_settings::Settings;
use frank_settings::balance::ModelServersSettings;
use frank_settings::build::BuildSettings;
use frank_settings::remote::{LOCAL, MachinesSettings};

/// The machines a load balancer places work on: `local` first, then each `[machines.<name>]` row in
/// roster order. Each carries one build-slot resource and the state its balance file records.
/// `local` gets the slot count the daemon gates it at, and has no resource when the device roster
/// names no `local` row; a machine row gets its effective build slot limit (`buildSlots`, else
/// `build.remote.slots`, lowered by live inference claims), not its lane cap. Each
/// `[balance.modelServers.<name>]` row then adds one model-share resource to the machine it names,
/// in row name order; a row that names no machine in
/// the list is an error.
pub(super) fn balance_machines(
    settings: &Settings,
    agent_dir: &Path,
) -> io::Result<Vec<frank_loadbalance::shape::Machine>> {
    use frank_loadbalance::shape::{MachineState, Resource, ResourceKind};
    let build_slot = |capacity: u64| Resource {
        kind: ResourceKind::BuildSlot,
        capacity,
    };
    let dir = agent_dir.join("data").join("balance");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let load_state = |id: &str| frank_loadbalance::state::load(&dir, id);
    let shape_state = |held: &frank_loadbalance::state::MachineState| {
        if held.drain.is_some() {
            MachineState::Draining
        } else {
            MachineState::Open
        }
    };
    let local_slots = frank_settings::devices::roster(settings, agent_dir)
        .ok()
        .and_then(|roster| {
            roster
                .devices()
                .iter()
                .find(|device| device.id == frank_settings::devices::LOCAL_ID)
                .map(|device| device.slots)
        });
    let local_held = load_state(LOCAL)?;
    let local = frank_loadbalance::shape::Machine {
        id: LOCAL.to_owned(),
        resources: local_slots
            .map(|slots| {
                build_slot(u64::from(frank_loadbalance::state::effective_build_slots(
                    frank_loadbalance::local::gate_capacity(slots),
                    &local_held,
                    now,
                )))
            })
            .into_iter()
            .collect(),
        state: shape_state(&local_held),
    };
    let build = settings.get::<BuildSettings>();
    let rows = settings
        .get::<MachinesSettings>()
        .list()
        .into_iter()
        .map(|machine| {
            let held = load_state(&machine.name)?;
            let slots = build.remote.slots_on(Some(&machine));
            Ok(frank_loadbalance::shape::Machine {
                id: machine.name,
                resources: vec![build_slot(u64::from(
                    frank_loadbalance::state::effective_build_slots(slots, &held, now),
                ))],
                state: shape_state(&held),
            })
        });
    let mut machines: Vec<frank_loadbalance::shape::Machine> = std::iter::once(Ok(local))
        .chain(rows)
        .collect::<io::Result<_>>()?;
    let servers = settings.get::<ModelServersSettings>();
    for (name, server) in servers.rows() {
        if !server.share.is_finite() || server.share <= 0.0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "balance.modelServers.{name}.share must be finite and above 0, got {}",
                    server.share
                ),
            ));
        }
        let Some(machine) = machines
            .iter_mut()
            .find(|machine| machine.id == server.machine)
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "balance.modelServers.{name} names machine `{}`, which is neither `{LOCAL}` nor a [machines.<name>] row",
                    server.machine
                ),
            ));
        };
        machine.resources.push(Resource {
            kind: ResourceKind::ModelShare {
                provider: server.provider.clone(),
                share: server.share,
            },
            capacity: (server.share * 1000.0).round() as u64,
        });
    }
    Ok(machines)
}
