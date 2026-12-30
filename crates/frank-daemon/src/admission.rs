//! How many turns the daemon runs at once, and how many may wait.
//!
//! A turn past `daemon.maxRunningTurns` waits for a slot instead of being refused, so a session
//! stuck on a slow provider delays its own queued turns rather than failing a burst of prompts. A
//! turn past `daemon.maxQueuedTurns` waiting is refused, so one client cannot grow the wait
//! without bound.
//!
//! Source: old Frank `crates/frank_daemon/src/admission.rs` at b134a9536. Reshaped: the two caps
//! are constructor arguments from the `daemon.maxRunningTurns` and `daemon.maxQueuedTurns`
//! settings, not the environment variable one cap was, and the waiting counter is the queue cap
//! rather than a report only.

use std::fmt;
use std::io::ErrorKind;
use std::path::Path;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use frank_lanes::children::LaneSpawn;
use frank_rpc::daemon::{pause_marker, paused};
use frank_settings::lanes::LanesSettings;
use frank_settings::remote::LOCAL;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::lanes::LaneRuntime;
use crate::orch::registry::{Lane, LaneState};

/// The marker file in the daemon dir that the stall guard (`tools/stall-guard.py`) writes to cap
/// child lanes: one line `<N> <episode-id>`. No marker sets no limit.
const LANE_LIMIT_FILE: &str = "LANE_LIMIT";

/// A slot held for as long as one turn runs. Nothing reads the permit: dropping it is what frees
/// the slot.
#[derive(Debug)]
pub struct Admitted {
    _permit: OwnedSemaphorePermit,
}

#[derive(Clone)]
pub struct Admission {
    slots: Arc<Semaphore>,
    max_running: usize,
    waiting: Arc<AtomicUsize>,
    max_queued: usize,
}

impl Admission {
    pub fn new(max_running: usize, max_queued: usize) -> Self {
        let slots = max_running.clamp(1, Semaphore::MAX_PERMITS);
        Self {
            slots: Arc::new(Semaphore::new(slots)),
            max_running: slots,
            waiting: Arc::new(AtomicUsize::new(0)),
            max_queued,
        }
    }

    pub fn max_running(&self) -> usize {
        self.max_running
    }

    pub fn max_queued(&self) -> usize {
        self.max_queued
    }

    /// The refusal `admit` would give a turn now, `None` when it would run or wait. Nothing is
    /// taken, so a caller that starts a turn no client is attached to can say so at once: the
    /// turn's own refusal is broadcast to nobody.
    pub fn would_refuse(&self) -> Option<Refused> {
        let waiting = self.waiting.load(Ordering::Acquire);
        (self.slots.available_permits() == 0 && waiting >= self.max_queued).then_some(Refused {
            waiting,
            max_queued: self.max_queued,
        })
    }

    /// A slot for one turn, waiting for it when every slot is taken. A turn that would be the
    /// `max_queued + 1`th to wait is refused.
    pub async fn admit(&self) -> Result<Admitted, Refused> {
        if let Ok(permit) = Arc::clone(&self.slots).try_acquire_owned() {
            return Ok(Admitted { _permit: permit });
        }
        let queued = self.waiting.fetch_add(1, Ordering::AcqRel) + 1;
        if queued > self.max_queued {
            self.waiting.fetch_sub(1, Ordering::AcqRel);
            return Err(Refused {
                waiting: queued - 1,
                max_queued: self.max_queued,
            });
        }
        // The guard decrements on drop, so a cancelled wait cannot leave the count high.
        struct Waiting<'a>(&'a AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let _waiting = Waiting(&self.waiting);
        let permit = Arc::clone(&self.slots)
            .acquire_owned()
            .await
            .expect("the daemon admission semaphore is never closed");
        Ok(Admitted { _permit: permit })
    }
}

/// The refusal every lane entry point gives while `frank daemon pause` holds the daemon, `None`
/// when it does not. Chat sessions are not lanes and are not refused here.
pub(crate) fn pause_refusal(daemon_dir: &Path) -> Option<String> {
    paused(daemon_dir).then(|| {
        format!(
            "the daemon is paused ({} exists): no lane may start or continue; run `frank daemon resume` to lift the pause",
            pause_marker(daemon_dir).display()
        )
    })
}

/// What the `LANE_LIMIT` marker says: the running-child count new children are refused at, and the
/// stall episode that set it.
#[derive(Debug, PartialEq, Eq)]
struct LaneLimit {
    limit: usize,
    episode: String,
}

fn parse_lane_limit(text: &str) -> Option<LaneLimit> {
    let mut fields = text.split_whitespace();
    let (limit, episode, None) = (fields.next()?, fields.next()?, fields.next()) else {
        return None;
    };
    Some(LaneLimit {
        limit: limit.parse().ok()?,
        episode: episode.to_owned(),
    })
}

