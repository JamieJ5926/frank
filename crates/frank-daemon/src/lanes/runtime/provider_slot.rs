//! The provider permit one lane run holds against `providers.<name>.maxConcurrentLanes`. It is released
//! while the lane waits for children or jobs and taken back before its next model request. A lane moved by
//! `frank lane model` counts against the cap of the provider it was moved to.

use super::*;
use crate::lanes::outage::provider_of_model;
use frank_agent::agent::RequestHold;
use frank_settings::providers::ProviderLanesSettings;
use frank_tools_lanes::tools::{hub, task, vibe, wait};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(super) struct ProviderSlot {
    runtime: Rc<LaneRuntime>,
    lane: String,
    /// The model the run launched on, `None` when nothing named one.
    launched: Option<String>,
    permit: RefCell<Option<OwnedSemaphorePermit>>,
    /// False once the run ended: the chat may outlive it, and a later `hold` must take nothing.
    open: Cell<bool>,
}

/// The run's ownership of its slot: the drop gives the permit back however the run ends, even while
/// clones of the slot remain.
pub(super) struct RunSlot(pub(super) Rc<ProviderSlot>);

impl Drop for RunSlot {
    fn drop(&mut self) {
        self.0.open.set(false);
        self.0.release();
    }
}

/// The `queued:` action of a lane waiting on a full provider, and its `Counts::slot_queued` mark. The drop puts
/// the earlier action back, after a permit or a dropped wait, unless something else has replaced the text since.
/// It also restarts the stall clock of a lane that had made an event, so the time queued does not count.
struct Queued<'a> {
    slot: &'a ProviderSlot,
    text: String,
    prior: String,
}

impl<'a> Queued<'a> {
    fn begin(slot: &'a ProviderSlot, provider: &str) -> Self {
        let text = format!("queued: {provider} is at its maxConcurrentLanes cap");
        let mut orch = slot.runtime.orch.borrow_mut();
        let prior = orch.lane(&slot.lane).map(|row| row.action.clone()).unwrap_or_default();
        orch.set_action(&slot.lane, text.clone());
        slot.set_wait(Some(format!(
            "queued for a provider slot: {provider} is at its maxConcurrentLanes cap"
        )));
        if let Some(counts) = slot.runtime.counts.borrow_mut().get_mut(&slot.lane) {
            counts.slot_queued = true;
        }
        Self { slot, text, prior }
    }
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        self.slot.set_wait(None);
        if let Some(counts) = self.slot.runtime.counts.borrow_mut().get_mut(&self.slot.lane) {
            counts.slot_queued = false;
            counts.last_event_at = counts.last_event_at.map(|_| now_ms());
        }
        let mut orch = self.slot.runtime.orch.borrow_mut();
        if orch.lane(&self.slot.lane).is_some_and(|row| row.action == self.text) {
            orch.set_action(&self.slot.lane, std::mem::take(&mut self.prior));
        }
    }
}

impl ProviderSlot {
    /// The provider the lane runs on and its cap semaphore, which the first lane on the provider creates.
    /// The model pinned on the row counts, else the one the run launched on. `None` is an uncapped provider.
    fn limit(&self) -> Option<(String, Arc<Semaphore>)> {
        let pinned = self
            .runtime
            .orch
            .borrow()
            .lane(&self.lane)
            .and_then(|row| row.launch_model.clone());
        let model = pinned.or_else(|| self.launched.clone())?;
        let provider = provider_of_model(&model);
        let cap = self
            .runtime
            .settings
            .get::<ProviderLanesSettings>()
            .0
            .get(provider)?
            .max_concurrent_lanes?;
        let semaphore = Arc::clone(
            self.runtime
                .provider_limits
                .borrow_mut()
                .entry(provider.to_owned())
                .or_insert_with(|| Arc::new(Semaphore::new(cap.get()))),
        );
        Some((provider.to_owned(), semaphore))
    }

