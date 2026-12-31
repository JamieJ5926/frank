//! The lane pool. The next ready `pending` unit of the program's orch store launches on [`super::LaneRuntime`]'s spawn path, with the unit's brief file as its goal; its state moves to `running`.
//! A unit is ready when its brief exists and failed launches are under `lanes.refillRetryCap`. The top-up is level-triggered (after every settle, start and tick), launching at most one unit per run so load lag cannot overshoot.
//! With `lanes.refillTarget` above 0 it also requires distinct top-level units (`pool_running`) under target, reached one unit per tick.
//! One top-up pass runs at a time: each trigger during a pass owes one more pass after it.
//!
//! An `in-flight` unit with no live lane closes as `failed` naming its branch only when no roster row at all carries its label. A unit the store holds `running` with no live lane (a restart left it) goes back to `pending` at start, unless a `Running` roster row carries its label (its lane is still being admitted) or a revivable one does: that casualty is held for `frank lane revive`.
//! A tick releases a running unit with no live lane when no roster row of its label is `Running`, `Unknown`, or revivable: a settled, non-revivable row no longer holds it, and a `Completed` row's release counts no attempt, since that lane finished.
//! A lane's settle closes its unit as `done` or `failed`; a pool lane that settles
//! `failed` counts one attempt. A unit whose lane dies with no settle (a `running` or `in-flight` unit with no live lane) takes
//! its last lane error's verdict: an outage end (provider capacity, rate limit, quota, credit or unreachable, or a machine that stopped answering)
//! closes the unit `failed` uncounted; a daemon-restart end puts it back to `pending` uncounted; any other counts one attempt.
//! A failed launch re-arms itself after `lanes.refillRetryMs`, and the next tick retries it too. A refusal admission gives the
//! launch (a provider out of credit, the disk floor) holds the unit unclaimed instead, so the retries
//! write no failed row.
//!
//! A launched unit's owner row (`unit-owners.tsv`) names its lane; each tick rewrites the rows to
//! the live lanes of the units a lane runs, so a row goes once its lane is no longer live or its unit settles.
//! A pending unit whose label a live lane already carries is never launched again: the pool marks it running to match that lane. A pending unit whose issue number a live lane runs is skipped.
//!
//! Before a unit is claimed the refill seat's model is checked against `lanes.refillDenyModels`,
//! and the local day's spend against `lanes.refillMaxUsd` and `lanes.refillMaxTokens`. A tripped
//! spend cap pauses the pool until the next local midnight; a cap not yet reached becomes the
//! spawned lane's USD budget.
//!
//! The measurements are the ones the build gate and the panel already read: load, free bytes. Build slots are not a launch gate (an earlier issue); `lanes.refillMaxWaiting` holds the next unit while builds wait. A failed probe is skipped and named in the log.
//! `lanes.refill` and `lanes.refillTarget` are re-read from the settings files at the start of each top-up pass, so turning the pool on or off, or moving its target, counts without a restart.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use frank_lanes::children::{LaneSpawn, SpawnBudget, WidthCap};
use frank_settings::daemon::DaemonSettings;
use frank_settings::gate::GateSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::program::ProgramSettings;
use frank_settings::task::TaskSettings;
use frank_types::LaneTrigger;
use frank_tools_lanes::tools::task::land::Landing;
use frank_loader::brief::{Width, WidthCounts, WidthLaunch, width_line};
use frank_orch::pool::{self, Close};
use frank_rpc::daemon::paused;

use super::refill_guard::model_allowed;
use super::refill_hold::{hold_refused, release_stale_holds};
use super::refill_spend::spend_budget;
use super::unit_seat::brief_and_seat;
pub(crate) use super::refill_spend::{
    DailyVerdict, LocalDay, SpendCache, cached_day_spend, ceiling_set, daily_spend_view,
    daily_verdict,
};
pub use super::refill_spend::{refresh_daily_spend, warm_daily_spend};
use super::runtime::LaneRuntime;
use crate::orch::LaneOutcome;
use crate::orch::budget::Budget;
use crate::orch::registry::Lane;

mod finish;

/// How often a failed put-back retries the store lock, and how many times. The CLI holds the
/// lock for one command's length, so a short retry outlives it.
const RELEASE_RETRY: Duration = Duration::from_millis(250);
const RELEASE_ATTEMPTS: u32 = 3;

/// Orders this daemon's refill store work now that the writes that flush run on the blocking pool.
/// The store's lock file does not wait, and `refill-held.tsv` has no lock at all, so two writers of
/// this process would fail or overwrite each other. A top-up holds it from its first store read to
/// its claim and again after the spawn; a settle holds it for its close; a retry task holds it for
/// one attempt; the idle check's read holds it too, and the start reconcile holds it for its reads and
/// writes. Only those wait on it, as tasks: the event loop never blocks on it. It is never held across
/// a retry's sleep or a spawn. A store read or close takes the guard into its blocking job, so a
/// dropped caller cannot free it under a running write.
static STORE_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Runs `job` on the blocking pool, so its disk flushes stay off the event loop. The caller holds
/// [`STORE_GATE`].
async fn store_job<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(job)
        .await
        .unwrap_or_else(|error| Err(format!("the store job did not finish: {error}")))
}

/// Waits for the store work that holds [`STORE_GATE`] or is queued for it, then keeps the gate for the
/// rest of the process, so no later store work starts. Every exit calls it: `process::exit` and exec do
/// not wait for [`store_job`]'s thread. A second call returns once the first has the gate.
pub(crate) async fn close_store() {
    static CLOSED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    CLOSED
        .get_or_init(|| async { std::mem::forget(STORE_GATE.lock().await) })
        .await;
}

/// Where the top-up stands. One pass runs at a time; each trigger that lands during a pass owes one
/// more pass after it, so N settles that free N slots launch N units, one per pass.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Pass {
    #[default]
    Idle,
    Running {
        owed: u32,
    },
}

/// Returns the pass flag to `Idle` when dropped, so a panic in a pass cannot stop the pool.
struct PassGuard<'a>(&'a Cell<Pass>);

impl Drop for PassGuard<'_> {
    fn drop(&mut self) {
        self.0.set(Pass::Idle);
    }
}

/// Launch the next ready unit when the settings, the store and the machine allow it. Runs on the
/// daemon's event loop after a settle, after a start, and on each `lanes.refillTickSecs` tick.
/// A call while a pass runs only owes the running pass one more pass; the running pass does those runs.
pub async fn top_up(rt: &Rc<LaneRuntime>) {
    let pass = rt.refill_pass();
    match pass.get() {
        Pass::Idle => pass.set(Pass::Running { owed: 0 }),
        Pass::Running { owed } => {
            pass.set(Pass::Running { owed: owed + 1 });
            return;
        }
    }
    let _guard = PassGuard(pass);
    loop {
        top_up_once(rt).await;
        match pass.get() {
            Pass::Running { owed: 0 } | Pass::Idle => return,
            Pass::Running { owed } => pass.set(Pass::Running { owed: owed - 1 }),
        }
    }
}

/// Run a top-up on its own task, so the caller (the serve loop or a settle) never waits for a launch.
pub fn spawn_top_up(rt: &Rc<LaneRuntime>) {
    let rt = Rc::clone(rt);
    crate::slow_step::spawn_named("refill_top_up", async move { top_up(&rt).await });
}

/// A refill tick: spawns a top-up unless a pass is already in flight, which the tick skips. The next
/// tick is the retry, so a skipped tick loses nothing.
pub fn tick(rt: &Rc<LaneRuntime>) {
    if rt.refill_pass().get() == Pass::Idle {
        spawn_top_up(rt);
    }
}