/// The marker's limit, `None` when there is no marker. An unreadable or malformed marker sets no
/// limit and logs one line.
fn lane_limit(daemon_dir: &Path) -> Option<LaneLimit> {
    let path = daemon_dir.join(LANE_LIMIT_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return None,
        Err(error) => {
            eprintln!(
                "frank-daemon: {} not read, no lane limit set: {error}",
                path.display()
            );
            return None;
        }
    };
    let parsed = parse_lane_limit(&text);
    if parsed.is_none() {
        eprintln!(
            "frank-daemon: {} is not `<N> <episode-id>`, no lane limit set",
            path.display()
        );
    }
    parsed
}

/// Whether a spawn starts a new child lane, the only start the `LANE_LIMIT` marker refuses. Exempt:
/// root lanes and schedule lanes (they carry no parent), resumes and revives.
pub(crate) fn new_child_spawn(request: &LaneSpawn) -> bool {
    request.parent.is_some() && request.revive.is_none() && request.resume.is_none()
}

/// The refusal a new child lane gets while the `LANE_LIMIT` marker exists and `running_children`
/// child lanes already run, `None` when it may start. Running lanes are not touched.
pub(crate) fn lane_limit_refusal(daemon_dir: &Path, running_children: usize) -> Option<String> {
    let LaneLimit { limit, episode } = lane_limit(daemon_dir)?;
    (running_children >= limit).then(|| {
        format!(
            "LANE_LIMIT: {running_children} child lanes are running, at the limit of {limit} set by stall episode {episode} ({}); this child is refused until children settle or the stall guard releases the episode. Root lanes, schedule lanes, resumes and revives still start.",
            daemon_dir.join(LANE_LIMIT_FILE).display()
        )
    })
}

/// The width cap a parent lane's brief states on its children: the settings key the width came
/// from and the worker count that key gives, with how many of those children run now.
pub(crate) struct ParentCap {
    pub key: String,
    pub count: usize,
    pub running_children: usize,
}

/// The running-lane count a non-root spawn is refused at: `lanes.maxTotal` less `lanes.rootReserve`, the slots kept for the root agent. `max_total` 0 is unlimited; callers check that first.
pub(crate) fn non_root_limit(max_total: usize, root_reserve: usize) -> usize {
    max_total.saturating_sub(root_reserve)
}

/// Whether a spawn is a non-root start. A revive restarts a lane that admission already took, so it is
/// not the root agent's own new spawn. A revived pool lane has no parent, and a task-tool revive of a
/// child with no recorded source lane has neither field, so the resume transcript marks every revive.
pub(crate) fn non_root_spawn(request: &LaneSpawn) -> bool {
    request.parent.is_some() || request.revive.is_some() || request.resume.is_some()
}

/// The refusal a re-run of a settled lane (a `revive --batch` lane, or a wake of a held lane, whose row
/// settles terminal before the hold) gets at the non-root limit, `None` when it may start. An active or
/// running lane is left to `rearm`, which answers those.
pub(crate) fn non_root_rerun_refusal(rt: &LaneRuntime, row: &Lane) -> Option<String> {
    if row.active || row.state == LaneState::Running {
        return None;
    }
    let lanes = rt.settings().get::<LanesSettings>();
    let running = rt.orch().running_count();
    let effective = effective_lane_max(rt, lanes.max_total);
    lane_cap_refusal_with_effective(
        running,
        lanes.max_total,
        effective,
        lanes.root_reserve,
        true,
        None,
    )
}

/// The local lane cap after active balance claims' `lane_slots` reservations (`lanes.maxTotal` 0
/// means unlimited, and a live reservation still caps it). An unreadable balance state keeps
/// `max_total`.
pub(crate) fn effective_lane_max(rt: &LaneRuntime, max_total: usize) -> usize {
    let dir = rt.agent_dir().join("data").join("balance");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    match frank_loadbalance::state::load(&dir, LOCAL) {
        Ok(state) => {
            frank_loadbalance::state::effective_lane_cap(
                u32::try_from(max_total).unwrap_or(u32::MAX),
                &state,
                now,
            ) as usize
        }
        Err(_) => max_total,
    }
}

