//! A running process's lease on the install generation it runs from. A lease is a file
//! `.lease-<pid>-<start>` inside the generation directory, holding `<pid> <start>`. A dead pid, or a
//! start time its pid no longer matches, is stale, so removal on clean exit is not required. An
//! install's prune keeps every generation a live lease names.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The name prefix of a lease file inside a generation directory.
pub const LEASE_PREFIX: &str = ".lease-";

/// Writes this process's lease into `dir`, the generation it runs from, and removes this pid's
/// leases from its sibling generations under `generations`. An exec reload keeps the pid but runs
/// from a new generation, so this process's lease in the generation it no longer runs from would
/// read alive forever. Other processes' leases are theirs to leave. Returns the lease's path.
pub fn lease_in(dir: &Path, generations: &Path) -> Result<PathBuf> {
    let pid = std::process::id();
    let started = frank_proc::process_groups::start_time(pid as i32);
    let mut name = format!("{LEASE_PREFIX}{pid}");
    if let Some(started) = started {
        name.push_str(&format!("-{started}"));
    }
    if let Ok(entries) = fs::read_dir(generations) {
        let own = format!("{LEASE_PREFIX}{pid}");
        let own_more = format!("{own}-");
        for entry in entries.flatten() {
            let generation = entry.path();
            if generation == dir {
                continue;
            }
            if let Ok(leases) = fs::read_dir(&generation) {
                for lease in leases.flatten() {
                    let name = lease.file_name();
                    let name = name.to_string_lossy();
                    if name == own || name.starts_with(&own_more) {
                        let _ = fs::remove_file(lease.path());
                    }
                }
            }
        }
    }
    let path = dir.join(name);
    let text = match started {
        Some(started) => format!("{pid} {started}\n"),
        None => format!("{pid}\n"),
    };
    fs::write(&path, &text).with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

/// Whether generation `dir` holds a lease naming a live process. The pid comes from the lease
/// file's contents, falling back to its name; a recorded start time must still match, so a
/// recycled pid does not lease a generation it never ran (as `update_cmd::probe_alive` guards).
pub fn leased(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry.file_name().to_string_lossy().starts_with(LEASE_PREFIX) && alive(&entry.path())
    })
}

fn alive(path: &Path) -> bool {
    let Some((pid, started)) = pid_start(path) else {
        return false;
    };
    frank_proc::process_groups::process_alive(pid)
        && started.is_none_or(|started| frank_proc::process_groups::start_time(pid) == Some(started))
}

/// The pid and start time a lease names, from its contents or from its `.lease-<pid>-<start>` name.
fn pid_start(path: &Path) -> Option<(i32, Option<u64>)> {
    if let Ok(text) = fs::read_to_string(path) {
        let mut fields = text.split_whitespace();
        if let Some(pid) = fields.next().and_then(|field| field.parse().ok()) {
            return Some((pid, fields.next().and_then(|field| field.parse().ok())));
        }
    }
    let name = path.file_name()?.to_str()?;
    let mut fields = name.strip_prefix(LEASE_PREFIX)?.split('-');
    Some((
        fields.next()?.parse().ok()?,
        fields.next().and_then(|field| field.parse().ok()),
    ))
}
