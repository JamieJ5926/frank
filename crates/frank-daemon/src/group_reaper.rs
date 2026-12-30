//! Killing process groups whose Frank died.
//!
//! Every Frank run, and the daemon's own sessions, write `daemon.dir/groups/<pgid>` for each
//! process group they track (bash commands and jobs, hooks, LSP servers, supervised children),
//! holding the owner's pid and start time and the group leader's start time, and remove it when
//! the group ends. A Frank killed by SIGKILL or a crash cannot kill its groups, so its records
//! outlive it. An exec keeps the pid and start time but drops the guards that remove records, so
//! a live owner can leave records behind too.
//!
//! A live owner's record is deleted, never with a kill, once its leader is gone. A dead owner's
//! record is deleted, and its group is killed only when the leader still has the recorded start
//! time, which proves the group id was not reused. The job journals are read only once a record's
//! owner is dead, and a dead owner's group that a journal names is neither killed nor deleted,
//! since the next daemon may re-adopt its lane's job. A record that does not parse is deleted.
//!
//! Source: the daemon's process-group registry in `frank_proc::process_groups`, which writes the
//! records; the reap is new, from the fork-bomb forensics note's recommendation 3.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use frank_tools::jobs::{journal_pgids, waited_job_pgids};
use frank_proc::process_groups::{
    LeaderReap, Pgid, Record, drain_pending_leaders, reap_leader, register_pending_leader,
};
use frank_proc::process_table::process_table;

const REAP_GRACE_MS: u64 = 200;

/// How long a killed leader gets before the reap moves on. The record is deleted in the same
/// pass as the kill, so a leader that ignores the SIGKILL for longer than this registers pending
/// in `frank_proc` and the next reap pass waits it there: the pending set owns that wait, by
/// named pid, so no record survives to be confused with a reused id on macOS.
pub const REAP_GRACE: Duration = Duration::from_millis(REAP_GRACE_MS);

/// The children of the previous image that were still running at its exec, handed over by
/// `self_reload` through `FRANK_DAEMON_EXEC_CHILDREN`. The new image holds no `Child` handle for
/// them, since exec keeps the pid and drops every handle, so nothing else waits them and a child that
/// exits would sit as a zombie under the daemon's pid. `reap_exec_children` waits them.
pub static EXEC_CHILDREN: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());

/// The pids that `own` (the image about to exec) parents, minus the leaders of the jobs the new image
/// waits itself (`waited_job_pgids`: no end and no exit file). Its adoption reads such a job's real exit
/// code from `waitpid` on that leader, so the leader stays. Every other child is handed over: a settled
/// job's leader (its exit is recorded, and nothing waits it again, an earlier issue), a supervised helper
/// (its group is tracked, but its supervisor does not survive the exec, so nothing else would wait it,
/// an earlier issue), and a process-group leader that was never tracked (a notify or refill command). A child
/// already defunct at the exec is listed too: the process table reads a zombie's parent, and the new
/// image reaps it at once (an earlier issue).
pub fn exec_children_to_hand(own: i32, journal_dirs: &[PathBuf]) -> Vec<i32> {
    let waited: BTreeSet<i32> = journal_dirs
        .iter()
        .flat_map(|dir| waited_job_pgids(dir))
        .collect();
    process_table()
        .into_iter()
        .filter(|entry| entry.ppid == own && !waited.contains(&entry.pid))
        .map(|entry| entry.pid)
        .collect()
}

/// Adds the pids the previous image handed over to the set `reap_exec_children` waits, then reaps
/// the ones that already exited. A child that was a zombie at the exec (an earlier issue) is reaped at this
/// image's start, not on its first idle tick, which a long `daemon.idleTickMs` would delay.
pub fn adopt_exec_children(pids: impl IntoIterator<Item = i32>) {
    // Pid 0 and negative values name process groups; waiting on them would take another child's exit.
    EXEC_CHILDREN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(pids.into_iter().filter(|&pid| pid > 0));
    reap_exec_children();
}

