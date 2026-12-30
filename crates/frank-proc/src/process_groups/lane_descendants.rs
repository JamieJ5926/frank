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

use std::collections::{HashMap, HashSet, VecDeque};

use super::{lane_rule, process_alive, release, Rule, Stopped};
use crate::process_table::ProcEntry;

/// Freezes (SIGSTOP) every live process matching `process_marker` (`LANE_PROCESS_OWNER=<lane>@<scope>`),
/// or `marker` (`FRANK_LANE_OWNER=<lane>`) and `scope_marker` (`FRANK_LANE_SCOPE=<scope>`), or `token`,
/// and every descendant of those.
/// Rescans the fresh process table until a pass freezes no new pid. Returns the frozen processes,
/// all left SIGSTOPped for the caller; direct matches keep their direct rule over
/// `Rule::Descendant`. The completeness flag is true only if every listing included the
/// sweeping process; a listing without it is not proof that no lane processes remain.
pub(super) fn collect(
    marker: &str,
    scope_marker: &str,
    process_marker: &str,
    token: &std::path::Path,
) -> (Vec<Stopped>, bool) {
    let mut stopped: Vec<Stopped> = Vec::new();
    let mut seen: HashMap<i32, usize> = HashMap::new();
    let me = std::process::id() as i32;
    let mut complete = true;
    for _ in 0..32 {
        let table = crate::process_table::process_table();
        let saw_self = table.iter().any(|e| e.pid == me);
        complete &= saw_self;
        let table: Vec<ProcEntry> = table
            .into_iter()
            .filter(|entry| process_alive(entry.pid))
            .collect();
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
                found_index.insert(entry.pid, found.len());
                found.push((index, rule));
                queue.push_back(index);
            }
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
        if !froze {
            break;
        }
    }
    (stopped, complete)
}
