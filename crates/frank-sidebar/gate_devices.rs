//! The device table: every host Frank may run gates or landings on, read from `devices.toml` (the
//! nearest-first lookup is `panel_assets::read_table`). Each row is validated once, in the table's own
//! order, and a bad row is named by its index and the file it came from.

use std::path::{Path, PathBuf};

use crate::panel_assets::{expand, read_table};

/// One `[[device]]` row, as far as the panel reads it: the name, the order hosts are tried in, the
/// aliases and roles (the landing lookup and the duplicate check) and the remote root the gate locks sit under.
#[derive(Debug, Clone, PartialEq)]
pub struct GateDevice {
    pub name: String,
    /// The device's place in the order Frank tries hosts, ascending: `1` is tried first.
    pub priority: u32,
    pub aliases: Vec<String>,
    /// What the device may do: `gate`, `landing`, `local`.
    pub roles: Vec<String>,
    pub remote_root: PathBuf,
}

/// The device table, ordered by `priority` ascending: the order Frank tries hosts in. Row order in the
/// file is not the mechanism. An empty table (or a file with no rows) is valid and means no devices.
pub fn gate_devices() -> Result<Vec<GateDevice>, String> {
    let (file, table) = read_table("devices.toml")?;
    let rows: &[toml::Value] = match table.get("device") {
        None => &[],
        Some(value) => value
            .as_array()
            .ok_or_else(|| format!("key \"device\" is not an array in {}", file.display()))?,
    };
    let mut devices = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        devices.push(parse_device(index, row, &file)?);
    }
    let mut seen: Vec<&str> = Vec::with_capacity(devices.len() * 2);
    for device in &devices {
        for name in std::iter::once(&device.name).chain(device.aliases.iter()) {
            if seen.contains(&name.as_str()) {
                return Err(format!(
                    "device name or alias \"{name}\" appears twice in {}",
                    file.display()
                ));
            }
            seen.push(name);
        }
    }
    devices.sort_by_key(|device| device.priority);
    for pair in devices.windows(2) {
        let (first, second) = (&pair[0], &pair[1]);
        if first.priority == second.priority {
            return Err(format!(
                "devices \"{}\" and \"{}\" share priority {} in {}",
                first.name,
                second.name,
                first.priority,
                file.display()
            ));
        }
    }
    Ok(devices)
}

/// The name of the device that holds the landing lease: the first priority-ordered row carrying the
/// `landing` role.
pub fn exclusive_host() -> Result<String, String> {
    gate_devices()?
        .into_iter()
        .find(|device| device.roles.iter().any(|role| role == "landing"))
        .map(|device| device.name)
        .ok_or_else(|| "device table declares no \"landing\" device".to_string())
}

fn parse_device(index: usize, row: &toml::Value, file: &Path) -> Result<GateDevice, String> {
    let invalid = |field: &str| format!("device[{index}].{field} missing or invalid in {}", file.display());
    let text = |field: &str| {
        row.get(field)
            .and_then(toml::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| invalid(field))
    };
    let name = text("name")?;
    // The fields below that no caller reads are still checked here, in the table's order, and not kept.
    text("os")?;
    let aliases = strings(row, "aliases", &invalid)?;
    let roles = strings(row, "roles", &invalid)?;
    if roles.is_empty() {
        return Err(invalid("roles"));
    }
    for role in &roles {
        if !matches!(role.as_str(), "gate" | "landing" | "local") {
            return Err(format!(
                "device[{index}].roles carries unknown role \"{role}\" in {}",
                file.display()
            ));
        }
    }
    let slots: u32 = integer(row, "slots").ok_or_else(|| invalid("slots"))?;
    let max_slots: u32 = integer(row, "max_slots").ok_or_else(|| invalid("max_slots"))?;
    if slots == 0 {
        return Err(format!("device[{index}].slots must be at least 1 in {}", file.display()));
    }
    if max_slots < slots {
        return Err(format!(
            "device[{index}].max_slots ({max_slots}) is below slots ({slots}) in {}",
            file.display()
        ));
    }
    let priority: u32 = integer(row, "priority").ok_or_else(|| invalid("priority"))?;
    if priority == 0 {
        return Err(format!(
            "device[{index}].priority must be at least 1 in {}",
            file.display()
        ));
    }
    let root = text("remote_root")?;
    text("slots_env")?;
    let remote_root = expand(&format!("device[{index}].remote_root"), &root)?;
    if let Some(value) = row.get("ssh_alias") {
        value
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| invalid("ssh_alias"))?;
    }
    integer::<u64>(row, "disk_floor_gib").ok_or_else(|| invalid("disk_floor_gib"))?;
    number(row, "max_load_per_core").ok_or_else(|| invalid("max_load_per_core"))?;
    integer::<u64>(row, "timeout_secs").ok_or_else(|| invalid("timeout_secs"))?;
    Ok(GateDevice {
        name,
        priority,
        aliases,
        roles,
        remote_root,
    })
}

fn strings(
    row: &toml::Value,
    field: &str,
    invalid: &dyn Fn(&str) -> String,
) -> Result<Vec<String>, String> {
    row.get(field)
        .and_then(toml::Value::as_array)
        .ok_or_else(|| invalid(field))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .ok_or_else(|| invalid(field))
        })
        .collect()
}

fn integer<T: TryFrom<i64>>(row: &toml::Value, field: &str) -> Option<T> {
    row.get(field)
        .and_then(toml::Value::as_integer)
        .and_then(|value| T::try_from(value).ok())
}

/// A float field that also accepts an integer spelling (`3` for `3.0`).
fn number(row: &toml::Value, field: &str) -> Option<f64> {
    let value = row.get(field)?;
    value
        .as_float()
        .or_else(|| value.as_integer().map(|integer| integer as f64))
        .filter(|number| number.is_finite() && *number > 0.0)
}
