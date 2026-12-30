//! The `task.maxConcurrency` slots of one spawner's group, with a limit the newest spawn moves.
//!
//! A `tokio` semaphore cannot take back a permit that is out, so a lowered limit would not hold. Here
//! the limit and the count of permits out are one state: raising the limit admits waiting lanes at
//! once, lowering it stops no running lane and admits none until fewer than the new limit run.
//!
//! Source: none (new code)

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use anyhow::{Context, Result};
use frank_settings::task::TaskSettings;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{AdmissionWait, LaneRuntime, queued};

pub(super) struct GroupSlots {
    state: Mutex<State>,
}

struct State {
    /// 0 for no limit.
    limit: usize,
    running: usize,
    /// The waiting lanes, first come first served.
    line: VecDeque<oneshot::Sender<GroupPermit>>,
}

impl State {
    fn has_room(&self) -> bool {
        self.limit == 0 || self.running < self.limit
    }
}

/// One lane's slot, given back on drop.
pub(super) struct GroupPermit(Option<Arc<GroupSlots>>);

impl Drop for GroupPermit {
    fn drop(&mut self) {
        if let Some(slots) = self.0.take() {
            let mut state = slots.lock();
            state.running -= 1;
            slots.admit(&mut state);
        }
    }
}

impl GroupSlots {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                limit,
                running: 0,
                line: VecDeque::new(),
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn admit(self: &Arc<Self>, state: &mut State) {
        while state.has_room() {
            let Some(waiter) = state.line.pop_front() else {
                return;
            };
            state.running += 1;
            if let Err(mut refused) = waiter.send(GroupPermit(Some(Arc::clone(self)))) {
                // The wait was dropped. Disarmed, as its drop would take the lock held here.
                refused.0 = None;
                state.running -= 1;
            }
        }
    }

    /// Whether the limit moved.
    fn set_limit(self: &Arc<Self>, limit: usize) -> bool {
        let mut state = self.lock();
        let moved = state.limit != limit;
        state.limit = limit;
        self.admit(&mut state);
        moved
    }

    fn limit(&self) -> usize {
        self.lock().limit
    }

    pub(super) fn has_room(&self) -> bool {
        self.lock().has_room()
    }

    /// Takes the slot of a lane that already runs, above the limit if it was lowered.
    pub(super) fn hold(self: &Arc<Self>) -> GroupPermit {
        self.lock().running += 1;
        GroupPermit(Some(Arc::clone(self)))
    }

    /// Joins the line when first polled.
    pub(super) async fn acquire(self: Arc<Self>) -> Result<GroupPermit, oneshot::error::RecvError> {
        let (waiter, granted) = oneshot::channel();
        {
            let mut state = self.lock();
            state.line.push_back(waiter);
            self.admit(&mut state);
        }
        granted.await
    }
}

impl LaneRuntime {
    /// The slots of the group a new spawn belongs to, and the group with the limit it now has.
    /// A new spawn's limit replaces a live group's, in the saved starts too. A continued lane (a revive by anyone, a resume or a
    /// move) may carry an old limit, so its limit only makes a group that is gone.
    pub(super) fn group_slots(
        &self,
        concurrency: Option<(String, usize)>,
        continued: bool,
    ) -> Option<(Arc<GroupSlots>, (String, usize))> {
        let (group, limit) = concurrency?;
        let slots = self.join_group((group.clone(), limit));
        if !continued && slots.set_limit(limit) {
            self.resave_limit(&group, limit);
        }
        let group = (group, slots.limit());
        Some((slots, group))
    }

    /// The group of a revive that names none, as `frank lane revive` does: its origin's.
    pub(super) fn origin_group(&self, origin: &str) -> Option<(String, usize)> {
        let session = self
            .orch
            .borrow()
            .lane_or_archived(origin)?
            .session
            .clone()?;
        Some(self.continued_group(session))
    }

    /// The slots of a group, made at this limit by its first live lane and otherwise left as they are.
    pub(super) fn join_group(&self, (group, limit): (String, usize)) -> Arc<GroupSlots> {
        let mut groups = self.task_limits.borrow_mut();
        groups.retain(|_, slots| slots.strong_count() > 0);
        if let Some(existing) = groups.get(&group).and_then(Weak::upgrade) {
            return existing;
        }
        let slots = GroupSlots::new(limit);
        groups.insert(group, Arc::downgrade(&slots));
        slots
    }

    /// The group of a lane the daemon revives or moves itself, at the limit of the daemon's own
    /// settings, which [`Self::group_slots`] uses only when the group is gone at the lane's start.
    pub(super) fn continued_group(&self, group: String) -> (String, usize) {
        (group, self.settings.get::<TaskSettings>().max_concurrency)
    }

    /// Waits for a permit of the lane's group; `None` when cancelled.
    pub(super) async fn group_permit(
        &self,
        lane: &str,
        slots: Arc<GroupSlots>,
        cancel: &CancellationToken,
    ) -> Result<Option<GroupPermit>> {
        // A lane restored at a restart already holds its place in the line (`restore_places`).
        let place = self.restored_places.borrow_mut().remove(lane);
        let _wait = AdmissionWait::begin(self, lane, slots.has_room());
        let acquire = async move {
            let granted = match place {
                Some(queued::Place::Held(permit)) => return Ok(Some(permit)),
                Some(queued::Place::Waiting(place)) => {
                    place.await.context("joining the restored group admission wait")?
                }
                None => slots.acquire().await,
            };
            Ok(Some(granted.context("group admission ended before granting a slot")?))
        };
        tokio::select! {
            permit = acquire => match permit {
                Err(_) if cancel.is_cancelled() => Ok(None),
                result => result,
            },
            () = cancel.cancelled() => Ok(None),
        }
    }
}