/// One top-up pass: see [`top_up`].
async fn top_up_once(rt: &Rc<LaneRuntime>) {
    // Read first, so nothing `room`'s callers check before it can go stale across this await.
    let waiting = builds_waiting(rt).await;
    // The verdict is this pass's: a pass that holds nothing clears it, so `frank lane list` never
    // prints a hold that is no longer true.
    rt.refill_verdict().replace(None);
    let refill = rt.refill_switch().refresh().await;
    // Taken before the first store read, so no settle changes the store under this pass's snapshot: a
    // refused head's hold is never read as stale.
    let mut gate = STORE_GATE.lock().await;
    let run = matches!(refill, Ok(true)) && !rt.is_stopping() && !paused(rt.daemon_dir());
    // The tick's store reads run off the loop. The claim below is a compare-and-set on the store,
    // so a unit another process moved after this read is not launched.
    let mut store = match store_root(rt) {
        Ok(Some(root)) => {
            let daemon_dir = rt.daemon_dir().to_path_buf();
            let agent_dir = rt.agent_dir().to_path_buf();
            let read = tokio::task::spawn_blocking(move || {
                // The read can claim the pool, a write, so the gate goes with it.
                let read = read_store(&root, &daemon_dir, &agent_dir, run);
                (gate, root, read)
            })
            .await;
            match read {
                Ok((back, root, read)) => {
                    gate = back;
                    Some((root, read))
                }
                Err(error) => {
                    eprintln!("frank-daemon: refill: reading the store: {error}");
                    return;
                }
            }
        }
        Ok(None) => None,
        Err(error) => {
            if run {
                eprintln!("frank-daemon: refill: {error}");
            }
            return;
        }
    };
    if let Some((
        root,
        StoreRead {
            owns: Ok(true),
            units: Some(units),
            ..
        },
    )) = &store
    {
        sync_owners(rt, root, units);
    }
    let lanes = rt.settings().get::<LanesSettings>();
    // Before anything releases or launches, and with refill off too: a settle's close may have been
    // dropped on a held store lock.
    if let Some((
        root,
        StoreRead {
            owns: Ok(true),
            units: Some(units),
            ..
        },
    )) = &mut store
    {
        let closes = finish::settled_closes(rt, units);
        if !closes.is_empty() {
            // The writes run off the loop, as a settle's do, and take the gate with them.
            let dir = root.clone();
            let cap = lanes.refill_retry_cap;
            let written = tokio::task::spawn_blocking(move || {
                let settled = finish::write_closes(&dir, closes, cap);
                (gate, settled)
            })
            .await;
            let settled = match written {
                Ok((back, settled)) => {
                    gate = back;
                    settled
                }
                Err(error) => {
                    eprintln!("frank-daemon: refill: closing a unit: {error}");
                    return;
                }
            };
            finish::forget_landings(&settled);
            if settled.failed {
                arm(rt, retry_delay(lanes));
            }
            // The next pass reads what the closes wrote. A close that wrote nothing owes none.
            if !settled.closed.is_empty() {
                spawn_top_up(rt);
                return;
            }
            units.retain(|unit| !settled.units.contains(&unit.id));
        }
    }
    // A stop or a pause may have landed during the read.
    if !run || rt.is_stopping() || paused(rt.daemon_dir()) {
        if let Err(error) = refill {
            rt.refill_verdict().replace(Some(Err(error)));
        }
        return;
    }
    let Some((
        root,
        StoreRead {
            owns,
            units: Some(units),
            attempts,
        },
    )) = store
    else {
        return;
    };
    match owns {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            eprintln!("frank-daemon: refill: {error}");
            arm(rt, retry_delay(lanes));
            return;
        }
    }
    // This wait sits ahead of every read of the roster below, so none of those decisions spans it.
    let store = root.clone();
    let holds = store_job(move || {
        let held = release_stale_holds(&store, &units);
        Ok((units, held))
    })
    .await;
    let (units, held) = match holds {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("frank-daemon: refill: {error}");
            arm(rt, retry_delay(lanes));
            return;
        }
    };
    // A pause or a stop may have arrived during the wait.
    if rt.is_stopping() || paused(rt.daemon_dir()) {
        return;
    }
    let live = rt.live_lanes();
    // One unit-audit.tsv read for the pass. Sharing it is safe: the release writes rows only for
    // running and in-flight units, and the landed close looks up only failed and blocked ones.
    let audit = pool::Audit::new(&root);
    if let Some(wait) = release_dropped(rt, &root, &live, &units, &audit) {
        arm(rt, wait);
    }
    close_landed(rt, &root, &units, &audit);
    let Some(attempts) = attempts else {
        arm(rt, retry_delay(lanes));
        return;
    };
    let held = match held {
        Ok(held) => held,
        Err(error) => {
            eprintln!("frank-daemon: refill: reading the store: {error}");
            arm(rt, retry_delay(lanes));
            return;
        }
    };
    let ready = match ready_units(
        &root,
        lanes,
        &live,
        rt.brief_skipped(),
        &units,
        &attempts,
        &held,
    ) {
        Ok(ready) => ready,
        Err(error) => {
            eprintln!("frank-daemon: refill: reading the store: {error}");
            arm(rt, retry_delay(lanes));
            return;
        }
    };
    // No ready unit: report why nothing is pending; measure no room, arm no retry (next tick retries).
    let Some(head) = ready.first() else {
        rt.refill_verdict()
            .replace(no_pending_verdict(&units).map(Err));
        return;
    };
    // Guards judge the head's seat via its brief's playbook; an unreadable brief has none and passes through.
    let seat = brief_and_seat(lanes, &root, &head.brief, false)
        .ok()
        .map(|(_, seat)| seat);
    if let Some(seat) = &seat
        && !lanes.refill_deny_models.is_empty()
        && !model_allowed(rt, lanes, seat, &head.id)
    {
        rt.refill_verdict()
            .replace(Some(Err("model denied".to_owned())));
        return;
    }
    let budget = match spend_budget(rt, lanes) {
        Ok(Some(budget)) => budget,
        // The pause is logged and armed for the next local midnight.
        Ok(None) => return,
        Err(error) => {
            eprintln!("frank-daemon: refill: reading the day's spend: {error:#}");
            arm(rt, retry_delay(lanes));
            return;
        }
    };
    // `lanes.refillTarget` 0 is off; otherwise launch only while distinct top-level units are under it. Either way `lanes.rootReserve` holds.
    let target = rt.refill_switch().target() as usize;
    let hold = (target > 0)
        .then(|| pool_running(rt, &units, &live))
        .filter(|running| pool_room(target, *running) == 0)
        .map(|running| format!("{running} of target {target} pool units running"))
        .or_else(|| crate::admission::pool_reserve_hold(rt.orch().running_count(), lanes, rt));
    if let Some(hold) = hold {
        rt.refill_verdict().replace(Some(Err(hold)));
        return;
    }
    // A refused launch (credit/disk) waits unclaimed until it clears, avoiding failed rows; a
    // non-refusal (unresolvable seat) is the launch's to report.
    if let Some(seat) = &seat
        && let Err(refusal) = rt.local_refusal(None, None, &[], seat, false)
        && refusal.refused
    {
        rt.refill_verdict().replace(Some(Err(refusal.message)));
        arm(rt, retry_delay(lanes));
        return;
    }
    let verdict = room(rt, lanes, waiting);
    rt.refill_verdict().replace(Some(verdict.clone()));
    if let Err(reason) = verdict {
        eprintln!("frank-daemon: refill: holding unit {}: {reason}", head.id);
        arm(rt, retry_delay(lanes));
        return;
    }
    for (i, unit) in ready.iter().enumerate() {
        let denied = i > 0 && !lanes.refill_deny_models.is_empty() && brief_and_seat(lanes, &root, &unit.brief, false).ok().is_some_and(|(_, s)| !model_allowed(rt, lanes, &s, &unit.id));
        if denied { rt.refill_verdict().replace(Some(Err("model denied".to_owned()))); return; }
        let (store, id) = (root.clone(), unit.id.clone());
        match store_job(move || pool::claim_for(&store, &id, "")).await {
            Ok(true) => {
                // A lane for this unit or its issue may have started during the claim's wait.
                let live = rt.live_lanes();
                if let Some(lane) = live_lane(unit, &live) {
                    eprintln!(
                        "frank-daemon: refill: unit {} is already run by lane {lane}; not launched again",
                        unit.id
                    );
                } else if let Some(lane) = issue_lane(unit, &live) {
                    let error = format!("lane {lane} already runs its issue");
                    release_claim(rt, lanes, &root, &unit.id, error);
                } else {
                    // A spawn can take long, and a settle must not wait for it.
                    drop(gate);
                    launch(rt, lanes, &root, unit, budget).await;
                }
                return;
            }
            // Another writer claimed the unit between the read and the flip; the next one waits.
            Ok(false) => continue,
            Err(error) if error.contains("refusing a competing claim") => {
                eprintln!("frank-daemon: refill: claiming unit {}: {error}", unit.id);
                continue;
            }
            Err(error) => {
                eprintln!("frank-daemon: refill: claiming unit {}: {error}", unit.id);
                arm(rt, retry_delay(lanes));
                return;
            }
        }
    }
}

/// The orch store directory `program.store` names, or `None` when no store is set. The store
/// resolves the way every other reader of `program.store` resolves it: `~` expands, a relative
/// path goes against the directory the daemon runs in.
fn store_root(rt: &LaneRuntime) -> Result<Option<PathBuf>, String> {
    let Some(store) = rt
        .settings()
        .get::<ProgramSettings>()
        .store
        .clone()
        .map(|store| store.trim().to_owned())
        .filter(|store| !store.is_empty())
    else {
        return Ok(None);
    };
    let cwd = std::env::current_dir()
        .map_err(|_| "no working directory to launch a unit in".to_owned())?;
    frank_fs::path_utils::resolve_to_cwd(&store, &cwd)
        .map(Some)
        .map_err(|error| format!("resolving the store: {error:#}"))
}