    /// Ends once the lane no longer runs on the provider `semaphore` caps.
    async fn moved_off(&self, semaphore: &Arc<Semaphore>) {
        loop {
            // Made before the row is read, so a move between the two still wakes it.
            let moved = self.runtime.lane_moved.notified();
            if self
                .limit()
                .is_none_or(|(_, now)| !Arc::ptr_eq(&now, semaphore))
            {
                return;
            }
            moved.await;
        }
    }

    /// Takes the permit, waiting for one when the provider is full. A no-op while it is held. A lane that
    /// was moved gives back the permit of the provider it left, and one that waits goes on to the new
    /// provider at once. Dropping the wait leaves no permit, no admission wait and no `queued:` action behind.
    ///
    /// A run takes its group permit first and never gives it back early, then this one. That cannot
    /// deadlock: no holder of a provider permit waits for a group permit, and a lane waiting on its
    /// children has released its provider permit.
    pub(super) async fn hold(&self) {
        while self.open.get() {
            let Some((provider, semaphore)) = self.limit() else {
                self.release();
                return;
            };
            let held = self
                .permit
                .borrow()
                .as_ref()
                .is_some_and(|permit| Arc::ptr_eq(permit.semaphore(), &semaphore));
            if held {
                return;
            }
            self.release();
            let room = semaphore.available_permits() > 0;
            let _queued = (!room).then(|| Queued::begin(self, &provider));
            let _wait = AdmissionWait::begin(&self.runtime, &self.lane, room);
            tokio::select! {
                // The provider semaphores are never closed, so the acquire cannot fail.
                Ok(permit) = Arc::clone(&semaphore).acquire_owned() => {
                    if self.open.get() {
                        *self.permit.borrow_mut() = Some(permit);
                    }
                    return;
                }
                () = self.moved_off(&semaphore) => {}
            }
        }
    }

    fn set_wait(&self, reason: Option<String>) {
        if let Some(counts) = self.runtime.counts.borrow_mut().get_mut(&self.lane) {
            counts.provider_wait = reason;
        }
    }

    pub(super) fn release(&self) {
        self.permit.borrow_mut().take();
    }

    /// Releases the permit when `event` starts a tool call that blocks on other lanes or jobs, also one
    /// made inside another tool (`eval`): no model request is sent while it runs, and `request_hold`
    /// takes the permit back before the next one.
    pub(super) fn release_on_wait(&self, chat: &Chat, event: &AgentEvent) {
        let AgentEvent::ToolExecutionStart { tool_name, args, .. } = event else {
            return;
        };
        let name = tool_name.as_str();
        let is_wait = |key: &str| args.get(key).and_then(|value| value.as_str()) == Some("wait");
        let blocks = name == wait::NAME.as_str()
            || name == vibe::WAIT.as_str()
            || (name == task::NAME.as_str() && LaneRuntime::task_wait(args, chat).is_some())
            || (name == hub::NAME.as_str() && is_wait("op"))
            || (name == frank_tools::jobs::NAME.as_str() && is_wait("action"));
        if blocks {
            self.release();
        }
    }

    /// The wait the chat takes before each model request.
    pub(super) fn request_hold(self: &Rc<Self>) -> RequestHold {
        let slot = Rc::clone(self);
        Rc::new(move || -> Pin<Box<dyn Future<Output = ()>>> {
            let slot = Rc::clone(&slot);
            Box::pin(async move { slot.hold().await })
        })
    }
}

/// `hold`, given up when the run is cancelled.
pub(super) async fn retake(slot: &ProviderSlot, cancel: &CancellationToken) {
    tokio::select! {
        () = slot.hold() => {}
        () = cancel.cancelled() => {}
    }
}

impl LaneRuntime {
    /// The slot of a run launched on `model`. It holds nothing while the lane's provider has no cap.
    pub(super) fn provider_slot(self: &Rc<Self>, lane: &str, model: Option<&str>) -> RunSlot {
        RunSlot(Rc::new(ProviderSlot {
            runtime: Rc::clone(self),
            lane: lane.to_owned(),
            launched: model.map(str::to_owned),
            permit: RefCell::new(None),
            open: Cell::new(true),
        }))
    }
}