/// The hold a refill-pool launch waits on at the non-root limit, `None` when it may launch. A pool
/// launch is a non-root spawn, but admission cannot tell it from a root spawn: both carry no parent.
/// So the pool holds its unit unclaimed rather than claiming it and being refused.
pub(crate) fn pool_reserve_hold(
    running: usize,
    lanes: &LanesSettings,
    rt: &LaneRuntime,
) -> Option<String> {
    let effective = effective_lane_max(rt, lanes.max_total);
    let limit = non_root_limit(effective, lanes.root_reserve);
    if effective == 0 || running < limit {
        return None;
    }
    if effective != lanes.max_total {
        return Some(format!(
            "{running} lanes running, at the {limit} that the pool may start under from the automatic inference reservation (effective lane cap {effective}, lanes.rootReserve = {})",
            lanes.root_reserve
        ));
    }
    Some(format!(
        "{running} lanes running, at the {limit} that the pool may start under (lanes.maxTotal less lanes.rootReserve = {})",
        lanes.root_reserve
    ))
}

/// [`lane_cap_refusal`] with the effective local lane cap; when a live inference reservation
/// lowered the cap and that cap refuses the lane, names the reservation and the effective cap.
pub(crate) fn lane_cap_refusal_with_effective(
    running_total: usize,
    configured_max: usize,
    effective_max: usize,
    root_reserve: usize,
    non_root: bool,
    parent: Option<ParentCap>,
) -> Option<String> {
    let refusal = lane_cap_refusal(
        running_total,
        effective_max,
        root_reserve,
        non_root,
        parent,
    )?;
    let limit = if non_root {
        non_root_limit(effective_max, root_reserve)
    } else {
        effective_max
    };
    if effective_max != configured_max && effective_max != 0 && running_total >= limit {
        return Some(format!(
            "automatic inference reservation: effective lane cap is {effective_max} (configured lanes.maxTotal = {configured_max}), and {running_total} lanes are running (admission limit {limit}); this spawn is refused until one settles or the reservation ends."
        ));
    }
    Some(refusal)
}

/// The refusal for a lane spawn that would pass `lanes.maxTotal` or its parent's width cap, `None`
/// when it may run. `max_total` 0 is unlimited; a parent with `count` 0 admits no child. A non-root
/// spawn stops at the non-root limit, which keeps `root_reserve` slots free for the root agent; the
/// root agent's own spawn may take every slot up to `max_total`.
pub(crate) fn lane_cap_refusal(
    running_total: usize,
    max_total: usize,
    root_reserve: usize,
    non_root: bool,
    parent: Option<ParentCap>,
) -> Option<String> {
    let limit = if non_root {
        non_root_limit(max_total, root_reserve)
    } else {
        max_total
    };
    if max_total != 0 && running_total >= limit {
        if non_root && limit == 0 {
            return Some(format!(
                "lanes.rootReserve: lanes.rootReserve = {root_reserve} keeps all {max_total} slots of lanes.maxTotal for the root agent, so no non-root start (a child lane, a revive or a wake) starts; lower lanes.rootReserve or raise lanes.maxTotal, 0 turns the reserve off."
            ));
        }
        if non_root && limit < max_total {
            return Some(format!(
                "lanes.rootReserve: {running_total} lanes are running, and lanes.rootReserve = {root_reserve} keeps the rest of lanes.maxTotal = {max_total} for the root agent, so a non-root start (a child lane, a revive or a wake) starts only under {limit} (lanes.maxTotal less lanes.rootReserve); this spawn is refused until one settles. Lower lanes.rootReserve or raise lanes.maxTotal; 0 turns the reserve off."
            ));
        }
        return Some(format!(
            "lanes.maxTotal: {max_total} lanes are already running (lanes.maxTotal = {max_total}); no new lane is admitted until one settles. Raise lanes.maxTotal, 0 is unlimited."
        ));
    }
    let parent = parent?;
    (parent.running_children >= parent.count).then(|| {
        format!(
            "{key}: this lane's brief states {key} = {count}, and {running} of its children are already running; the spawn is refused until one settles. Raise {key} for this seat's briefs to allow more.",
            key = parent.key,
            count = parent.count,
            running = parent.running_children,
        )
    })
}

/// The refusal for a spawn that would take the daemon and its running lanes to `lanes.cpuBudgetPercent`
/// or past it, `None` when it may run. `budget` 0 is off. Both readings are percent of one core.
pub(crate) fn cpu_budget_refusal(daemon: f32, lanes: f32, budget: u32) -> Option<String> {
    let total = daemon + lanes;
    (budget != 0 && f64::from(total) >= f64::from(budget)).then(|| {
        format!(
            "lanes.cpuBudgetPercent: the daemon and its lanes use {total:.1}% of one core (daemon {daemon:.1}%, lanes {lanes:.1}%), at or above lanes.cpuBudgetPercent = {budget}; no new lane is admitted until the load falls. Raise lanes.cpuBudgetPercent, 0 is off."
        )
    })
}

/// A turn the daemon will not queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused {
    pub waiting: usize,
    pub max_queued: usize,
}

impl fmt::Display for Refused {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "every running slot is busy and {} turns already wait (daemon.maxQueuedTurns)",
            self.waiting
        )
    }
}
