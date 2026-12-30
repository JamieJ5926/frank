//! The stuck-lane end: a running lane of this daemon that has been silent past its limit, with nothing in
//! flight and no named wait, is cancelled and settles `Failed` with the reason it hung on. The settle then
//! restarts it once through `restart_due`, as it restarts any failed lane. The sweep reads in-memory counts
//! only; it reads no transcript.

use super::*;
use crate::lanes::agent_tree::last_sign;
use frank_rpc::daemon::paused;
use frank_types::{LaneState, now_ms};
use std::cell::Cell;
use std::time::Instant;

thread_local! {
    /// The monotonic and wall clocks at the last sweep. A wall clock that ran ahead of the monotonic one
    /// (the machine slept, and the monotonic clock does not count the sleep) marks the wake.
    static LAST_SWEEP: Cell<Option<(Instant, u64)>> = const { Cell::new(None) };
    /// The wall time the last sleep ended, 0 when none was seen. A lane's silence is counted from it.
    static WOKE_AT: Cell<u64> = const { Cell::new(0) };
}

impl LaneRuntime {
    /// Ends every stuck lane of this daemon through its own cancel, each settled `Failed` with the reason
    /// `stuck_reason` gives. Runs on the daemon's idle tick, next to `probe_due`.
    pub fn stuck_due(self: &Rc<Self>) {
        let now = now_ms();
        let tick_ms = self
            .settings
            .get::<frank_settings::daemon::DaemonSettings>()
            .idle_tick_ms;
        // The sweep runs every idle tick while a lane runs, so a wall clock that gained more than a tick on the
        // monotonic one since the last sweep means the machine slept in between.
        LAST_SWEEP.with(|last| {
            let mono = Instant::now();
            if let Some((prev_mono, prev_wall)) = last.replace(Some((mono, now))) {
                let mono_ms =
                    u64::try_from(mono.duration_since(prev_mono).as_millis()).unwrap_or(u64::MAX);
                if now.saturating_sub(prev_wall) > mono_ms.saturating_add(tick_ms) {
                    WOKE_AT.with(|woke| woke.set(now));
                }
            }
        });
        let lanes = self.settings.get::<LanesSettings>();
        if self.is_stopping()
            || lanes.stall_secs == 0
            || !lanes.auto_revive
            || paused(&self.daemon_dir)
        {
            return;
        }
        // The transport's own idle timeout gets its chance first: the limit is never below it.
        let limit_ms = lanes
            .stall_secs
            .max(self.settings.http_idle_timeout_ms / 1000)
            .saturating_mul(1000);
        let woke = WOKE_AT.with(Cell::get);
        let stuck: Vec<(String, String)> = self
            .counts
            .borrow()
            .iter()
            .filter_map(|(id, counts)| {
                self.stuck_reason(id, counts, now, limit_ms, woke)
                    .map(|reason| (id.clone(), reason))
            })
            .collect();
        if stuck.is_empty() {
            return;
        }
        // A lane an outage holds for its revive has no run to end; its revive decides it.
        let parked = self.outage.parked_ids();
        for (lane, reason) in stuck {
            if parked.contains(&lane) {
                continue;
            }
            let Some((token, chat)) = self
                .live
                .borrow()
                .get(&lane)
                .map(|live| (live.cancel.clone(), live.chat.clone()))
            else {
                continue;
            };
            // A lane whose cancel already fired is ending; its mark and log line are already written.
            if token.is_cancelled() {
                continue;
            }
            // A lane waiting on its children or their completions is not stuck; `restart_due` would not restart it.
            if self.holding_children(&lane, &chat) {
                continue;
            }
            if let Some(counts) = self.counts.borrow_mut().get_mut(&lane) {
                counts.stuck = Some(reason.clone());
            }
            eprintln!("frank-daemon: lane {lane} ended: {reason}; auto-revive restarts it once");
            token.cancel();
        }
    }

    /// The reason a running lane is stuck, `None` when it is not. A lane is stuck when it is in its own send,
    /// nothing in flight, and silent for more than `limit_ms` since its last sign (`last_sign`, not before the
    /// wake). Each exemption names the count or the wait that holds the lane.
    fn stuck_reason(
        &self,
        lane_id: &str,
        counts: &Counts,
        now: u64,
        limit_ms: u64,
        woke: u64,
    ) -> Option<String> {
        let orch = self.orch.borrow();
        let lane = orch.lane(lane_id)?;
        // A mirror is run and judged by its host.
        if lane.state != LaneState::Running || lane.remote.is_some() {
            return None;
        }
        // Not in a send: starting, between sends waiting for children or background jobs, or settling. The
        // waits between sends are exempt by `!counts.sending`. A compaction's summary call is unmetered and
        // emits nothing until it ends.
        if !counts.sending || counts.compacting {
            return None;
        }
        // A tool call, a `task` wait, a child's or a background job's hold, a provider slot queue and a
        // provider retry wait (until its delay ends) each hold the lane in place. The count leaves out
        // the synthetic hold the turn loop keeps across its sends, so a hung send is not exempt by it.
        if counts.tools_in_flight() > 0 || counts.slot_queued {
            return None;
        }
        if counts
            .retry
            .as_ref()
            .is_some_and(|retry| now < retry.until_ms)
        {
            return None;
        }
        // A model call waiting in place for its provider's probe (`LaneWait`) is not stuck.
        if lane
            .model
            .as_deref()
            .is_some_and(|model| self.outage.holds_calls(outage::provider_of_model(model)))
        {
            return None;
        }
        let quiet_ms = now.saturating_sub(last_sign(counts)?.max(woke));
        if quiet_ms <= limit_ms {
            return None;
        }
        let secs = quiet_ms / 1000;
        Some(match counts.inflight.snapshot() {
            Some(_) => format!(
                "stuck: no output for {secs}s from an open model request to {}",
                lane.model.as_deref().unwrap_or("its model")
            ),
            None => format!(
                "stuck: no output for {secs}s, nothing in flight since {}",
                counts
                    .last_tool
                    .as_ref()
                    .map_or("its last event", |tool| tool.name.as_str())
            ),
        })
    }
}
