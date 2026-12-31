//! The processes a lane owns: those whose environment carries its `LANE_PROCESS_OWNER=<lane>@<scope>`
//! mark, or both its `FRANK_LANE_OWNER=<lane>` marker and its daemon scope's
//! `FRANK_LANE_SCOPE=<scope>` marker, or that hold its scoped owner token, and every descendant of
//! those, which may have re-owned their own token.
//!
//! Each found pid is SIGSTOPped at once and the table rescanned until a pass freezes no new pid. A
//! nested daemon that is still running can fork a job shell between snapshot and signal; once the
//! daemon dies, that shell is reparented to pid 1 and no longer reachable by ppid closure.
//!
//! The sweeping process and its ancestors are never signalled, even when they carry the markers.
//! The sweeping process also pulls in no descendants by closure; ancestors still do.
//!
//! A released group (a `persist` service) is never signalled, nor is anything it started that is
//! still its descendant in the snapshot, though each holds the lane's marker or token.
//!
//! On Linux the first pass reads the process table once for every sweep of the same daemon scope
//! that is running at the same time ([`shared_scan`]): reading every process's environment and
//! descriptors once per lane made a burst of lanes ending at once read the whole of `/proc` once
//! per lane.

use std::collections::{HashMap, HashSet, VecDeque};

use super::{lane_rule, process_alive, release, Rule, Stopped};
use crate::process_table::ProcEntry;

/// One pass over `table`: the processes that match the lane directly (`direct`, with their rule)
/// and every descendant of those are frozen with SIGSTOP, except the sweeping process and its
/// ancestors and the released groups. Returns whether it froze any pid not frozen by an earlier
/// pass; `seen` keeps the pids frozen so far, and a direct rule replaces a descendant rule there.
fn sweep_pass(
    table: &[ProcEntry],
    direct: Vec<(usize, Rule)>,
    me: i32,
    seen: &mut HashMap<i32, usize>,
    stopped: &mut Vec<Stopped>,
) -> bool {
    let mut children: HashMap<i32, Vec<usize>> = HashMap::new();
    for (index, entry) in table.iter().enumerate() {
        children.entry(entry.ppid).or_default().push(index);
    }
    let mut ancestors: Vec<i32> = Vec::new();
    let mut pid = me;
    while let Some(entry) = table.iter().find(|entry| entry.pid == pid) {
        pid = entry.ppid;
        if pid == me || ancestors.contains(&pid) {
            break;
        }
        ancestors.push(pid);
    }
    let mut found: Vec<(usize, Rule)> = Vec::new();
    let mut found_index: HashMap<i32, usize> = HashMap::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    for (index, rule) in direct {
        let entry = &table[index];
        if entry.pid == me || found_index.contains_key(&entry.pid) {
            continue;
        }
        found_index.insert(entry.pid, found.len());
        found.push((index, rule));
        queue.push_back(index);
    }
    while let Some(index) = queue.pop_front() {
        let Some(kids) = children.get(&table[index].pid) else { continue };
        for &kid in kids {
            let child = &table[kid];
            if child.pid == me || found_index.contains_key(&child.pid) {
                continue;
            }
            found_index.insert(child.pid, found.len());
            found.push((kid, Rule::Descendant));
            queue.push_back(kid);
        }
    }
    let mut spared: HashSet<i32> = HashSet::new();
    {
        let released = release::released();
        queue.extend((0..table.len()).filter(|&index| released.contains(&table[index].pgid)));
    }
    while let Some(index) = queue.pop_front() {
        if spared.insert(table[index].pid) {
            queue.extend(children.get(&table[index].pid).into_iter().flatten());
        }
    }
    let mut froze = false;
    for (index, rule) in found {
        let entry = &table[index];
        if ancestors.contains(&entry.pid) || spared.contains(&entry.pid) {
            continue;
        }
        if let Some(&slot) = seen.get(&entry.pid) {
            if !matches!(rule, Rule::Descendant) {
                stopped[slot].rule = rule;
            }
            continue;
        }
        // SAFETY: kill sends a signal to one pid and reads no memory.
        unsafe {
            libc::kill(entry.pid, libc::SIGSTOP);
        }
        seen.insert(entry.pid, stopped.len());
        stopped.push(Stopped { pid: entry.pid, ppid: entry.ppid, pgid: entry.pgid, rule });
        froze = true;
    }
    froze
}

