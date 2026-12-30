//! How many turns the daemon runs at once, and how many may wait.
//!
//! A turn past `daemon.maxRunningTurns` waits for a slot instead of being refused, so a session
//! stuck on a slow provider delays its own queued turns rather than failing a burst of prompts. A
//! turn past `daemon.maxQueuedTurns` waiting is refused, so one client cannot grow the wait
//! without bound.
//!
//! Source: old Frank `crates/frank-daemon/src/admission.rs` at cd5a1377ec8, the `Admission` type
//! and `Refused` only (the pause and lane-cap refusals stay with the daemon, and its accessors and
//! `would_refuse` are left out: nothing here reads them). Reshaped: the two caps are constructor
//! arguments read from `frank_rpc::daemon::Limits`, not settings, and the waiting counter is the
//! queue cap rather than a report only.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// A slot held for as long as one turn runs. Nothing reads the permit: dropping it is what frees
/// the slot.
#[derive(Debug)]
pub struct Admitted {
    _permit: OwnedSemaphorePermit,
}

#[derive(Clone)]
pub struct Admission {
    slots: Arc<Semaphore>,
    waiting: Arc<AtomicUsize>,
    max_queued: usize,
}

impl Admission {
    pub fn new(max_running: usize, max_queued: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(max_running.clamp(1, Semaphore::MAX_PERMITS))),
            waiting: Arc::new(AtomicUsize::new(0)),
            max_queued,
        }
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
