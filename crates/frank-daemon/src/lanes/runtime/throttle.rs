//! Per-lane CPU throttle: a running lane whose process groups stay at or over
//! `lanes.laneCpuCapPercent` for two samples is stopped with SIGSTOP for one sample, then resumed
//! with SIGCONT and checked again.

use super::*;

/// One lane's CPU at one process-table read: each of its live processes' cumulative CPU seconds,
/// the read time of its latest row in the process table and its process groups.
#[derive(Debug, Clone, Default)]
pub(super) struct LaneCpu {
    /// Per pid, the process's cumulative `cpu_secs` (compilers included) at the read. Kept per
    /// process so a process that exits between two reads does not take the CPU it already used
    /// out of the lane's next delta.
    pub(super) cpu_secs: BTreeMap<i32, f64>,
    /// `read_secs` of the lane's latest process row: when its CPU was measured, so the interval
    /// between two readings of a lane is the interval its CPU actually covers.
    pub(super) read_secs: f64,
    /// The pgids the lane owned at the read.
    pub(super) pgids: Vec<i32>,
}

/// One process-table read: the daemon's and the lanes' summed CPU for `lanes.cpuBudgetPercent`
/// admission, and the per-lane reading `lanes.laneCpuCapPercent` checks.
pub(super) struct CpuRead {
    pub(super) daemon: f32,
    pub(super) lanes_sum: f32,
    /// Per lane id, its processes' CPU, its read time and its process groups. Empty while
    /// `lanes.laneCpuCapPercent` is 0.
    pub(super) lanes: BTreeMap<String, LaneCpu>,
}

/// Per lane, what the sampler remembers between reads.
#[derive(Default)]
pub(super) struct ThrottleState {
    lanes: BTreeMap<String, Throttle>,
}

#[derive(Default)]
struct Throttle {
    /// Each of the lane's processes' cumulative CPU seconds and its read time at the previous
    /// reading, the baseline the next delta is taken from; `None` until the lane's first reading.
    prev: Option<(BTreeMap<i32, f64>, f64)>,
    /// Consecutive samples at or over the cap since the lane last stopped or resumed.
    over: u32,
    /// The process groups SIGSTOPped while the lane is stopped; `None` while it runs.
    stopped: Option<Vec<i32>>,
}

fn signal_groups(pgids: &[i32], signal: i32) {
    for &pgid in pgids {
        if pgid <= 0 {
            continue;
        }
        // SAFETY: killpg sends a signal to a process group and reads no memory.
        unsafe {
            libc::killpg(pgid, signal);
        }
    }
}

impl LaneRuntime {
    pub(super) fn apply_cpu_throttle(&self, cap: u32, read: &CpuRead) {
        if self.is_stopping() {
            // A drain or handover resumes every stopped lane and must not stop one again while
            // the daemon exits or execs.
            self.release_all_throttles();
            return;
        }
        let running: BTreeSet<String> = self
            .orch
            .borrow()
            .roster()
            .into_iter()
            .filter(|lane| lane.state == LaneState::Running)
            .map(|lane| lane.id.clone())
            .collect();
        let mut stopped_now: Vec<(String, u32)> = Vec::new();
        {
            let mut state = self.throttle.borrow_mut();
            state.lanes.retain(|lane, entry| {
                let keep = running.contains(lane) && read.lanes.contains_key(lane);
                if !keep && let Some(pgids) = entry.stopped.take() {
                    signal_groups(&pgids, libc::SIGCONT);
                }
                keep
            });
            for (lane, sample) in &read.lanes {
                if !running.contains(lane) {
                    continue;
                }
                let entry = state.lanes.entry(lane.clone()).or_default();
                if let Some(pgids) = entry.stopped.take() {
                    signal_groups(&pgids, libc::SIGCONT);
                    entry.over = 0;
                    entry.prev = Some((sample.cpu_secs.clone(), sample.read_secs));
                    continue;
                }
                let Some((prev_cpu, prev_read)) = &entry.prev else {
                    entry.prev = Some((sample.cpu_secs.clone(), sample.read_secs));
                    entry.over = 0;
                    continue;
                };
                // Per process: a new pid's whole lifetime CPU falls in this interval, and a pid
                // that exited just leaves the sum, so it cannot pull the delta below zero.
                let delta: f64 = sample
                    .cpu_secs
                    .iter()
                    .map(|(pid, now)| (now - prev_cpu.get(pid).copied().unwrap_or(0.0)).max(0.0))
                    .sum();
                let elapsed = sample.read_secs - prev_read;
                entry.prev = Some((sample.cpu_secs.clone(), sample.read_secs));
                // Whole percent of one core, the unit the setting and the log line use: one
                // `while True: pass` thread reads 99% or 100% from sample to sample, and a cap of
                // 100 means it is at the cap, so the measurement is rounded before comparing.
                let percent = if elapsed > 0.0 {
                    (delta / elapsed * 100.0).round() as u32
                } else {
                    0
                };
                if percent >= cap && !sample.pgids.is_empty() {
                    entry.over += 1;
                    if entry.over >= 2 {
                        signal_groups(&sample.pgids, libc::SIGSTOP);
                        entry.stopped = Some(sample.pgids.clone());
                        entry.over = 0;
                        stopped_now.push((lane.clone(), percent));
                    }
                } else {
                    entry.over = 0;
                }
            }
        }
        for (lane, percent) in stopped_now {
            self.announce_throttle(&lane, percent, cap);
        }
    }

    fn announce_throttle(&self, lane: &str, percent: u32, cap: u32) {
        let text = format!(
            "lane {lane} throttled: its process groups used {percent}% of one core at or above lanes.laneCpuCapPercent = {cap} for two samples in a row; stopped (SIGSTOP) for one sample, then resumed"
        );
        crate::log::line(&format!("frank-daemon: {text}"));
        let chat = self
            .live
            .borrow()
            .get(lane)
            .and_then(|live| live.chat.clone());
        if let Some(chat) = chat
            && let Err(error) = chat.append_custom("cpu-throttle", &text)
        {
            crate::log::line(&format!(
                "frank-daemon: lane {lane} throttle line not written to its transcript: {error}"
            ));
        }
    }

    pub(super) fn is_throttled(&self, lane: &str) -> bool {
        self.throttle
            .borrow()
            .lanes
            .get(lane)
            .is_some_and(|entry| entry.stopped.is_some())
    }

    pub(super) fn release_throttle(&self, lane: &str) {
        let removed = self.throttle.borrow_mut().lanes.remove(lane);
        if let Some(pgids) = removed.and_then(|entry| entry.stopped) {
            signal_groups(&pgids, libc::SIGCONT);
        }
    }

    pub fn release_all_throttles(&self) {
        let lanes = std::mem::take(&mut self.throttle.borrow_mut().lanes);
        for entry in lanes.into_values() {
            if let Some(pgids) = entry.stopped {
                signal_groups(&pgids, libc::SIGCONT);
            }
        }
    }
}