/// `lanes.refillRetryCap = 0` leaves the cap off, so every failed unit is retried.
fn under_retry_cap(attempts: u32, cap: u32) -> bool {
    cap == 0 || attempts < cap
}

/// The live lane carrying `unit`: the LAST live lane with its label, matching the owner sync
/// (`store.rs` `unit_owners_sync` retains then pushes, so the last duplicate-label row wins).
/// A pending unit whose issue number a live lane runs is skipped until that lane finishes.
fn live_lane<'a>(unit: &pool::Unit, live: &'a [(String, String)]) -> Option<&'a str> {
    live.iter().rev().find(|(_, label)| *label == unit.id).map(|(lane, _)| lane.as_str())
}

/// The issue number a unit or lane name names under any scheme (`issue-<N>`, `i<N>-<slug>`, `redo-i<N>-<slug>`).
/// Matches tools/refill-bridge.py unit_number: regex `(?:issue-|redo-i|i)(\d+)(?:-|$)`.
fn issue_number(name: &str) -> Option<u32> {
    let rest = name
        .strip_prefix("issue-")
        .or_else(|| name.strip_prefix("redo-i"))
        .or_else(|| name.strip_prefix('i'))?;
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    let after_digits = &rest[digits_len..];
    if !after_digits.is_empty() && !after_digits.starts_with('-') {
        return None;
    }
    rest[..digits_len].parse::<u32>().ok()
}

/// The live lane that already runs the issue of `unit`, if any.
fn issue_lane<'a>(unit: &pool::Unit, live: &'a [(String, String)]) -> Option<&'a str> {
    let number = issue_number(&unit.id)?;
    live.iter()
        .find(|(_, label)| issue_number(label) == Some(number))
        .map(|(lane, _)| lane.as_str())
}

/// Distinct top-level units holding a slot: parentless roster rows naming a store unit, per [`holds_slot`], deduped by unit id so child/second lanes never inflate it.
/// `live` is the live running lanes (`LaneRuntime::live_lanes`).
fn pool_running(rt: &LaneRuntime, units: &[pool::Unit], live: &[(String, String)]) -> usize {
    let parked = rt.parked_lanes();
    let orch = rt.orch();
    let mut counted: BTreeSet<&str> = BTreeSet::new();
    for row in &orch.roster() {
        // Only top-level rows count; child lanes are not a second slot-holder.
        if row.parent.is_some() {
            continue;
        }
        let unit = row
            .label
            .as_deref()
            .and_then(|label| units.iter().find(|unit| unit.id == label));
        let is_live = live.iter().any(|(lane, _)| *lane == row.id);
        let is_parked = parked.contains(&row.id);
        // Only rows nothing else decides reach the reviver check; a refused row never resumes, so holds no slot.
        let resumable = !is_live
            && !is_parked
            && unit.is_some_and(|unit| unit.state == pool::RUNNING)
            && rt.revive_refusal(row).is_none();
        if holds_slot(unit, is_live, is_parked, resumable)
            && let Some(unit) = unit
        {
            counted.insert(unit.id.as_str());
        }
    }
    counted.len()
}

/// Whether a roster row holds a pool slot. `unit` is the store unit its label names, if any: a row under any other label is not a pool lane. A live lane holds its slot whatever its unit's state, a parked lane (paused for a revive) holds its slot, and a restart-stopped lane the reviver would continue (`resumable`) holds its slot while its unit stays `running`; every other settled lane frees its slot.
fn holds_slot(unit: Option<&pool::Unit>, live: bool, parked: bool, resumable: bool) -> bool {
    let Some(unit) = unit else {
        return false;
    };
    live || parked || (resumable && unit.state == pool::RUNNING)
}

/// The launches the pool has room for under `target`, never below zero.
fn pool_room(target: usize, running: usize) -> usize {
    target.saturating_sub(running)
}

/// Flip a pending unit whose lane is live to `running`, so the store matches the lane and the
/// lane's settle closes it. A writer that moved it first is left as it is.
fn adopt_live_lane(root: &Path, id: &str, lane: &str) {
    match pool::claim_for(root, id, lane) {
        Ok(true) => {
            eprintln!(
                "frank-daemon: refill: skipping unit {id}: lane {lane} already runs it; marked running"
            )
        }
        Ok(false) => {}
        Err(error) => {
            eprintln!("frank-daemon: refill: marking unit {id} running for lane {lane}: {error}")
        }
    }
}

/// What one tick reads from the store.
struct StoreRead {
    owns: Result<bool, String>,
    units: Option<Vec<pool::Unit>>,
    attempts: Option<Vec<(String, u32)>>,
}

/// One tick's store reads, for a blocking thread. A pool that will launch (`run`) reads the units
/// and the failed launches, then takes its claim on the pool once the units read. One that will not
/// only syncs the owner rows, which guard the units its lanes still run: it reads the owner file,
/// and the units only when this daemon owns the pool.
fn read_store(root: &Path, daemon_dir: &Path, agent_dir: &Path, run: bool) -> StoreRead {
    let read_units = || match pool::units(root) {
        Ok(units) => Some(units),
        Err(error) => {
            eprintln!("frank-daemon: refill: reading the store: {error}");
            None
        }
    };
    if !run {
        let owns = owns_pool_at(root, daemon_dir, agent_dir, false);
        let units = if matches!(owns, Ok(true)) {
            read_units()
        } else {
            None
        };
        return StoreRead {
            owns,
            units,
            attempts: None,
        };
    }
    // The two reads stay independent: a bad attempts sidecar must not drop a good units
    // snapshot, or a tick would skip the owner sync and the stranded release.
    let units = read_units();
    let attempts = match pool::attempts_rows(root) {
        Ok(attempts) => Some(attempts),
        Err(error) => {
            eprintln!("frank-daemon: refill: reading the store: {error}");
            None
        }
    };
    let owns = if units.is_some() {
        owns_pool_at(root, daemon_dir, agent_dir, true)
    } else {
        Ok(false)
    };
    StoreRead {
        owns,
        units,
        attempts,
    }
}

/// Rewrite the owner rows to the live pool lanes. Only the pool's owner calls this.
fn sync_owners(rt: &LaneRuntime, root: &Path, units: &[pool::Unit]) {
    let live = rt.live_lanes();
    if let Err(error) = pool::sync_unit_owners_from(root, units, &live, std::process::id()) {
        eprintln!("frank-daemon: refill: syncing the unit owner rows: {error}");
    }
}

/// Put a `running` unit with no live lane back to `pending`, and say whether it did. The release is
/// the store's compare-and-set, so a unit another writer moved is left alone. It counts no attempt:
/// the caller decides whether the strand is the unit's failure.
pub(super) fn release_running(root: &Path, id: &str) -> bool {
    match pool::release(root, id) {
        Ok(true) => {
            eprintln!("frank-daemon: refill: unit {id} was running with no lane; back to pending");
            true
        }
        Ok(false) => false,
        Err(error) => {
            eprintln!("frank-daemon: refill: unit {id} stayed running with no lane: {error}");
            false
        }
    }
}

/// Close an `in-flight` unit with no live lane as `failed`, naming its branch, and say whether it
/// did. It counts no attempt: the caller decides.
fn fail_in_flight(root: &Path, unit: &pool::Unit) -> bool {
    let note = if !unit.branch.is_empty() {
        format!("in-flight with no lane: branch {}", unit.branch)
    } else {
        "in-flight with no lane: no branch recorded".to_owned()
    };
    match pool::fail_in_flight(root, &unit.id, &note) {
        Ok(true) => {
            eprintln!(
                "frank-daemon: refill: unit {} was in-flight with no lane; failed, branch {}",
                unit.id, unit.branch
            );
            true
        }
        Ok(false) => false,
        Err(error) => {
            eprintln!("unit {} stayed in-flight with no lane: {error}", unit.id);
            false
        }
    }
}

