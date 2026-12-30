//! The process-wide cap on tool process trees (`lanes.maxToolTrees`). A spawner takes one permit
//! before it starts a tree and holds it until that tree is stopped and reaped. No holder waits for
//! a second permit, so the cap cannot deadlock.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The semaphore and the cap it was built with.
static TOOL_TREES: OnceLock<(Arc<Semaphore>, usize)> = OnceLock::new();

/// Caps the tool process trees that run at once in this process. The first call wins; a process
/// that never calls it has no cap.
pub fn limit_tool_trees(max: usize) {
    let max = max.clamp(1, Semaphore::MAX_PERMITS);
    TOOL_TREES.get_or_init(|| (Arc::new(Semaphore::new(max)), max));
}

/// Takes the permit for one tree, `None` when there is no cap, and returns it with what is left of
/// `timeout` after the wait. The wait ends with an error when `timeout` runs out or `cancel` fires.
/// With a free permit nothing is awaited and `timeout` comes back as it was.
pub(crate) async fn acquire(
    timeout: Option<Duration>,
    cancel: &CancellationToken,
) -> Result<(Option<OwnedSemaphorePermit>, Option<Duration>)> {
    let Some((trees, max)) = TOOL_TREES.get() else {
        return Ok((None, timeout));
    };
    if let Ok(permit) = Arc::clone(trees).try_acquire_owned() {
        return Ok((Some(permit), timeout));
    }
    let began = Instant::now();
    let deadline = async {
        match timeout {
            Some(limit) => tokio::time::sleep(limit).await,
            None => std::future::pending().await,
        }
    };
    let permit = tokio::select! {
        biased;
        () = cancel.cancelled() => bail!("Command aborted"),
        () = deadline => bail!(
            "Command not started: lanes.maxToolTrees ({max}) tool process trees were still running \
             when the {}s timeout ran out",
            timeout.unwrap_or_default().as_secs_f64()
        ),
        permit = Arc::clone(trees).acquire_owned() => permit.context("the tool tree cap closed")?,
    };
    let left = timeout.map(|limit| limit.saturating_sub(began.elapsed()));
    Ok((Some(permit), left))
}
