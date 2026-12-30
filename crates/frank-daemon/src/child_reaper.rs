//! Waiting the leaders of jobs whose journal says they ended.
//!
//! A job's shell writes its exit code to the job's `<log>.exit` file as it exits, and the job is
//! settled from its journal record instead of the shell's wait status, so nothing waits a settled
//! job's leader. The leader is a child of this process, so it stays a zombie under the daemon's pid
//! after its owner is gone, and a daemon that runs for days without an exec keeps every one of them,
//! which is what `frank doctor`'s `defunct` row counts. The journal already says which jobs are
//! settled: a record with an end, or with an exit file, is one no supervisor will look at again.
//!
//! A job the journal still has open is left alone: its supervisor reads that leader's exit code. So
//! is a leader that has only just exited: the shell writes its `<log>.exit` file before it dies, so
//! for that moment a settled record's leader is still the one its supervisor is about to wait, and
//! reaping it first would cost the job its exit code. A leader is therefore reaped only once it has
//! been seen exited on two idle ticks in a row, which needs no limit of its own: the tick's own
//! period (`daemon.idleTickMs`, half a second by default, and the heartbeat period once the daemon
//! is quiet) is the grace.
//!
//! Source: none (new code).

use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use frank_tools::jobs::journal_and_waited_pgids;

/// The settled leaders seen exited on the previous idle tick. A leader that is running, that its
/// supervisor reaped, or that stopped being settled is dropped from this on the next pass, so it
/// never grows past the jobs waiting to be reaped.
static SEEN_EXITED: Mutex<Vec<i32>> = Mutex::new(Vec::new());

/// True when `pid` has exited and is still waiting to be reaped, without reaping it: `waitid` with
/// `WNOWAIT` reports the exit and leaves the status for whoever waits it next.
fn exited(pid: i32) -> bool {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid writes only the `siginfo_t` it is given and reads no other memory.
    let answer = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if answer != 0 {
        return false;
    }
    // SAFETY: waitid filled the structure when it returned 0.
    let info = unsafe { info.assume_init() };
    // SAFETY: reads the pid field of the structure waitid filled.
    let reported = unsafe { info.si_pid() };
    reported == pid
}

/// Waits every settled job's leader that is this process's child and that was already seen exited
/// on the previous tick, without blocking, and forgets a leader that is running, reaped by its
/// owner, or no longer settled. Returns how many it reaped.
pub fn reap_settled_leaders(journal_dirs: &[PathBuf]) -> usize {
    let mut waited: Vec<i32> = Vec::new();
    let mut settled: Vec<i32> = Vec::new();
    for dir in journal_dirs {
        let (all, open) = journal_and_waited_pgids(dir);
        waited.extend(open);
        settled.extend(all);
    }
    let mut seen = SEEN_EXITED.lock().unwrap_or_else(PoisonError::into_inner);
    let previous = std::mem::take(&mut *seen);
    let mut reaped = 0;
    for pgid in settled {
        // Pid 0 and negative values name process groups: waiting on them would take another child's exit.
        if pgid <= 0 || waited.contains(&pgid) || !exited(pgid) {
            continue;
        }
        if !previous.contains(&pgid) {
            seen.push(pgid);
            continue;
        }
        let mut status = 0;
        // SAFETY: waitpid writes only the status it is given and reads no other memory.
        if unsafe { libc::waitpid(pgid, &mut status, libc::WNOHANG) } == pgid {
            reaped += 1;
        }
    }
    reaped
}