/// On a tick, release or close every unit with no live lane and no roster row holding its label. A `running` unit is held only by a `Running`/`Unknown`/revivable row; a `Completed` row's release counts no attempt. Returns `Some(wait)` for a young unit deferred by the 15 s grace.
fn release_dropped(rt: &LaneRuntime, root: &Path, live: &[(String, String)], units: &[pool::Unit], audit: &pool::Audit) -> Option<Duration> {
    let orch = rt.orch();
    let roster = orch.roster();
    let workspace = rt.workspace_root();
    let held: Vec<&str> = roster
        .iter()
        .filter(|row| {
            matches!(
                row.state,
                frank_types::LaneState::Running | frank_types::LaneState::Unknown
            ) || row.revivable_in(workspace)
        })
        .filter_map(|row| row.label.as_deref())
        .collect();
    let all_roster_labels: Vec<&str> = roster
        .iter()
        .filter_map(|row| row.label.as_deref())
        .collect();
    // Each roster row's label, lane and error, in lane order: a unit's last row says why its lane ended.
    let ends: Vec<(&str, &str, &str)> = roster
        .iter()
        .filter_map(|row| {
            Some((
                row.label.as_deref()?,
                row.id.as_str(),
                row.error.as_deref().unwrap_or(""),
            ))
        })
        .collect();
    let completed: Vec<&str> = roster
        .iter()
        .filter(|row| row.state == frank_types::LaneState::Completed)
        .filter_map(|row| row.label.as_deref())
        .collect();
    let held_branches = running_branches(&roster);
    let running_branches: Vec<&str> = held_branches.iter().map(String::as_str).collect();
    let cap = rt.settings().get::<LanesSettings>().refill_retry_cap;
    let remaining = release_dropped_units(root, units, live, &held, &all_roster_labels, &completed, &running_branches, cap, &ends, audit);
    remaining.filter(|ms| *ms > 0).map(|ms| Duration::from_millis(ms as u64))
}

/// The branches the running lanes of `roster` hold. A row takes its branch at the first bash end (`set_head`),
/// so a write lane that has not run bash yet holds the branch it commits to, `frank/lane/<id>`.
fn running_branches(roster: &[std::borrow::Cow<'_, Lane>]) -> Vec<String> {
    roster
        .iter()
        .filter(|row| row.state == frank_types::LaneState::Running)
        .filter_map(|row| match &row.branch {
            Some(branch) => Some(branch.clone()),
            None if row.write => Some(super::git_peer::workspace_branch(row.branch.as_deref(), &row.id)),
            None => None,
        })
        .collect()
}

/// Whether a lane's error says an outage ended it, not the unit: a provider at capacity, rate limiting,
/// out of quota or credit, unreachable past its wait, or a machine that stopped answering. Such a unit is
/// not its failure. A stream error or a quota body on a status other than 429 and 402 carries only the
/// provider's words, so those are read by the wording `frank-types` classifies provider errors with.
fn is_outage_end(error: &str) -> bool {
    super::revive::is_capacity_outage(error)
        || super::revive::is_credit_outage(error)
        || frank_types::quota_exceeded(error)
        || frank_types::transient_code(error) == Some(frank_types::FailureCode::RateLimited)
        || super::revive::is_unreachable_outage(error)
        || super::revive::is_lost_machine(error)
}

/// Close a running unit whose lane ended in an outage (see [`is_outage_end`]) as `failed`, counting no
/// attempt. A `failed` unit is not offered again by itself, so the pool does not launch a second copy of
/// its lane while the first may still run on the machine that was lost.
fn close_outage_end(root: &Path, id: &str, lane: &str) {
    match pool::finish(root, id, Close::Failed, lane) {
        Ok(true) => eprintln!(
            "frank-daemon: refill: unit {id} ended with lane {lane} in an outage; failed, not counted"
        ),
        Ok(false) => {}
        Err(error) => {
            eprintln!("frank-daemon: refill: unit {id} stayed running after lane {lane} ended: {error}");
        }
    }
}

pub(super) fn release_dropped_units(
    root: &Path,
    units: &[pool::Unit],
    live: &[(String, String)],
    held: &[&str],
    all_roster_labels: &[&str],
    completed: &[&str],
    running_branches: &[&str],
    cap: u32,
    ends: &[(&str, &str, &str)],
    audit: &pool::Audit,
) -> Option<i64> {
    let mut remaining: Option<i64> = None;
    for unit in units
        .iter()
        .filter(|unit| {
            ((unit.state == pool::RUNNING && !held.contains(&unit.id.as_str()))
                || (unit.state == pool::IN_FLIGHT
                    && !all_roster_labels.contains(&unit.id.as_str())))
                && !live.iter().any(|(_, l)| *l == unit.id)
                && !(unit.state == pool::IN_FLIGHT
                    && running_branches.contains(&unit.branch.as_str()))
        })
    {
        // A young RUNNING unit is inside the grace: skip it (never fall through to `fail_in_flight`). One grace read per unit: deferring returns its remaining ms, so no second read can straddle expiry.
        let grace_ms = (unit.state == pool::RUNNING).then(|| audit.claim_grace_ms(&unit.id, 15));
        if let Some(ms) = grace_ms.filter(|ms| *ms > 0) {
            remaining = Some(remaining.map_or(ms, |min| min.min(ms)));
            continue;
        }
        // The lane that ended a running unit, from its last roster row with its label.
        let ended = (unit.state == pool::RUNNING)
            .then(|| ends.iter().rev().find(|(label, _, _)| *label == unit.id))
            .flatten()
            .map(|&(_, lane, error)| (lane, error));
        if let Some((lane, error)) = ended
            && is_outage_end(error)
        {
            close_outage_end(root, &unit.id, lane);
            continue;
        }
        // A restart strands the unit, which is not its failure: back to pending, no attempt counted.
        let restart = ended.is_some_and(|(_, error)| super::revive::is_restart_end(error));
        // A dead lane is the unit's failure, so a landed release counts one attempt; a `Completed` row's release counts none, as that lane finished.
        let released = if unit.state == pool::RUNNING { release_running(root, &unit.id) } else { fail_in_flight(root, unit) };
        if released && !restart && !(unit.state == pool::RUNNING && completed.contains(&unit.id.as_str())) {
            count_attempt(root, &unit.id, cap);
        }
    }
    remaining
}

/// Close each failed or blocked unit whose refused head landed, from landingsFile and the stale-batch record.
fn close_landed(rt: &LaneRuntime, root: &Path, units: &[pool::Unit], audit: &pool::Audit) {
    if !units
        .iter()
        .any(|unit| unit.state == pool::FAILED || unit.state == pool::BLOCKED)
    {
        return;
    }
    match landings_ledger(rt) {
        Ok(ledger) => close_landed_units(root, units, &ledger, audit),
        Err(error) => eprintln!("frank-daemon: refill: reading the landings ledger: {error}"),
    }
    rt.close_stale_landed_units(root, units, audit); // the batch lander never writes landingsFile
}

/// The landings ledger's text: `gate.landingsFile`, relative to the agent directory. A missing
/// ledger holds no landings.
fn landings_ledger(rt: &LaneRuntime) -> Result<String, String> {
    let path = rt.landings_path()?;
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// The audit's UTC timestamp as the local `YYYY-MM-DDTHH:MM:SS` the landings ledger writes.
fn local_second(utc: &str) -> Option<String> {
    DateTime::parse_from_rfc3339(utc).ok().map(|at| {
        at.with_timezone(&Local)
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string()
    })
}

/// Close each failed or blocked unit in root that its own refused head landed. A row closes a unit only when its refusal note names the READY head the row gated (column eleven) and the row was recorded after the unit entered its failed or blocked state, since a note can also quote origin/master, whose sha equals an older landing's gated head after a fast-forward. The newest matching row wins; a unit another writer moved since the read is left as it is.
fn close_landed_units(root: &Path, units: &[pool::Unit], ledger: &str, audit: &pool::Audit) {
    let rows: Vec<(&str, &str, &str, &str)> = ledger
        .lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split('\t').collect();
            Some((*cols.first()?, *cols.get(1)?, *cols.get(2)?, *cols.get(10)?))
        })
        .collect();
    for unit in units
        .iter()
        .filter(|unit| unit.state == pool::FAILED || unit.state == pool::BLOCKED)
    {
        let landed = rows.iter().rev().find_map(|&(at, id, sha, head)| {
            let named = head.get(..8).is_some_and(|head| unit.note.contains(head));
            (id == unit.id.as_str() && !sha.is_empty() && named).then_some((at, sha))
        });
        let Some((at, sha)) = landed else {
            continue;
        };
        let entered = match audit.entered_at(&unit.id, &unit.state) {
            Ok(Some(entered)) => local_second(entered),
            Ok(None) => None,
            Err(error) => {
                eprintln!(
                    "frank-daemon: refill: unit {} stayed failed: {error}",
                    unit.id
                );
                None
            }
        };
        let after_failure = entered
            .as_deref()
            .is_some_and(|entered| at.get(..19).is_some_and(|at| at > entered));
        if !after_failure {
            continue;
        }
        match pool::land_from(root, &unit.id, &unit.state, sha) {
            Ok(true) => eprintln!(
                "frank-daemon: refill: unit {} did not land, but its branch landed at {}; closed landed",
                unit.id,
                sha.get(..8).unwrap_or(sha)
            ),
            Ok(false) => {}
            Err(error) => eprintln!(
                "frank-daemon: refill: unit {} stayed failed: {error}",
                unit.id
            ),
        }
    }
}

