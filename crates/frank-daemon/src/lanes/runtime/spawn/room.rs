//! A new job refused only for something that passes by itself (the disk floor, a provider outage, no
//! free place) keeps its row and its brief and waits: its `action` says why, and it starts once there
//! is room. The wait is looked at again every `lanes.refillRetryMs`, as a held pool unit is.
//!
//! Source: none (new code)

use super::*;
use queued::{Queued, QueuedStart, WaitingStart};

/// Whether this spawn is a new job. A revive or a resume has its own queue (`revival.rs`).
pub(super) fn may_wait(request: &LaneSpawn) -> bool {
    request.revive.is_none() && request.resume.is_none()
}

/// Why no run could ever start on `model`: no catalog row, or no key for its provider.
pub(super) fn never_runs(generation: &Generation, model: &str) -> Option<String> {
    let found = match generation.settings().default_provider.as_deref() {
        Some(provider) if !model.contains('/') => generation.catalog.find(&format!("{provider}/{model}")),
        _ => generation.catalog.find(model),
    };
    let row = match found {
        Ok(row) => row,
        Err(error) => return Some(format!("{error:#}")),
    };
    // `sign_in_or` owns when a refusal means no key: it then replaces the error with the sign-in line.
    const KEPT: &str = "a key is on file";
    let told = generation
        .setup
        .sign_in_or(anyhow::anyhow!(KEPT), &row, &generation.accounts)
        .to_string();
    (told != KEPT).then_some(told)
}

impl LaneRuntime {
    /// Why no place is free for this spawn now, `None` when one is or when the limit admits none at all.
    pub(super) fn places_shortage(
        &self,
        request: &LaneSpawn,
        cpu: Option<(f32, f32)>,
        lanes: &LanesSettings,
    ) -> Option<String> {
        let parent = request.parent.as_deref().and_then(|parent| self.parent_cap(parent));
        let orch = self.orch.borrow();
        if crate::admission::new_child_spawn(request)
            && crate::admission::lane_limit_refusal(&self.daemon_dir, orch.running_child_count()).is_some()
        {
            return Some(format!(
                "waits for a place: {} child lanes running, at the stall guard's lane limit",
                orch.running_child_count()
            ));
        }
        if parent.as_ref().is_some_and(|cap| cap.count == 0) {
            return None;
        }
        if let Some(cap) = parent.as_ref().filter(|cap| cap.running_children >= cap.count) {
            return Some(format!(
                "waits for a place: {} of {} children running ({})",
                cap.running_children, cap.count, cap.key
            ));
        }
        let runs_locally = request
            .machine
            .as_deref()
            .is_none_or(|machine| machine == frank_settings::remote::LOCAL);
        let max = if runs_locally {
            crate::admission::effective_lane_max(self, lanes.max_total)
        } else {
            lanes.max_total
        };
        let limit = if crate::admission::non_root_spawn(request) {
            crate::admission::non_root_limit(max, lanes.root_reserve)
        } else {
            max
        };
        if max != 0 && limit != 0 && orch.running_count() >= limit {
            return Some(format!(
                "waits for a place: {} of {limit} lanes running (lanes.maxTotal)",
                orch.running_count()
            ));
        }
        cpu.and_then(|(daemon, lane_cpu)| {
            cpu_budget_refusal(daemon, lane_cpu, lanes.cpu_budget_percent)?;
            Some(format!(
                "waits for cpu: {:.0}% of {}% in use (lanes.cpuBudgetPercent)",
                daemon + lane_cpu,
                lanes.cpu_budget_percent
            ))
        })
    }

    /// Why this machine cannot take the lane now: the disk floor, or a provider that is down. A
    /// reviewer on a down provider parks instead (`park.rs`).
    pub(super) fn room_shortage(
        &self,
        model: Option<&str>,
        carried: &[String],
        seat: &str,
        disk_floor_exempt: bool,
    ) -> Option<String> {
        if let Some((free, disk)) = self.short_disk(disk_floor_exempt) {
            return Some(format!(
                "waits for disk: {} of {} GB",
                free / frank_loadbalance::disk::GIB,
                disk.floor_gb
            ));
        }
        if self.is_review_seat(seat) {
            return None;
        }
        let provider = self.refusing_provider(model, carried, seat).ok()??;
        Some(format!("waits for provider {provider}: it is down"))
    }

