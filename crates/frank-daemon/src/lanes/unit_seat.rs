//! The seat a pool unit runs as: the role its brief's playbook maps to in `lanes.playbookRoles`.

use std::path::Path;

use frank_loader::playbook_roles::{self, Shape};
use frank_loader::workflow_check;
use frank_settings::lanes::LanesSettings;

use super::refill::brief_path;

/// A pending unit's brief text and the seat it runs as: the brief must read, then its seat resolve.
/// `log` says whether the routing lines (`NO-ROLE`, `SHAPE-FALLBACK`) are printed; the refill guard
/// asks every tick and passes `false`, the launch passes `true`.
pub(super) fn brief_and_seat(
    lanes: &LanesSettings,
    store_dir: &Path,
    brief: &str,
    log: bool,
) -> Result<(String, String), String> {
    let text = read_brief(store_dir, brief)?;
    let seat = unit_seat(lanes, &text, log)?;
    Ok((text, seat))
}

fn read_brief(store_dir: &Path, brief: &str) -> Result<String, String> {
    let path = brief_path(store_dir, brief).ok_or_else(|| format!("no brief file at {brief}"))?;
    std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))
}

/// The seat a pending unit runs as. With `lanes.playbookRoles` set, the role its brief's playbook
/// maps to in that table. A playbook the table has no entry for logs `NO-ROLE` and runs as the
/// table's `[defaults] role`, or as `lanes.refillSeat` when the table names none. A brief asking
/// for the lead shape of a playbook the table gives the Frank unit shape logs `SHAPE-FALLBACK` and runs
/// on the table's `[defaults] role`, or `lanes.refillSeat` when the table names none.
pub(super) fn unit_seat(lanes: &LanesSettings, brief: &str, log: bool) -> Result<String, String> {
    if lanes.playbook_roles.is_empty() {
        return Ok(lanes.refill_seat.clone());
    }
    let table = Path::new(&lanes.playbook_roles);
    let Some(named) = workflow_check::playbook_named(brief) else {
        if log {
            eprintln!("frank-daemon: refill: NO-ROLE none");
        }
        return Ok(lanes.refill_seat.clone());
    };
    let (role, shape) =
        match playbook_roles::role_for(table, named).map_err(|error| format!("{error:#}"))? {
            Some(entry) => (entry.role, entry.shape),
            None => {
                if log {
                    eprintln!("frank-daemon: refill: NO-ROLE {named}");
                }
                match playbook_roles::default_role(table).map_err(|error| format!("{error:#}"))? {
                    Some(role) => (role, Shape::Unit),
                    None => return Ok(lanes.refill_seat.clone()),
                }
            }
        };
    if shape == Shape::Unit && playbook_roles::requested_shape(brief) == Some(Shape::Lead) {
        let fallback = playbook_roles::default_role(table)
            .map_err(|error| format!("{error:#}"))?
            .unwrap_or_else(|| lanes.refill_seat.clone());
        if log {
            eprintln!("frank-daemon: refill: SHAPE-FALLBACK {named} {fallback}");
        }
        return Ok(fallback);
    }
    Ok(role)
}