/// The live processes of one daemon `scope` in one table read, each matched directly to the lanes
/// of that scope it belongs to.
#[cfg(target_os = "linux")]
struct ScopeScan {
    table: Vec<ProcEntry>,
    /// Lane id to its direct matches: the index in `table` and the rule that matched it.
    direct: HashMap<String, Vec<(usize, Rule)>>,
    /// Whether the listing named the sweeping process.
    complete: bool,
}

/// One table read for `scope`: every live process's environment and open descriptors are read
/// once, and each lane in the scope is matched from the markers or the owner token found there.
/// A process marked for a lane is that lane's `Rule::EnvMarker`; one holding only the lane's token
/// in `<scope>/frank-lane-owners` is that lane's `Rule::OwnerToken`.
#[cfg(target_os = "linux")]
fn scan_scope(scope: &str) -> ScopeScan {
    let me = std::process::id() as i32;
    let full = crate::process_table::process_table();
    let complete = full.iter().any(|entry| entry.pid == me);
    let table: Vec<ProcEntry> = full.into_iter().filter(|entry| process_alive(entry.pid)).collect();
    let scope_marker = format!("{}={scope}", super::LANE_SCOPE_MARKER);
    let owner_prefix = format!("{}=", super::LANE_OWNER_MARKER);
    let process_prefix = format!("{}=", super::LANE_PROCESS_MARKER);
    let token_dir = std::path::Path::new(scope).join(super::OWNER_DIR);
    let mut direct: HashMap<String, Vec<(usize, Rule)>> = HashMap::new();
    for (index, entry) in table.iter().enumerate() {
        let pid = entry.pid;
        let mut env_lanes: HashSet<String> = HashSet::new();
        if let Ok(bytes) = super::proc_file(pid, "environ") {
            let mut scope_ok = false;
            let mut owners: Vec<&[u8]> = Vec::new();
            for item in bytes.split(|&b| b == 0) {
                if item == scope_marker.as_bytes() {
                    scope_ok = true;
                } else if let Some(rest) = item.strip_prefix(owner_prefix.as_bytes()) {
                    owners.push(rest);
                } else if let Some(rest) = item.strip_prefix(process_prefix.as_bytes())
                    && let Some(at) = rest.iter().position(|&b| b == b'@')
                    && &rest[at + 1..] == scope.as_bytes()
                    && let Ok(lane) = std::str::from_utf8(&rest[..at])
                    && !lane.is_empty()
                {
                    env_lanes.insert(lane.to_owned());
                }
            }
            if scope_ok {
                for owner in owners {
                    if let Ok(lane) = std::str::from_utf8(owner)
                        && !lane.is_empty()
                    {
                        env_lanes.insert(lane.to_owned());
                    }
                }
            }
        }
        let mut token_lanes: HashSet<String> = HashSet::new();
        if let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) {
            for fd in fds.flatten() {
                let Ok(target) = std::fs::read_link(fd.path()) else { continue };
                let Ok(rest) = target.strip_prefix(&token_dir) else { continue };
                let mut parts = rest.components();
                if let (Some(std::path::Component::Normal(lane)), None) = (parts.next(), parts.next())
                    && let Some(lane) = lane.to_str()
                    && !lane.is_empty()
                {
                    token_lanes.insert(lane.to_owned());
                }
            }
        }
        for lane in env_lanes {
            direct.entry(lane).or_default().push((index, Rule::EnvMarker));
        }
        for lane in token_lanes {
            if !direct.get(&lane).is_some_and(|found| found.iter().any(|&(i, _)| i == index)) {
                direct.entry(lane).or_default().push((index, Rule::OwnerToken));
            }
        }
    }
    ScopeScan { table, direct, complete }
}