/// Waits each adopted child that has exited, without blocking, and forgets it once it is reaped
/// or is no longer this process's child. Returns how many it forgot. Waits only named pids, never
/// `waitpid(-1)`, which would take the exit of a child another part of the daemon owns.
pub fn reap_exec_children() -> usize {
    let mut children = EXEC_CHILDREN.lock().unwrap_or_else(PoisonError::into_inner);
    let before = children.len();
    children.retain(|&pid| {
        let mut status = 0;
        // SAFETY: waitpid writes only the status it is given and reads no other memory.
        let answer = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        let gone =
            answer == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD);
        answer != pid && !gone
    });
    before - children.len()
}

/// Deletes each record whose owner has died or whose leader is gone. Kills a group only when its
/// owner has died and its leader still has the recorded start time, and returns how many it killed.
/// A record that does not parse, or whose name is not UTF-8, is deleted without a kill: Frank writes
/// records by rename, so a torn one is not in flight, and a non-UTF-8 name cannot be one Frank wrote.
/// The journals under `journal_dirs` are read only once a record's owner is dead, at most once per
/// reap. A dead owner's group that a journal names is neither killed nor deleted.
pub fn reap(groups: &Path, journal_dirs: &[PathBuf]) -> usize {
    // Leaders killed earlier that outlived their grace: wait the exited ones before this pass, so
    // none stays a zombie under the daemon once its record is gone.
    drain_pending_leaders();
    let Ok(entries) = fs::read_dir(groups) else {
        return 0;
    };
    let mut journaled: Option<Vec<i32>> = None;
    let mut killed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            // A non-UTF-8 name cannot be a record Frank writes, so it is deleted.
            let _ = fs::remove_file(&path);
            continue;
        };
        let Ok(pgid) = name.parse::<i32>() else {
            continue;
        };
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                let _ = fs::remove_file(&path);
                continue;
            }
            Err(_) => continue,
        };
        let Some(record) = Record::parse(&text) else {
            let _ = fs::remove_file(&path);
            continue;
        };
        if record.owner_lives() {
            // A dead leader can never be signalled again, so the record is useless, journaled or not.
            if record.leader_gone(pgid) {
                remove_judged(&path, pgid, &text);
            }
            continue;
        }
        let journaled = journaled.get_or_insert_with(|| {
            journal_dirs
                .iter()
                .flat_map(|dir| journal_pgids(dir))
                .collect()
        });
        if journaled.contains(&pgid) {
            continue;
        }
        if record.leads_recorded_group(pgid) {
            // SAFETY: killpg sends a signal and reads no memory. ESRCH means the group already
            // ended, the normal case when the owner died after its command finished.
            if unsafe { libc::killpg(pgid, libc::SIGKILL) } == 0 {
                killed += 1;
                // An exec keeps the pid, so the previous image's leaders are children of this
                // one; a killed leader that nobody waits would sit as a Zombie. A leader that
                // was not this process's child answers ECHILD and is left alone. A leader that
                // ignores the SIGKILL past the grace registers pending, and a later reap pass
                // drains it by named pid, so the record below still deletes in this pass.
                if let Some(group) = Pgid::new(pgid as u32)
                    && reap_leader(group, REAP_GRACE) == LeaderReap::StillRunning
                {
                    register_pending_leader(group);
                    // an earlier issue: the idle-tick reap_exec_children retries this leader until it is reaped.
                    EXEC_CHILDREN
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(pgid);
                }
            }
        }
        remove_judged(&path, pgid, &text);
    }
    killed
}

/// Deletes the record at `path` only if it still holds `judged`, since a writer may have renamed a
/// new record into place after the reap read it. The claim name is not a number, so a reap skips it.
fn remove_judged(path: &Path, pgid: i32, judged: &str) {
    let claim = path.with_file_name(format!(".{pgid}.reap"));
    if fs::rename(path, &claim).is_err() {
        return;
    }
    if fs::read_to_string(&claim).ok().as_deref() != Some(judged) {
        // A link, not a rename, so it never overwrites a still newer record.
        let _ = fs::hard_link(&claim, path);
    }
    let _ = fs::remove_file(&claim);
}

// Source: crates/frank-daemon/src/group_reaper.rs at cd5a1377ec8
