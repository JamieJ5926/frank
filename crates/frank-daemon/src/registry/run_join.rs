//! Keeping hold of the turn tasks, so a drain waits for work that is still running instead of
//! exiting under it.
//!
//! A turn runs as its own local task. Dropping its handle would let a drain stop the process with
//! the turn unfinished, so the registry keeps every handle and the drain awaits them here. The
//! handles are awaited on the runtime that owns them: a blocking join on the daemon's single
//! thread could never let a turn finish.
//!
//! Source: old Frank `crates/frank_daemon/src/registry/run_join.rs` at b134a9536. Reshaped: the
//! daemon is one thread, so the off-runtime and `block_in_place` paths are dropped.

use std::cell::RefCell;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};

pub(super) struct RunJoiner {
    handles: RefCell<Vec<JoinHandle<()>>>,
}

impl RunJoiner {
    pub(super) fn new() -> Self {
        Self {
            handles: RefCell::new(Vec::new()),
        }
    }

    pub(super) fn push(&self, handle: JoinHandle<()>) {
        let mut handles = self.handles.borrow_mut();
        handles.retain(|existing| !existing.is_finished());
        handles.push(handle);
    }

    /// Await the turn tasks until they finish or `deadline` passes, then abort what is left and give
    /// the aborted tasks `abort_grace` to reach their end before their handles are left behind.
    pub(super) async fn join(&self, deadline: Duration, abort_grace: Duration) {
        let mut handles = std::mem::take(&mut *self.handles.borrow_mut());
        if handles.is_empty() {
            return;
        }
        await_until(&mut handles, Instant::now() + deadline).await;
        for handle in &handles {
            handle.abort();
        }
        await_until(&mut handles, Instant::now() + abort_grace).await;
    }
}

/// Await the handles until `until`, removing each that finishes: a finished handle must not be
/// polled again. The deadline is shared, so the order they are awaited in does not move the end.
async fn await_until(handles: &mut Vec<JoinHandle<()>>, until: Instant) {
    while let Some(handle) = handles.last_mut() {
        if timeout_at(until, handle).await.is_err() {
            return;
        }
        handles.pop();
    }
}