/// The `pending` units a top-up may launch, in file order: no live lane carries the unit, no live lane already runs the same issue, the brief file exists, and the unit's failed launches are under `lanes.refillRetryCap`. A unit a live lane carries is adopted instead; one whose brief does not resolve is named once per daemon run through `skipped`, with its id and resolved path.
fn ready_units(
    root: &Path,
    lanes: &LanesSettings,
    live: &[(String, String)],
    skipped: &RefCell<BTreeSet<String>>,
    units: &[pool::Unit],
    attempts: &[(String, u32)],
    held: &[String],
) -> Result<Vec<pool::Unit>, String> {
    let mut ready = Vec::new();
    for unit in units.iter().filter(|unit| unit.state == pool::PENDING) {
        if let Some(lane) = live_lane(unit, live) {
            adopt_live_lane(root, &unit.id, lane);
            continue;
        }
        if let Some(lane) = issue_lane(unit, live) {
            let key = format!("{} {lane}", unit.id);
            if skipped.borrow_mut().insert(key) {
                let n = issue_number(&unit.id).unwrap_or(0);
                eprintln!(
                    "frank-daemon: refill: skipping unit {}: lane {lane} already runs issue {n}",
                    unit.id
                );
            }
            continue;
        }
        if !brief_exists(root, &unit.brief) {
            if skipped.borrow_mut().insert(unit.id.clone()) {
                eprintln!(
                    "frank-daemon: refill: skipping unit {}: no brief file at {}",
                    unit.id,
                    pool::resolve_brief(root, &unit.brief).display()
                );
            }
            continue;
        }
        if held.contains(&unit.id) {
            if skipped.borrow_mut().insert(format!("held {}", unit.id)) {
                eprintln!(
                    "frank-daemon: refill: skipping unit {}: its READY head was refused and is held",
                    unit.id
                );
            }
            continue;
        }
        if under_retry_cap(
            pool::attempt_count(attempts, &unit.id),
            lanes.refill_retry_cap,
        ) {
            ready.push(unit.clone());
        }
    }
    Ok(ready)
}

/// Describe why no unit can launch when the store holds no pending unit. Returns `None`
/// when any unit is `pending`.
fn no_pending_verdict(units: &[pool::Unit]) -> Option<String> {
    if units.iter().any(|u| u.state == pool::PENDING) {
        return None;
    }
    let n = |s: &str| units.iter().filter(|u| u.state == s).count();
    Some(format!(
        "no pending unit: {} in-flight, {} failed, {} needs-verify, {} blocked",
        n(pool::IN_FLIGHT),
        n(pool::FAILED),
        n(pool::NEEDS_VERIFY),
        n(pool::BLOCKED)
    ))
}