    /// Lists the lane as waiting for `why`, saves what a restart needs to go on waiting, and returns
    /// after one retry delay. A lane settled meanwhile is refused.
    pub(super) async fn wait_for_room(
        &self,
        lane: &str,
        why: String,
        saved: impl FnOnce() -> WaitingStart,
    ) -> Result<(), SpawnFailure> {
        // A cancel that landed during the placement has already ended the lane.
        if !self.is_running(lane) {
            return Err(self.settled_refusal(lane));
        }
        // Reserved as waiting, the lane has no saved start yet.
        if self.load_queued(lane).is_none() {
            eprintln!("frank-daemon: lane {lane} {why}");
            self.store_queued(
                lane,
                &Queued {
                    group: None,
                    start: QueuedStart::Waiting(Box::new(saved())),
                },
            );
        }
        self.orch.borrow_mut().wait_for(lane, why);
        let delay = refill::retry_delay(self.cached_held_generation().settings().get::<LanesSettings>());
        tokio::time::sleep(delay).await;
        // A handover or a stop starts nothing; the saved start is the next daemon's.
        while self.is_stopping() {
            self.stop_cleared.notified().await;
        }
        // An edited floor or limit counts while the lane waits; a file that does not load keeps the last.
        let _ = self.live_generation().await;
        if !self.is_running(lane) {
            return Err(self.settled_refusal(lane));
        }
        Ok(())
    }

    /// The lane has room: it counts against the places again and its saved wait is dropped.
    pub(super) fn end_room_wait(&self, lane: &str) {
        let max_total = self.cached_held_generation().settings().get::<LanesSettings>().max_total;
        let mut orch = self.orch.borrow_mut();
        // A limit raised while the lane waited counts when its worker claims it.
        orch.set_max_total(max_total);
        let waited = orch.stop_waiting(lane);
        drop(orch);
        if waited {
            self.remove_queued(lane);
        }
    }

    /// Goes on waiting with a lane the last daemon left waiting for room. `false` for any other row.
    pub(in crate::lanes::runtime) fn resume_room_wait(self: &Rc<Self>, row: &crate::orch::registry::Lane) -> bool {
        if row.remote.is_some() || row.transcript.is_some() {
            return false;
        }
        let Some(QueuedStart::Waiting(saved)) = self.load_queued(&row.id).map(|queued| queued.start) else {
            return false;
        };
        let Some(cwd) = row.cwd.clone() else {
            return false;
        };
        let saved = *saved;
        let lane = row.id.clone();
        self.orch.borrow_mut().wait_for(&lane, row.action.clone());
        self.admitting
            .borrow_mut()
            .insert(lane.clone(), watch::channel(false).0);
        let admission = Admission {
            lane: lane.clone(),
            request: saved.request,
            budget: row.budget,
            pin: saved.pin.map(|base| Pinned { base }),
            replay_key: saved.replay_key,
            named: saved.named,
            // Read back once per restart; the reasons are a handful of fixed texts.
            not_auto: saved.not_auto.map(|reason| &*reason.leak()),
            parent_machine: saved.parent_machine,
            for_load: saved.for_load,
            worktree_from: saved.worktree_from,
            seat: row.seat.clone(),
            cwd,
            local_checked: false,
            disk_floor_exempt: saved.disk_floor_exempt,
            written: Box::pin(async { Ok(()) }),
            fell_back: None,
            waits: None,
            may_wait: true,
        };
        let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("spawn_settle_admission", async move {
            if let Err(failure) = runtime.settle_admission(admission).await {
                eprintln!("frank-daemon: admission of {lane} failed: {}", failure.message);
            }
        });
        true
    }
}
