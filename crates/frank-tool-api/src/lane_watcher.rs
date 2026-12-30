//! The lane seam the `jobs` and `wait` tools read through. The child lanes a run supervises are
//! owned by the crate that runs them: `frank-tools-lanes` implements this trait over its own
//! registry (unit 9.12), with the owner its waits drain under captured inside the implementation.
//! This crate names no child id, so the base tools crate does not depend on the lane crate. A run
//! with no lanes supplies no watcher; the call site passes `None`, and no implementation stands in.

use tokio::sync::watch;

pub trait LaneWatcher {
    /// How many settled child results are waiting for this agent to drain.
    fn pending_results(&self) -> usize;

    /// A channel whose value changes each time a child settles. A wait subscribes to it and checks
    /// `pending_results` again on each change.
    fn settled_watch(&self) -> watch::Receiver<u64>;
}