/// The daemon directory as the owner sidecar names it: canonical when the path resolves, else as
/// given.
fn daemon_identity(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

/// The daemon this process is: its daemon dir and its pid.
fn this_daemon(daemon_dir: &Path) -> pool::Owner {
    pool::Owner {
        dir: daemon_identity(daemon_dir),
        pid: std::process::id(),
    }
}

/// Whether `me` owns the store's lane pool. The pool belongs to the daemon named in `refill-owner`; only the owner runs the start reconcile and the top-up. A scratch daemon (`eligible` false) never claims or takes over a store outside the temp dir, while a store under it is its own; only an eligible refill-on daemon claims an unowned store (`claim`) or takes over a dead owner's pool, and the same daemon dir after a restart refreshes the pid.
fn owns_pool_as(
    root: &Path,
    me: &pool::Owner,
    claim: bool,
    eligible: bool,
) -> Result<bool, String> {
    if !eligible {
        return Ok(false);
    }
    // The claim is a compare-and-set against the text read here: a daemon that loses the race
    // gets `false` and leaves the pool to the winner.
    let text = pool::owner_text(root)?;
    match pool::parse_owner_text(&text)? {
        None if claim => pool::set_owner_if(root, &text, me),
        None => Ok(false),
        Some(owner) if owner.dir == me.dir => {
            // A refresh that loses the race means another daemon took the pool over: not ours.
            if owner.pid != me.pid && !pool::set_owner_if(root, &text, me)? {
                return Ok(false);
            }
            Ok(true)
        }
        Some(owner) if !owner.alive() && claim => pool::set_owner_if(root, &text, me),
        Some(_) => Ok(false),
    }
}

/// The owner check from the daemon's two directories, for a thread that cannot hold the runtime.
fn owns_pool_at(
    root: &Path,
    daemon_dir: &Path,
    agent_dir: &Path,
    claim: bool,
) -> Result<bool, String> {
    owns_pool_as(
        root,
        &this_daemon(daemon_dir),
        claim,
        // The live pool is never under the temp dir, so a scratch copy of the live settings still
        // cannot claim or take it over.
        !frank_settings::daemon::is_scratch(agent_dir) || frank_settings::daemon::is_scratch(root),
    )
}

/// Whether this daemon may claim a store that no daemon owns: refill is on. Whether it is allowed
/// to is decided in `owns_pool_as` (a scratch daemon never is).
fn may_claim(rt: &LaneRuntime) -> bool {
    rt.refill_switch().on()
}

/// What the idle check's off-loop reads of the store have found.
#[derive(Default)]
struct IdleRead {
    /// A read is on a blocking thread; the next one waits for it.
    reading: Cell<bool>,
    /// When the last finished read started, and whether it found a ready unit.
    found: Cell<Option<(Instant, bool)>>,
    /// The units those reads have already named as skipped.
    skipped: RefCell<BTreeSet<String>>,
}

thread_local! { static IDLE_READ: Rc<IdleRead> = Rc::default(); }

/// True when the idle exit has to wait for the pool: refill is on and the last read of the store
/// found a ready unit, or no recent read says otherwise. The check itself reads nothing from the
/// store: it starts the next read on a blocking thread.
pub(crate) fn pool_has_ready(rt: &LaneRuntime) -> bool {
    if !rt.refill_switch().on() {
        return false;
    }
    let Ok(Some(root)) = store_root(rt) else {
        return false;
    };
    let state = IDLE_READ.with(Rc::clone);
    let found = state.found.get();
    if !state.reading.replace(true) {
        read_ready(rt, root, Rc::clone(&state));
    }
    // A read may write the store. While a pass, a settle or a read has it, the pool is not quiet.
    if STORE_GATE.try_lock().is_err() {
        return true;
    }
    // The check does not run while turns or lanes are in flight, so an older read may predate
    // units added since. Two check periods cover one read's way back to the next check.
    let daemon = rt.settings().get::<DaemonSettings>();
    let period =
        Duration::from_secs(daemon.heartbeat_secs).max(Duration::from_millis(daemon.idle_tick_ms));
    found.is_none_or(|(at, ready)| ready || at.elapsed() > period * 2)
}

/// One read of the store for [`pool_has_ready`], off the loop. A store that cannot be read, or that
/// another daemon's pool owns, holds no ready unit. It adopts no live lane's unit: the top-up does.
fn read_ready(rt: &LaneRuntime, root: PathBuf, state: Rc<IdleRead>) {
    let lanes = rt.settings().get::<LanesSettings>().clone();
    let daemon_dir = rt.daemon_dir().to_path_buf();
    let agent_dir = rt.agent_dir().to_path_buf();
    let live = rt.live_lanes();
    let skipped = state.skipped.take();
    crate::slow_step::spawn_named("refill_idle_read", async move {
        let gate = STORE_GATE.lock().await;
        let started = Instant::now();
        let read = tokio::task::spawn_blocking(move || {
            let _gate = gate;
            let skipped = RefCell::new(skipped);
            let ready = || -> Result<bool, String> {
                if !owns_pool_at(&root, &daemon_dir, &agent_dir, true)? {
                    return Ok(false);
                }
                let mut units = pool::units(&root)?;
                units.retain(|unit| live_lane(unit, &live).is_none());
                let attempts = pool::attempts_rows(&root)?;
                let held = pool::held(&root)?;
                ready_units(&root, &lanes, &live, &skipped, &units, &attempts, &held)
                    .map(|ready| !ready.is_empty())
            };
            let ready = ready().unwrap_or(false);
            (ready, skipped.into_inner())
        })
        .await;
        match read {
            Ok((ready, skipped)) => {
                state.skipped.replace(skipped);
                state.found.set(Some((started, ready)));
            }
            Err(error) => eprintln!("frank-daemon: refill: reading the store: {error}"),
        }
        state.reading.set(false);
    });
}

/// The running or pending unit a settling lane closes. A lane labelled with its unit's id closes that unit; a
/// retry lane labelled `<unit>-b` or `<unit>-c` closes the one unit whose id is `<unit>` or
/// starts with `<unit>-`. `None` when no unit matches, or when the prefix matches more than one.
fn running_unit_id<'a>(candidates: &'a [pool::Unit], label: &str) -> Option<&'a str> {
    if let Some(unit) = candidates.iter().find(|unit| unit.id == label) {
        return Some(unit.id.as_str());
    }
    let base = label.strip_suffix("-b").or_else(|| label.strip_suffix("-c"))?;
    let mut matches = candidates.iter().filter(|unit| {
        unit.id == base || unit.id.strip_prefix(base).is_some_and(|rest| rest.starts_with('-'))
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(first.id.as_str())
}

/// The close a finished pool unit takes: `landed` with the sha when its head landed, `failed` with the reason when the lander refused it, else `done` when the lane completed and `failed` on any other outcome.
fn close_for(outcome: &LaneOutcome, landing: Option<&Landing>) -> Close {
    match landing {
        Some(Landing::Landed { sha, .. }) => Close::Landed(sha.clone()),
        Some(Landing::Refused { reason, .. }) => Close::Refused(reason.clone()),
        None => match outcome {
            LaneOutcome::Completed => Close::Done,
            LaneOutcome::Failed(_) | LaneOutcome::Cancelled(_) | LaneOutcome::Budget(_) => {
                Close::Failed
            }
        },
    }
}

/// The one settle-time inbox writer in the lane turn code (an earlier issue and an earlier issue). It closes the pool
/// unit a finished lane ran (`close_unit`, which leaves the unit's completion pointer in the orchestrate
/// inbox), then posts the daemon inbox item a stop owes the user (`inbox::post_settle`). `report` is the
/// lane's report when the settle ended a running lane and is not a carried wake; `None` posts no item.
pub async fn settle_inbox(
    rt: &Rc<LaneRuntime>,
    lane: &str,
    label: &str,
    outcome: &LaneOutcome,
    landing: Option<&Landing>,
    report: Option<&str>,
    restarting: bool,
) {
    // A lane the daemon restarts keeps its pool unit: the restart carries the unit's label and runs it on.
    if !restarting {
        close_unit(rt, lane, label, outcome, landing).await;
    }
    if let Some(report) = report {
        crate::inbox::post_settle(lane, Some(report), landing).await;
    }
    // A reviewer's FAIL on this lane's head comes back to the lane once, on its own saved session, so
    // it repairs what was found instead of the unit being dropped as refused. The bound is one round:
    // `take_rework_round` writes its marker before the rework lane starts.
    if let Some((word, findings)) = landing.and_then(Landing::held_review_verdict) {
        rt.rework_refused_review(lane, &word, &findings).await;
    }
}

/// Close the unit a finished lane ran (see `close_for`) and leave its completion pointer in the inbox.
/// Not gated on refill, so a unit already running is closed whatever the setting.
async fn close_unit(
    rt: &Rc<LaneRuntime>,
    lane: &str,
    label: &str,
    outcome: &LaneOutcome,
    landing: Option<&Landing>,
) {
    if label.is_empty() {
        return;
    }
    let root = match store_root(rt) {
        Ok(Some(root)) => root,
        Ok(None) => return,
        Err(error) => {
            eprintln!("frank-daemon: refill: {error}");
            return;
        }
    };
    let close = close_for(outcome, landing);
    // An outage (see `is_outage_end`) is not the unit's fault, so it spends no refill attempt.
    let counts = matches!(close, Close::Failed)
        && !matches!(outcome, LaneOutcome::Cancelled(_))
        && !matches!(outcome, LaneOutcome::Failed(error) if is_outage_end(error));
    let cap = rt.settings().get::<LanesSettings>().refill_retry_cap;
    let (store, owner, name, wanted) = (root.clone(), lane.to_owned(), label.to_owned(), close.clone());
    let (daemon_dir, agent_dir) = (rt.daemon_dir().to_path_buf(), rt.agent_dir().to_path_buf());
    let gate = STORE_GATE.lock().await;
    let closed = store_job(move || {
        let _gate = gate;
        // Only the pool's owner closes a pool unit. A scratch daemon on a copy of the live settings
        // settles its own lanes, and a lane labelled with a unit id must not close the live unit.
        if !matches!(owns_pool_at(&store, &daemon_dir, &agent_dir, false), Ok(true)) {
            return Ok(None);
        }
        close_in_store(&store, &owner, &name, &wanted, counts, cap)
    })
    .await;
    let (id, first) = match closed {
        Ok(Some(retry)) => retry,
        Ok(None) => return,
        Err(error) => {
            finish::remember_landing(lane, &close);
            eprintln!("frank-daemon: refill: closing unit {label}: {error}");
            return;
        }
    };
    // A store-lock collision at settle leaves the unit `running` with its lane settled and no
    // lane left to close it, so the close is retried after the settle, as a failed release is.
    // The lane's row settles during the retries, so a pass may close the unit first: it must close it
    // as the landing decided.
    finish::remember_landing(lane, &close);
    let lane = lane.to_owned();
    crate::slow_step::spawn_named("refill_finish_retry", async move {
        let mut last = first;
        for _ in 1..RELEASE_ATTEMPTS {
            tokio::time::sleep(RELEASE_RETRY).await;
            let gate = STORE_GATE.lock().await;
            let (store, unit, owner, wanted) = (root.clone(), id.clone(), lane.clone(), close.clone());
            let finished = store_job(move || {
                let _gate = gate;
                finish_unit(&store, &owner, &unit, &wanted, counts, cap)
            });
            match finished.await {
                Ok(_) => {
                    forget_landing(lane);
                    return;
                }
                Err(error) => last = error,
            }
        }
        // A refused head is held, not retried: a blocked unit is never offered again until a person re-offers it.
        let state = match close {
            Close::Done => pool::DONE,
            Close::Landed(_) => pool::LANDED,
            Close::Failed => pool::FAILED,
            Close::Refused(_) => pool::BLOCKED,
        };
        eprintln!("frank-daemon: refill: unit {id} did not close as {state}: {last}");
    });
}

/// Drop what [`close_unit`] remembered of `lane`'s landing: its unit needs no later close.
fn forget_landing(lane: String) {
    finish::forget_landings(&finish::Settled {
        closed: vec![lane],
        ..Default::default()
    });
}

/// The store half of [`close_unit`], one blocking job: find the unit the lane labelled `label` ran
/// and close it. `Some((unit, error))` when the close itself failed and is owed a retry.
fn close_in_store(
    root: &Path,
    lane: &str,
    label: &str,
    close: &Close,
    counts: bool,
    cap: u32,
) -> Result<Option<(String, String)>, String> {
    // A lane whose label names no unit is not a pool lane. Checked first, so `finish` never meets
    // an unknown id. A retry lane can settle after its unit went back to `pending`, so pending
    // units are candidates too; a pending match is claimed for this lane before it is closed.
    let mut candidates = pool::running(root)?;
    candidates.extend(pool::pending(root)?);
    let Some(id) = running_unit_id(&candidates, label) else {
        return Ok(None);
    };
    if candidates
        .iter()
        .any(|unit| unit.id == id && unit.state == pool::PENDING)
        && !pool::claim_for(root, id, lane)?
    {
        return Ok(None);
    }
    Ok(finish_unit(root, lane, id, close, counts, cap)
        .err()
        .map(|error| (id.to_owned(), error)))
}

/// Close the running unit `id` for `lane` and write what the close owes. `Ok(false)` when another
/// writer moved the unit first, so nothing was written.
fn finish_unit(
    root: &Path,
    lane: &str,
    id: &str,
    close: &Close,
    counts: bool,
    cap: u32,
) -> Result<bool, String> {
    let finished = pool::finish(root, id, close.clone(), lane)?;
    if finished {
        if counts {
            count_attempt(root, id, cap);
        }
        // A refused head is held, not retried.
        hold_refused(root, id, close);
    }
    Ok(finished)
}

/// Whether the store holds a running unit named `label`. The landing gate asks this before a lane
/// lands: a pool unit is settled by its lane's landing, so with `lanes.poolLand` off it must not
/// land. A store read error is logged and counts as running, so the lane does not land.
pub fn pool_unit_running(rt: &LaneRuntime, label: &str) -> bool {
    let root = match store_root(rt) {
        Ok(Some(root)) => root,
        Ok(None) => return false,
        Err(error) => {
            eprintln!("frank-daemon: refill: {error}");
            return true;
        }
    };
    match pool::running(&root) {
        Ok(units) => units.iter().any(|unit| unit.id == label),
        Err(error) => {
            eprintln!("frank-daemon: refill: {error}");
            true
        }
    }
}

/// Put every unit the store holds `running` with no lane back to `pending`, unless a revivable
/// roster row carries its label: that casualty is held for `frank lane revive`. A `Running` row holds
/// its unit too, live or still being admitted. Called once at start, as a task beside the serve loop
/// and before the start top-up: a restart leaves such a unit with no lane to settle it. Only the owner
/// runs this; a scratch daemon runs none of it. The owner check comes first and refreshes the owner's
/// pid, so it runs with no unit `running` too. The store's reads and its writes run on a blocking
/// thread, so a slow store holds up this task and not the loop. The lanes are looked at between the
/// two, since one may start while the store is read.
pub async fn reconcile_stranded(rt: &LaneRuntime) {
    let root = match store_root(rt) {
        Ok(Some(root)) => root,
        Ok(None) => return,
        Err(error) => {
            eprintln!("frank-daemon: refill: {error}");
            return;
        }
    };
    let gate = STORE_GATE.lock().await;
    let store = root.clone();
    let (daemon_dir, agent_dir) = (rt.daemon_dir().to_path_buf(), rt.agent_dir().to_path_buf());
    let claim = may_claim(rt);
    // The gate is kept to the end: resumed lanes settle beside this task, and their closes write the
    // same store.
    let read = store_job(move || {
        Ok(match owns_pool_at(&store, &daemon_dir, &agent_dir, claim) {
            Ok(true) => {
                let running = pool::running(&store)?;
                let audit = pool::Audit::new(&store);
                // The first lookup reads the file, so it is made here. Those on the loop find it in memory.
                if let Some(unit) = running.first() {
                    audit.claim_grace_ms(&unit.id, 15);
                }
                Ok((running, audit, gate))
            }
            // `None`: this daemon's pool does not own the store.
            Ok(false) => Err(None),
            Err(error) => Err(Some(error)),
        })
    })
    .await;
    let (running, audit, gate) = match read {
        Ok(Ok(read)) => read,
        Ok(Err(None)) => {
            eprintln!(
                "frank-daemon: refill: the store at {} is not owned by this daemon's pool; its running units are left as they are",
                root.display()
            );
            return;
        }
        Ok(Err(Some(error))) => {
            eprintln!("frank-daemon: refill: {error}");
            return;
        }
        Err(error) => {
            eprintln!("frank-daemon: refill: reading the store: {error}");
            return;
        }
    };
    let closes = finish::settled_closes(rt, &running);
    // Each unit no lane runs, with the revivable lane that holds it, if any.
    let stranded: Vec<(String, Option<String>)> = {
        // A restart's queued resumes have no live lane yet, but they are not stranded: releasing their
        // units here would let the refill start them a second time.
        let queued = rt.queued_resume_labels();
        let orch = rt.orch();
        let roster = orch.roster();
        let labelled = |row: &Lane, unit: &pool::Unit| row.label.as_deref() == Some(unit.id.as_str());
        running
            .iter()
            .filter(|unit| {
                // A lane has its `Running` row from its admission on, before it is live.
                !roster
                    .iter()
                    .any(|row| row.state == frank_types::LaneState::Running && labelled(row, unit))
                    && !(queued.contains(&unit.id) || audit.claim_grace_ms(&unit.id, 15) > 0)
            })
            .map(|unit| {
                let casualty = roster
                    .iter()
                    .find(|row| labelled(row, unit) && row.revivable_in(rt.workspace_root()));
                (unit.id.clone(), casualty.map(|row| row.id.clone()))
            })
            .collect()
    };
    let cap = rt.settings().get::<LanesSettings>().refill_retry_cap;
    let written = store_job(move || {
        let _gate = gate;
        let settled = finish::write_closes(&root, closes, cap);
        for (id, casualty) in stranded {
            // A unit whose lane finished before the restart is closed, not released.
            if settled.units.contains(&id) {
                continue;
            }
            if let Some(lane) = casualty {
                eprintln!(
                    "frank-daemon: refill: unit {id} held: lane {lane} is revivable; frank lane revive continues it"
                );
                continue;
            }
            // A restart strands the unit, which is not its failure: no attempt is counted.
            release_running(&root, &id);
        }
        Ok(settled)
    })
    .await;
    match written {
        Ok(settled) => finish::forget_landings(&settled),
        Err(error) => eprintln!("frank-daemon: refill: closing and releasing units: {error}"),
    }
}

async fn launch(
    rt: &Rc<LaneRuntime>,
    lanes: &LanesSettings,
    root: &Path,
    unit: &pool::Unit,
    budget: Budget,
) {
    let (brief, seat) = match brief_and_seat(lanes, root, &unit.brief, true) {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("frank-daemon: refill: unit {}: {error}", unit.id);
            let _gate = STORE_GATE.lock().await;
            put_back(rt, lanes, root, &unit.id, error);
            return;
        }
    };
    let Ok(cwd) = std::env::current_dir() else {
        let _gate = STORE_GATE.lock().await;
        put_back(
            rt,
            lanes,
            root,
            &unit.id,
            "no working directory to launch a unit in".to_owned(),
        );
        return;
    };
    let (width, width_cap) = refill_width(rt, lanes);
    // Read before the spawn below moves `brief` and `seat` into it (see `review_head` there).
    let review_head = (seat == lanes.review_seat || seat == lanes.verifier_seat)
        .then(|| {
            frank_archive::session_archive::head_sha_of(&brief)
                .ok()
                .flatten()
        })
        .flatten();
    let spawn = LaneSpawn {
        task: brief,
        verbatim: false,
        delegation: None, gate_handoff: false, result_check: false,
        approval_target: None,
        role: Some(seat),
        parent: None,
        label: unit.id.clone(),
        // Queued-at: when this unit was decided to run, where `launch` begins. The interval to `started_ms` is placement and setup, not pending time: a unit held by the refill holds above `launch` is stamped only when it finally starts. No stamp records queued_at_ms = started_ms.
        queued_at_ms: Some(frank_types::now_ms() as i64),
        model: None,
        model_grants: BTreeMap::new(),
        role_routes: BTreeMap::new(),
        chain: Vec::new(),
        thinking: None,
        approval_mode: None,
        priority: (!lanes.refill_priority.is_empty()).then(|| lanes.refill_priority.clone()),
        write: true,
        cwd: Some(cwd),
        hub_cwd: None,
        agent: None,
        concurrency: None,
        transcripts: None,
        resume: None,
        board: None,
        profile: None,
        machine: None,
        context: None,
        delegable: None,
        width,
        width_cap,
        reviewers: None,
        isolated: true,
        shared: false,
        tools: None,
        revive: None,
        budget: SpawnBudget::default(),
        report_to: None,
        trust: None,
        // The brief's head when this unit's seat reviews or verifies, read above before the
        // spawn moved `brief`; none on every other seat, as before.
        review_head,
    };
    let spawned = rt.spawn_lane(spawn, budget, Some(LaneTrigger::Pool)).await;
    // Every outcome writes the store. The pass is still running, so the next one sees the write.
    let _gate = STORE_GATE.lock().await;
    match spawned {
        Ok(lane) => {
            let (store, id, owner, pid) = (root.to_path_buf(), unit.id.clone(), lane.clone(), std::process::id());
            if let Err(error) = store_job(move || pool::set_unit_owner(&store, &id, &owner, pid)).await {
                eprintln!(
                    "frank-daemon: refill: unit {} runs as lane {lane} with no owner row: {error}",
                    unit.id
                );
            }
            eprintln!(
                "frank-daemon: refill: launched unit {} as lane {lane}",
                unit.id
            );
        }
        // Admission turned the spawn away (a pause, a ceiling, a cap, a cold cache): the unit did
        // not fail, so its failed-launch count stays where it is.
        Err(failure) if failure.refused => {
            eprintln!(
                "frank-daemon: refill: unit {} held by admission, back to pending: {}",
                unit.id, failure.message
            );
            rt.refill_verdict()
                .replace(Some(Err(failure.message.clone())));
            release_claim(rt, lanes, root, &unit.id, failure.message);
        }
        Err(failure) => {
            eprintln!(
                "frank-daemon: refill: launching unit {} failed, back to pending: {}",
                unit.id, failure.message
            );
            put_back(rt, lanes, root, &unit.id, failure.message);
        }
    }
}

