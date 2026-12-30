use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::{GroupGuard, Pgid, owners, register, remove_record, start_time, termed, tracked};

/// What a guard and its release handles agree on. `Ended` is final: the guard has stopped the
/// group or been dropped, so its id may be reused and must never be tracked again.
#[derive(Default, PartialEq, Eq)]
pub(super) enum Hold {
    #[default]
    Armed,
    Released,
    Ended,
}

pub(super) type SharedHold = Arc<Mutex<Hold>>;

/// Groups released to outlive their lane, which the lane stop spares. An id stays until it is
/// registered again, so members that outlive a released leader are spared too.
static RELEASED: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());

pub(super) fn released() -> MutexGuard<'static, BTreeSet<i32>> {
    RELEASED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock(hold: &SharedHold) -> MutexGuard<'_, Hold> {
    hold.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Lets a service's group outlive this process. Kept beside its guard: `release` disarms the
/// guard so its drop skips the kill, and untracks the group so `kill_all` does not sweep it. Who
/// started the group stays known (`started_by`) for as long as it lives.
/// `retrack` undoes that while the guard still owns the group.
pub struct GroupRelease {
    pgid: Pgid,
    hold: SharedHold,
    starter: Option<Option<String>>,
}

impl GroupRelease {
    /// Lets the group outlive this process and its lane: disarms its guard and untracks the group.
    pub fn release(&self) {
        let mut hold = lock(&self.hold);
        if *hold == Hold::Armed {
            *hold = Hold::Released;
            stop_sweeping(self.pgid.0);
            released().insert(self.pgid.0);
        }
    }

    /// Arms the guard again and tracks a released group. Does nothing once the guard has ended.
    pub fn retrack(&self) {
        let mut hold = lock(&self.hold);
        if *hold == Hold::Released {
            *hold = Hold::Armed;
            register(self.pgid.0, self.starter.as_ref());
        }
    }
}

/// `untrack` for a group that lives on: no sweep or reap ends it, and its starter is kept.
fn stop_sweeping(pgid: i32) {
    tracked().remove(&pgid);
    termed().remove(&pgid);
    let start = start_time(pgid);
    if let Some(entry) = owners().get_mut(&pgid) {
        entry.released = Some(start);
    }
    remove_record(pgid);
}

impl GroupGuard {
    /// A handle that can release this group from outside the task that holds its guard.
    pub fn release_handle(&self) -> GroupRelease {
        GroupRelease { pgid: self.pgid, hold: Arc::clone(&self.hold), starter: self.starter.clone() }
    }

    pub(super) fn hold(&self) -> MutexGuard<'_, Hold> {
        lock(&self.hold)
    }

    /// Ends a guard that is not armed, so no later `retrack` takes its group. True when it did.
    pub(super) fn end_if_released(&self) -> bool {
        let mut hold = self.hold();
        let released = *hold != Hold::Armed;
        if released {
            *hold = Hold::Ended;
        }
        released
    }
}
