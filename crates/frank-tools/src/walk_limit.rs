//! The limits on `find`'s and `grep`'s directory walks: how many walk at once in this process
//! (`tools.walkConcurrency`) and how long each may run (`tools.walkDeadlineSecs`).

use std::future::Future;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use frank_settings::tool_tuning::ToolTuning;
use frank_tool_api::output::Notices;
use frank_tool_trait::types::AgentToolResult;
use serde_json::json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// One slot per running walk, shared by every `find` and `grep` of the process.
static WALKS: OnceLock<Arc<Semaphore>> = OnceLock::new();

/// Sizes the walk slots of this process. The first call wins; a process that never calls it takes
/// the size its first walk was built with.
pub fn limit_walks(max: NonZeroUsize) {
    walks(max);
}

fn walks(max: NonZeroUsize) -> &'static Arc<Semaphore> {
    WALKS.get_or_init(|| Arc::new(Semaphore::new(max.get().min(Semaphore::MAX_PERMITS))))
}

#[derive(Clone, Copy)]
pub(crate) struct WalkLimit {
    concurrency: NonZeroUsize,
    deadline_secs: NonZeroU64,
}

impl WalkLimit {
    pub(crate) fn new(tools: &ToolTuning) -> Self {
        Self {
            concurrency: tools.walk_concurrency,
            deadline_secs: tools.walk_deadline_secs,
        }
    }

    /// Waits for a walk slot; `None` when cancelled first. The permit belongs in the walking
    /// thread, so the slot stays taken until the walk itself ends, and the holder must not ask for
    /// a second one.
    pub(crate) async fn acquire(self, cancel: &CancellationToken) -> Option<WalkSlot> {
        if cancel.is_cancelled() {
            return None;
        }
        let walks = walks(self.concurrency);
        if let Ok(permit) = Arc::clone(walks).try_acquire_owned() {
            return Some(WalkSlot {
                permit,
                waited: None,
            });
        }
        let asked = Instant::now();
        tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            // The semaphore is never closed, so this never fails.
            permit = Arc::clone(walks).acquire_owned() => permit.ok().map(|permit| WalkSlot {
                permit,
                waited: Some(asked.elapsed()),
            }),
        }
    }

    /// Extra permits for helper threads of the walk that already holds its slot: one per free
    /// walk slot beyond its own, up to this process's walk concurrency. They come from the same
    /// semaphore as the walk's own slot, so helper threads never take the process past the
    /// `tools.walkConcurrency` bound. A helper thread drops its permit when it ends.
    pub(crate) fn helper_permits(self) -> Vec<OwnedSemaphorePermit> {
        let walks = walks(self.concurrency);
        let mut held = Vec::new();
        for _ in 1..self.concurrency.get() {
            match Arc::clone(walks).try_acquire_owned() {
                Ok(permit) => held.push(permit),
                Err(_) => break,
            }
        }
        held
    }

    /// The deadline of a walk that starts now.
    pub(crate) fn deadline(self) -> Deadline {
        Deadline(Instant::now().checked_add(Duration::from_secs(self.deadline_secs.get())))
    }

    /// Says that the deadline cut a walk short. `advice` ends the line.
    pub(crate) fn note(self, notices: &mut Notices, advice: &str) {
        let secs = self.deadline_secs;
        notices.add(
            format!(
                "Walk deadline tools.walkDeadlineSecs ({secs} s) reached, so results are partial. {advice}"
            ),
            "walkDeadlineReached",
            json!(secs),
        );
    }
}

/// A taken walk slot.
pub(crate) struct WalkSlot {
    pub(crate) permit: OwnedSemaphorePermit,
    /// How long the call waited for it; `None` when a slot was free.
    pub(crate) waited: Option<Duration>,
}

/// Puts the wait for a slot, in milliseconds, in `details.walkWaitMs` of the call's result. The
/// model does not read it, and a call that did not wait has no such key.
pub(crate) fn record_wait(result: &mut AgentToolResult, waited: Option<Duration>) {
    if let Some(waited) = waited {
        let millis = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX);
        result.details.get_or_insert_with(|| json!({}))["walkWaitMs"] = json!(millis);
    }
}

/// When a walk must stop; `None` is a time too far off to name.
#[derive(Clone, Copy)]
pub(crate) struct Deadline(Option<Instant>);

impl Deadline {
    pub(crate) fn instant(self) -> Option<Instant> {
        self.0
    }

    pub(crate) fn passed(self) -> bool {
        self.0.is_some_and(|end| Instant::now() >= end)
    }

    /// `future`'s output, or `None` when the deadline comes first.
    pub(crate) async fn bound<F: Future>(self, future: F) -> Option<F::Output> {
        match self.0 {
            Some(end) => tokio::time::timeout_at(end.into(), future).await.ok(),
            None => Some(future.await),
        }
    }
}
