//! Reads of the build-slot directory `tools/build-slot.sh` writes: the slots in use, the queued
//! tickets, the machines claims wait for memory on, and the local pool size.
//!
//! The caller says which pid is alive. An unreadable slot directory is an error; an entry that
//! vanishes or does not parse while being read is skipped.

use std::fs::{self, DirEntry};
use std::io;
use std::path::Path;

/// One claimed build slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotUse {
    pub slot: u32,
    /// The live process in the slot's `pid` file.
    pub pid: i32,
    /// The ssh host, the first word of the slot's `remote` file; `None` is a run on this machine.
    pub host: Option<String>,
    /// The slot's `holder` file, trimmed; empty when unreadable.
    pub holder: String,
}

/// One claim waiting for a machine's memory. It may hold no slot yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryWaiter {
    pub machine: String,
    pub holder: String,
}

/// One claim waiting in `queue/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    pub holder: String,
}

/// The numbered slot directories of `dir` whose `pid` file names a live process, by slot number.
pub fn live_slots(dir: &Path, alive: &dyn Fn(i32) -> bool) -> io::Result<Vec<SlotUse>> {
    let mut slots: Vec<SlotUse> = fs::read_dir(dir)?
        .flatten()
        .filter_map(|entry| {
            let slot: u32 = entry.file_name().to_str()?.parse().ok()?;
            let path = entry.path();
            let pid: i32 = fs::read_to_string(path.join("pid"))
                .ok()?
                .trim()
                .parse()
                .ok()?;
            if !alive(pid) {
                return None;
            }
            let host = fs::read_to_string(path.join("remote"))
                .ok()
                .and_then(|remote| remote.split_whitespace().next().map(str::to_owned));
            let holder = fs::read_to_string(path.join("holder"))
                .map(|holder| holder.trim().to_owned())
                .unwrap_or_default();
            Some(SlotUse {
                slot,
                pid,
                host,
                holder,
            })
        })
        .collect();
    slots.sort_by_key(|used| used.slot);
    Ok(slots)
}

/// The live tickets of `<dir>/queue`, in name order. A name ends `<epoch-ns>-<pid>`, after a
/// priority prefix (`0-0skip` for a skip ticket) or none. A ticket with the execute bit still waits.
pub fn live_tickets(dir: &Path, alive: &dyn Fn(i32) -> bool) -> io::Result<Vec<Ticket>> {
    let mut entries = records(dir, "queue")?;
    entries.sort_by_key(DirEntry::file_name);
    Ok(entries
        .into_iter()
        .filter_map(|entry| {
            let name = entry.file_name();
            let mut parts = name.to_str()?.rsplit('-');
            let pid: i32 = parts.next()?.parse().ok()?;
            parts.next()?.parse::<u64>().ok()?;
            if !alive(pid) {
                return None;
            }
            let text = fs::read_to_string(entry.path()).ok()?;
            let holder = text.lines().next()?.trim().to_owned();
            Some(Ticket { holder })
        })
        .collect())
}

/// The machine and holder each live `<dir>/memwait/<pid>` record names, one per waiting claim.
pub fn memory_waiters(dir: &Path, alive: &dyn Fn(i32) -> bool) -> io::Result<Vec<MemoryWaiter>> {
    Ok(records(dir, "memwait")?
        .into_iter()
        .filter_map(|entry| {
            let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
            if !alive(pid) {
                return None;
            }
            let text = fs::read_to_string(entry.path()).ok()?;
            // The script's `read` takes only a newline-terminated record.
            let (line, _) = text.split_once('\n')?;
            // `<machine> <priority> <since> <holder> <kib>`
            let mut fields = line.split_ascii_whitespace();
            let machine = fields.next()?.to_owned();
            let holder = fields.nth(2)?.to_owned();
            Some(MemoryWaiter { machine, holder })
        })
        .collect())
}

/// The local pool size by the script's order: `<dir>/slots` when that file exists, else
/// `configured`, else `cores`. A file the script would refuse (not a whole number of at most 9
/// digits, at least 1) leaves the size unknown, as no claim runs under it.
pub fn local_total(dir: &Path, configured: Option<usize>, cores: Option<usize>) -> Option<usize> {
    match fs::read_to_string(dir.join("slots")) {
        Ok(text) => {
            let digits = text.trim_end_matches('\n');
            if digits.len() > 9 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            digits.parse().ok().filter(|&slots| slots >= 1)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => configured.or(cores),
        Err(_) => None,
    }
}

/// The entries of `<dir>/<sub>`; none when only the subdirectory is missing.
fn records(dir: &Path, sub: &str) -> io::Result<Vec<DirEntry>> {
    match fs::read_dir(dir.join(sub)) {
        Ok(entries) => Ok(entries.flatten().collect()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::read_dir(dir)?;
            Ok(Vec::new())
        }
        Err(error) => Err(error),
    }
}
