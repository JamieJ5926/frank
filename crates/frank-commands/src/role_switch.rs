//! `frank role on|off <name>` and the on/off state `frank role list` prints. An agent type is a seat;
//! a seat with an `offer` header is offered only while its name, or `*`, is in the global
//! `enabledAgents`. The write is the settings writer `frank provider on|off` uses.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use frank_loader::{Offer, Seat, Seats, Spawns};
use frank_runtime::generation;
use frank_runtime::runtime::setup::Setup;
use frank_settings::Origin;
use frank_settings::factory::FactorySettings;

const ENABLED: &str = "enabledAgents";

/// `frank role on <name>`: switches the agent type on, with the helpers it starts. The helpers are
/// switched on even when the type is always on or already on. Returns the line it prints.
pub fn on(name: &str, trust_override: Option<bool>) -> Result<String> {
    let setup = Setup::load(trust_override)?;
    refuse_lane(&setup)?;
    refuse_shadowed(&setup)?;
    let seats = load_seats(&setup)?;
    let Some(seat) = seats.seats.iter().find(|seat| seat.name == name) else {
        return Err(unknown(name, &seats));
    };
    let mut enabled = setup.global_only.settings.enabled_agents.clone();
    // An explicit `on` writes the name even when the factory already offers the seat, so the seat
    // stays on after `factory off`.
    let was_off = seat.offer != Offer::Always && !named(&enabled, name);
    if was_off {
        enabled.push(name.to_owned());
    }
    let helpers = helpers(&seats, seat, &mut enabled);
    let state = if seat.offer == Offer::Always {
        "always on"
    } else if was_off {
        "on"
    } else {
        "already on"
    };
    if !was_off && helpers.is_empty() {
        return Ok(format!("agent type {name}: {state}"));
    }
    write(&setup, &enabled)?;
    if helpers.is_empty() {
        Ok(format!("agent type {name}: {state}"))
    } else {
        Ok(format!(
            "agent type {name}: {state}, with the helpers it starts: {}",
            helpers.join(", ")
        ))
    }
}

/// `frank role off <name>`: removes the name from `enabledAgents`. Returns the line it prints.
pub fn off(name: &str, trust_override: Option<bool>) -> Result<String> {
    let setup = Setup::load(trust_override)?;
    refuse_lane(&setup)?;
    refuse_shadowed(&setup)?;
    let seats = load_seats(&setup)?;
    if seats
        .seats
        .iter()
        .any(|seat| seat.name == name && seat.offer == Offer::Always)
    {
        bail!(
            "agent type {name} is always on: its agent.md has no offer header, so frank role off cannot switch it off"
        );
    }
    let enabled = &setup.global_only.settings.enabled_agents;
    if !seats.seats.iter().any(|seat| seat.name == name) && !enabled.iter().any(|entry| entry == name) {
        return Err(unknown(name, &seats));
    }
    if enabled.iter().any(|entry| entry == "*") {
        bail!(
            "enabledAgents in {} holds *, which switches on every agent type; edit enabledAgents there instead",
            setup.global_file.display()
        );
    }
    let factory = setup.loaded.settings.get::<FactorySettings>().enabled;
    let is_factory = seats
        .seats
        .iter()
        .any(|seat| seat.name == name && seat.offer == Offer::Factory);
    if !enabled.iter().any(|entry| entry == name) {
        if factory && is_factory {
            return Ok(format!(
                "agent type {name}: on while the factory is on; run frank factory off to switch it off"
            ));
        }
        return Ok(format!("agent type {name}: already off"));
    }
    let next: Vec<String> = enabled.iter().filter(|entry| *entry != name).cloned().collect();
    write(&setup, &next)?;
    if factory && is_factory {
        return Ok(format!(
            "agent type {name}: off in enabledAgents, but on while the factory is on; run frank factory off to switch it off"
        ));
    }
    Ok(format!("agent type {name}: off"))
}

/// Each loaded agent type, `true` when the run offers it: the on/off state `frank role list` prints.
pub fn offered_states(setup: &Setup) -> Result<BTreeMap<String, bool>> {
    let enabled = &setup.loaded.settings.enabled_agents;
    let factory = setup.loaded.settings.get::<FactorySettings>().enabled;
    Ok(load_seats(setup)?
        .seats
        .iter()
        .map(|seat| (seat.name.clone(), seat.offered(enabled, factory)))
        .collect())
}

/// Whether `enabled` names `name` or `*`, so the switch already covers it.
fn named(enabled: &[String], name: &str) -> bool {
    enabled.iter().any(|entry| entry == "*" || entry == name)
}

/// The spawn helpers `root` starts that are not switched on yet, and the helpers those start in
/// turn, each named in `enabled`. An `Always` helper needs no name. Returns their names, sorted.
fn helpers(seats: &Seats, root: &Seat, enabled: &mut Vec<String>) -> Vec<String> {
    let mut added = Vec::new();
    let mut pending = vec![root];
    while let Some(seat) = pending.pop() {
        let Some(Spawns::Only(names)) = &seat.spawns else {
            continue;
        };
        for name in names {
            let Some(helper) = seats.seats.iter().find(|helper| helper.name == *name) else {
                continue;
            };
            if helper.offer == Offer::Always || named(enabled.as_slice(), &helper.name) {
                continue;
            }
            enabled.push(helper.name.clone());
            added.push(helper.name.clone());
            pending.push(helper);
        }
    }
    added.sort();
    added
}

/// The refusal for a name that is no agent type, listing the known ones. `on` and `off` share it.
fn unknown(name: &str, seats: &Seats) -> anyhow::Error {
    let known: Vec<&str> = seats.seats.iter().map(|seat| seat.name.as_str()).collect();
    anyhow::anyhow!(
        "unknown agent type {name}; known agent types: {}",
        known.join(", ")
    )
}

fn load_seats(setup: &Setup) -> Result<Seats> {
    Ok(Seats::load_with(
        &setup.role_roots(),
        &generation::plugin_agent_dirs(setup)?,
    ))
}

/// Writes `enabledAgents` to the global settings file, the only layer the switch names.
fn write(setup: &Setup, enabled: &[String]) -> Result<()> {
    let mut edit = frank_settings::Edit::new();
    edit.set_owned(ENABLED.to_owned(), enabled.to_vec());
    frank_settings::save_scope(&setup.global_file, &edit)
}

fn refuse_lane(setup: &Setup) -> Result<()> {
    frank_config::app::refuse_lane_live_write(
        frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV,
        &setup.app,
    )
}

/// Refuses when a profile or the `--config` overlay sets `enabledAgents`: that layer is laid over
/// the global file on every load, so the global write would not take effect.
fn refuse_shadowed(setup: &Setup) -> Result<()> {
    match setup.loaded.origin(ENABLED) {
        Some(Origin::Profile(profile)) => {
            let selected = setup.selected_profile();
            let file = selected
                .profile
                .settings
                .iter()
                .rev()
                .find(|patch| patch.profile == *profile && patch.table.contains_key(ENABLED))
                .map(|patch| patch.file.as_str())
                .filter(|file| !file.is_empty());
            match file {
                Some(file) => bail!(
                    "enabledAgents is set by profile {profile} ({file}); frank role on|off writes the global file, so edit that file instead"
                ),
                None => bail!(
                    "enabledAgents is set by profile {profile}; frank role on|off writes the global file, so edit that profile instead"
                ),
            }
        }
        Some(Origin::Overlay) => bail!(
            "enabledAgents is set by the --config overlay; frank role on|off writes the global file, so edit that file instead"
        ),
        Some(Origin::File(_)) | None => Ok(()),
    }
}
