//! The record file of one tracked group, and the sweep of a stopped daemon's lane groups.
//!
//! Source: `Record` moved from crates/frank-daemon/src/group_reaper.rs, so the daemon's reap and the
//! `frank daemon stop --force` client read one format.

use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use super::{Pgid, RECORD_DIR, group_alive, kill_group, poll_step, process_exists, record_path, start_time, term_group};

/// One record file: the owner's pid and start time, the group leader's start time, and `lane` when a
/// lane owns the group. The leader start is never zero, since it is the only proof that a group id
/// still names the recorded group. An owner start of zero means Frank could not read it, which skips
/// only the owner's reuse check. `stopped=N` after `lane` says that `frank daemon stop --force` sent
/// the group signal `N`.
pub struct Record {
    owner: i32,
    owner_start: u64,
    leader_start: u64,
    lane: bool,
    stopped: Option<i32>,
}

impl Record {
    /// `None` unless the owner pid is above 0, the owner start parses, and the leader start parses
    /// and is nonzero.
    pub fn parse(text: &str) -> Option<Self> {
        let mut fields = text.split_whitespace();
        let owner: i32 = fields.next()?.parse().ok()?;
        let owner_start: u64 = fields.next()?.parse().ok()?;
        let leader_start: u64 = fields.next()?.parse().ok()?;
        let lane = fields.next() == Some("lane");
        let stopped = fields.next().and_then(|field| field.strip_prefix("stopped=")?.parse().ok());
        (owner > 0 && leader_start > 0).then_some(Self {
            owner,
            owner_start,
            leader_start,
            lane,
            stopped,
        })
    }

    /// True when the record at `path` says a forced stop signalled the group whose leader started at
    /// `leader_start`. Registering that group again must not erase it.
    pub(super) fn holds_stop(path: &Path, leader_start: u64) -> bool {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| Self::parse(&text))
            .is_some_and(|record| record.stopped.is_some() && record.leader_start == leader_start)
    }

    /// Writes into the lane group's own record that `signal` is about to be sent to it. Renamed into
    /// place, so the record's modification time is the time of this write.
    fn mark_stopped(&self, dir: &Path, pgid: i32, signal: i32) {
        let temp = dir.join(format!(".{pgid}.stop"));
        let text = format!(
            "{} {} {} lane stopped={signal}\n",
            self.owner, self.owner_start, self.leader_start
        );
        if let Err(error) = std::fs::write(&temp, text).and_then(|()| std::fs::rename(&temp, record_path(dir, pgid))) {
            eprintln!("frank: cannot record that process group {pgid} is stopped; its job may read as exited: {error}");
        }
    }

    /// False when the owner pid is gone or now belongs to a different process. An exec keeps both the
    /// pid and the start time, so the image that exec started still counts as the live owner.
    pub fn owner_lives(&self) -> bool {
        if !process_exists(self.owner) {
            return false;
        }
        match start_time(self.owner) {
            Some(now) => self.owner_start == 0 || now == self.owner_start,
            None => true,
        }
    }

    /// True when no process has the id `pgid`, or one with another start time does. A process whose
    /// start time cannot be read (a zombie, another user's) is not gone.
    pub fn leader_gone(&self, pgid: i32) -> bool {
        match start_time(pgid) {
            Some(now) => now != self.leader_start,
            None => !process_exists(pgid),
        }
    }

    /// True only when `pgid` is above 1 and its leader has the recorded start time. Any other
    /// answer, including no process with that id, means the id was reused or the leader is gone,
    /// so the recorded group must not be signalled.
    pub fn leads_recorded_group(&self, pgid: i32) -> bool {
        pgid > 1 && start_time(pgid) == Some(self.leader_start)
    }
}

/// The exit code, 128 plus the signal, of a job whose group a forced stop ended, or `None` when the job
/// keeps its own end. `ended` is when the job's exit file was written, `None` when it has none. A shell
/// that SIGTERM kills can still write 0 there, so only a file older than the record's mark is the
/// command's own: both times come from the file system's clock, and the mark is written before the
/// signal. A command that ends in that gap, or in the same clock tick, reads as killed. SIGKILL is
/// marked only on a leader that is still running.
pub fn stopped_code(pgid: i32, leader_start: Option<u64>, ended: Option<SystemTime>) -> Option<i32> {
    let path = record_path(RECORD_DIR.get()?, pgid);
    let record = Record::parse(&std::fs::read_to_string(&path).ok()?)?;
    let signal = record.stopped.filter(|_| Some(record.leader_start) == leader_start)?;
    if signal == libc::SIGTERM && let Some(ended) = ended {
        let marked = std::fs::metadata(&path).ok()?.modified().ok()?;
        if ended < marked {
            return None;
        }
    }
    Some(128 + signal)
}

/// Ends each lane group recorded under `dir` whose owner is `stopped`, a daemon that has released its
/// lock, or has died: SIGTERM, then SIGKILL for those still alive after `grace`. A group whose leader
/// no longer has the recorded start time is left alone, as are groups no lane owns. A released
/// service has no record. Each record is marked before its group is signalled (`stopped_code`).
/// Blocks for at most `grace`; returns how many groups it signalled.
pub fn end_lane_groups(dir: &Path, stopped: i32, grace: Duration) -> usize {
    let mut groups = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Some(pgid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()).and_then(Pgid::new) else {
            continue;
        };
        let Some(record) = std::fs::read_to_string(entry.path()).ok().and_then(|text| Record::parse(&text)) else {
            continue;
        };
        if record.lane
            && (record.owner == stopped || !record.owner_lives())
            && record.leads_recorded_group(pgid.get())
        {
            groups.push((pgid, record));
        }
    }
    for (group, record) in &groups {
        record.mark_stopped(dir, group.get(), libc::SIGTERM);
        term_group(*group);
    }
    let deadline = Instant::now() + grace;
    while groups.iter().any(|(group, _)| group_alive(*group)) && Instant::now() < deadline {
        std::thread::sleep(poll_step(grace));
    }
    for (group, record) in &groups {
        if group_alive(*group) {
            // A leader that SIGTERM already ended keeps that mark; only the rest of its group is left.
            if record.leads_recorded_group(group.get()) {
                record.mark_stopped(dir, group.get(), libc::SIGKILL);
            }
            kill_group(*group);
        }
    }
    groups.len()
}