/// The width a pool-launched unit's lane runs under, from `lanes.refillWidth`: the `width:` line its
/// brief states and the cap on the children it may run, read from the `task.width` counts. Empty
/// (the shipped value) gives neither, so the lane falls to the default width as before.
fn refill_width(rt: &Rc<LaneRuntime>, lanes: &LanesSettings) -> (Option<String>, Option<WidthCap>) {
    let Some(width) = Width::parse(&lanes.refill_width) else {
        return (None, None);
    };
    let counts = rt.settings().get::<TaskSettings>().width;
    let counts = WidthCounts {
        small: counts.small,
        med: counts.med,
        max: counts.max,
    };
    let line = width_line(&WidthLaunch {
        width,
        counts,
        seats: None,
    });
    let cap = WidthCap {
        key: format!("task.width.{}", width.name()),
        count: counts.of(width),
    };
    (Some(line), Some(cap))
}

/// Count one failed attempt for `id` and log if the cap is reached.
fn count_attempt(root: &Path, id: &str, cap: u32) {
    match pool::record_failed_launch(root, id) {
        Ok(count) if cap > 0 && count == cap => eprintln!(
            "frank-daemon: refill: unit {id} reached lanes.refillRetryCap ({count} failed attempts); the pool skips it from now on"
        ),
        Ok(_) => {}
        Err(counting) => {
            eprintln!("frank-daemon: refill: counting the failed launch of unit {id}: {counting}");
        }
    }
}