/// The scope scan shared by the sweeps of `scope` running at the same time. A caller that arrives
/// while a scan is running waits for the next scan instead of sharing the one in flight, so the
/// table it reads was listed after it arrived and holds every process it could race. `None` when
/// that next scan could not be taken.
#[cfg(target_os = "linux")]
fn shared_scan(scope: &str) -> Option<std::sync::Arc<ScopeScan>> {
    use std::sync::{Arc, Mutex, OnceLock, PoisonError};
    #[derive(Default)]
    struct Pending {
        // True when promoted to active; false when the preceding scan failed.
        ready: OnceLock<bool>,
        result: OnceLock<Option<Arc<ScopeScan>>>,
    }
    #[derive(Default)]
    struct InFlight {
        active: bool,
        pending: Option<Arc<Pending>>,
    }
    static IN_FLIGHT: Mutex<std::collections::BTreeMap<String, InFlight>> = Mutex::new(std::collections::BTreeMap::new());
    let pending = {
        let mut state = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = state.entry(scope.to_owned()).or_default();
        if slot.active {
            Some(Arc::clone(slot.pending.get_or_insert_with(Arc::default)))
        } else {
            slot.active = true;
            None
        }
    };
    let run = || -> Option<Arc<ScopeScan>> {
        let result = Some(Arc::new(scan_scope(scope)));
        let mut state = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = state.entry(scope.to_owned()).or_default();
        // Close this batch to new arrivals before any of its callers can start the next scan.
        let pending = slot.pending.take();
        slot.active = pending.is_some() && result.is_some();
        if let Some(pending) = pending {
            let _ = pending.ready.set(slot.active);
        }
        result
    };
    if let Some(pending) = pending {
        if !*pending.ready.wait() {
            return None;
        }
        let scan = &pending.result;
        scan.get_or_init(run).clone()
    } else {
        run()
    }
}

/// Freezes (SIGSTOP) every live process of `lane` in the daemon `scope`: one matching
/// `process_marker` (`LANE_PROCESS_OWNER=<lane>@<scope>`), or `marker` (`FRANK_LANE_OWNER=<lane>`)
/// and `scope_marker` (`FRANK_LANE_SCOPE=<scope>`), or `token`, and every descendant of those.
/// The first pass on Linux comes from the scope scan shared by concurrent sweeps; a lane that froze
/// something then rescans the fresh process table itself until a pass freezes no new pid.
/// Returns the frozen processes, all left SIGSTOPped for the caller; direct matches keep their
/// direct rule over `Rule::Descendant`. The completeness flag is true only if every listing included
/// the sweeping process; a listing without it is not proof that no lane processes remain.
pub(super) fn collect(
    scope: &str,
    lane: &str,
    marker: &str,
    scope_marker: &str,
    process_marker: &str,
    token: &std::path::Path,
) -> (Vec<Stopped>, bool) {
    let me = std::process::id() as i32;
    let mut stopped: Vec<Stopped> = Vec::new();
    let mut seen: HashMap<i32, usize> = HashMap::new();
    let mut complete = true;
    #[cfg(not(target_os = "linux"))]
    let _ = (scope, lane);
    #[cfg(target_os = "linux")]
    if let Some(scan) = shared_scan(scope) {
        complete &= scan.complete;
        let direct = scan.direct.get(lane).cloned().unwrap_or_default();
        if !sweep_pass(&scan.table, direct, me, &mut seen, &mut stopped) {
            return (stopped, complete);
        }
    }
    for _ in 0..32 {
        // On Linux a shared scan already made the first pass; the passes here are the rescan after
        // it froze a pid, or every pass where no scan is shared.
        let table = crate::process_table::process_table();
        let saw_self = table.iter().any(|e| e.pid == me);
        complete &= saw_self;
        let table: Vec<ProcEntry> = table
            .into_iter()
            .filter(|entry| process_alive(entry.pid))
            .collect();
        let mut direct: Vec<(usize, Rule)> = Vec::new();
        for (index, entry) in table.iter().enumerate() {
            if entry.pid == me {
                continue;
            }
            if let Some(rule) = lane_rule(
                entry.pid,
                marker.as_bytes(),
                scope_marker.as_bytes(),
                process_marker.as_bytes(),
                token,
            ) {
                direct.push((index, rule));
            }
        }
        if !sweep_pass(&table, direct, me, &mut seen, &mut stopped) {
            break;
        }
    }
    (stopped, complete)
}