/// Put a claimed unit back to `pending` after its launch failed, and say so when the put-back
/// could not, because a unit left `running` with no lane is stranded until a human moves it.
fn put_back(rt: &Rc<LaneRuntime>, lanes: &LanesSettings, root: &Path, id: &str, error: String) {
    count_attempt(root, id, lanes.refill_retry_cap);
    release_claim(rt, lanes, root, id, error);
}

/// Release a claimed unit back to `pending` and re-arm the retry timer. `error` is the reason the
/// unit did not launch, named when the release itself fails.
fn release_claim(
    rt: &Rc<LaneRuntime>,
    lanes: &LanesSettings,
    root: &Path,
    id: &str,
    error: String,
) {
    match pool::release_for(root, id, "") {
        Ok(true) => {
            arm(rt, retry_delay(lanes));
        }
        Ok(false) => eprintln!(
            "frank-daemon: refill: unit {id} left as another writer made it after a failed launch: {error}"
        ),
        Err(first) => {
            // The store lock is held for one CLI command's length, so a short retry outlives it.
            // The retry sleeps off the event loop, the way the settle's git work does.
            let rt = Rc::clone(rt);
            let root = root.to_path_buf();
            let id = id.to_owned();
            crate::slow_step::spawn_named("refill_release_retry", async move {
                let mut last = first;
                for _ in 1..RELEASE_ATTEMPTS {
                    tokio::time::sleep(RELEASE_RETRY).await;
                    let _gate = STORE_GATE.lock().await;
                    match pool::release_for(&root, &id, "") {
                        Ok(true) => {
                            arm(&rt, retry_delay(rt.settings().get::<LanesSettings>()));
                            return;
                        }
                        Ok(false) => {
                            eprintln!(
                                "frank-daemon: refill: unit {id} left as another writer made it after a failed launch: {error}"
                            );
                            return;
                        }
                        Err(retry_error) => last = retry_error,
                    }
                }
                eprintln!(
                    "frank-daemon: refill: unit {id} stayed running after a failed launch: {last} (launch error: {error})"
                );
            });
        }
    }
}

/// `lanes.refillRetryMs` as the delay a settle that could not launch re-runs after.
pub(super) fn retry_delay(lanes: &LanesSettings) -> Duration {
    Duration::from_millis(u64::from(lanes.refill_retry_ms))
}

thread_local! { static ARMED: RefCell<HashMap<usize, (u64, std::time::Instant)>> = RefCell::new(HashMap::new()); }
/// Run `top_up` again after `delay`, one timer at a time: the earliest deadline wins, so a nearer
/// retry replaces a later wake (superseded sleepers check their generation and exit). Zero arms nothing.
pub(super) fn arm(rt: &Rc<LaneRuntime>, delay: Duration) {
    if delay.is_zero() { return; }
    let key = Rc::as_ptr(rt) as usize;
    let deadline = std::time::Instant::now() + delay;
    let generation = ARMED.with(|armed| {
        let mut armed = armed.borrow_mut();
        match armed.get(&key) {
            Some((_, pending)) if deadline >= *pending => None,
            Some((prev_gen, _)) => { let generation = prev_gen.wrapping_add(1); armed.insert(key, (generation, deadline)); Some(generation) }
            None => { armed.insert(key, (1, deadline)); Some(1) }
        }
    });
    let Some(generation) = generation else { return };
    rt.refill_armed().set(true);
    let rt = Rc::clone(rt);
    crate::slow_step::spawn_named("refill_armed_delay", async move {
        tokio::time::sleep(delay).await;
        let won = ARMED.with(|a| { let mut armed = a.borrow_mut();
            armed.get(&key).map(|(g, _)| *g) == Some(generation) && { armed.remove(&key); true } });
        if !won { return; }
        rt.refill_armed().set(false);
        if !rt.is_stopping() { top_up(&rt).await; }
    });
}

/// The machine's room for one more lane: disk over the floor, load under the ceiling, and, when `lanes.refillMaxWaiting` is set, fewer builds waiting for a build slot than that; the first failing measurement names itself. Slots are not a launch gate (an earlier issue): at 0 a Frank unit launches while every slot is taken and queues in `tools/build-slot.sh`; a nonzero key holds the next unit while that many builds wait.
fn room(rt: &Rc<LaneRuntime>, lanes: &LanesSettings, waiting: usize) -> Result<(), String> {
    let Some(slot_dir) = rt.slot_dir() else {
        return Err("gate.slotDir does not resolve".to_owned());
    };
    let gate = rt.settings().get::<GateSettings>();
    // The disk that matters is the one the builds write to, so the probe reads the slot dir's
    // volume and falls back to the temp dir when no build has run yet.
    let disk_dir = if slot_dir.is_dir() {
        slot_dir.clone()
    } else {
        std::env::temp_dir()
    };
    let disk = frank_loadbalance::disk::disk_floor(&disk_dir, gate.disk_floor_gb);
    if disk.is_short() {
        return Err(format!("disk under the floor: {disk}"));
    }
    if disk.free_bytes.is_none() {
        eprintln!("frank-daemon: refill: disk probe failed, skipping the disk check");
    }
    if let Some(load) = frank_loadbalance::local::load_average() {
        let threads = match thread::available_parallelism() {
            Ok(threads) => threads.get(),
            Err(error) => {
                eprintln!(
                    "frank-daemon: refill: thread count probe failed ({error}), skipping the load check"
                );
                0
            }
        };
        let factor = f64::from(lanes.refill_load_factor);
        // 0 leaves the load unchecked, the way `lanes.maxTotal = 0` leaves the lane count.
        if threads > 0 && factor > 0.0 {
            let ceiling = threads as f64 * factor;
            if load >= ceiling {
                return Err(format!(
                    "load {load:.2} at or above {ceiling:.0} ({threads} threads x {})",
                    lanes.refill_load_factor
                ));
            }
        }
    } else {
        eprintln!("frank-daemon: refill: load probe failed, skipping the load check");
    }
    if lanes.refill_max_waiting > 0 && waiting >= lanes.refill_max_waiting as usize {
        return Err(format!(
            "{waiting} builds are waiting for a build slot, at or above lanes.refillMaxWaiting = {}",
            lanes.refill_max_waiting
        ));
    }
    Ok(())
}

/// The builds waiting for a build slot, read off the daemon thread. 0, with nothing read, when
/// `lanes.refillMaxWaiting` is off.
async fn builds_waiting(rt: &LaneRuntime) -> usize {
    if rt.settings().get::<LanesSettings>().refill_max_waiting == 0 {
        return 0;
    }
    let Some(dir) = rt.slot_queue_dir() else {
        return 0;
    };
    tokio::task::spawn_blocking(move || crate::feed_queue::build_slot_waiting(&dir))
        .await
        .unwrap_or_default()
}

/// True when the unit's brief file exists. An absolute brief path is taken as it is; a relative
/// one is read against the store directory.
fn brief_exists(store_dir: &Path, brief: &str) -> bool {
    !brief.is_empty() && brief_path(store_dir, brief).is_some()
}

/// The resolved brief path when the file exists. The refill log names the same path
/// (`pool::resolve_brief`) whether or not the file exists.
pub(super) fn brief_path(store_dir: &Path, brief: &str) -> Option<PathBuf> {
    let path = pool::resolve_brief(store_dir, brief);
    path.is_file().then_some(path)
}

