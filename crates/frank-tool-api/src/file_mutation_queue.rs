//! Serializes file mutations per file.
//!
//! Operations on the same file run one after another. Operations on different files run in
//! parallel. The key is the real path when the file exists, and the absolute path otherwise, so
//! two spellings of one file share a queue.
//!
//! The turn is held by the operation's future. Dropping that future releases the turn at once, so
//! the next operation on the file may start while a blocking step the dropped one started is still
//! running. A caller that must not overlap a step waits for it itself. A caller that stops early
//! calls `throw_if_cancelled` between filesystem steps, which is pi's rule for `signal.aborted`.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result, bail};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

type Lane = Arc<AsyncMutex<()>>;

static LANES: LazyLock<Mutex<HashMap<PathBuf, Lane>>> = LazyLock::new(Default::default);

/// pi's `getMutationQueueKey`: the real path if the file exists, else the absolute path.
fn queue_key(path: &Path) -> Result<PathBuf> {
    let absolute =
        std::path::absolute(path).with_context(|| format!("resolving {}", path.display()))?;
    match std::fs::canonicalize(&absolute) {
        Ok(real) => Ok(real),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(absolute)
        }
        Err(error) => Err(error).with_context(|| format!("resolving {}", path.display())),
    }
}

/// Runs `op` after every earlier operation on the same file has settled.
pub async fn with_file_mutation_queue<T>(
    path: &Path,
    op: impl Future<Output = Result<T>>,
) -> Result<T> {
    let key = queue_key(path)?;
    let lane = LANES
        .lock()
        .expect("file mutation queue lock is never held across a panic")
        .entry(key.clone())
        .or_default()
        .clone();

    let result = {
        let _turn = lane.lock().await;
        op.await
    };

    drop(lane);
    let mut lanes = LANES
        .lock()
        .expect("file mutation queue lock is never held across a panic");
    if lanes
        .get(&key)
        .is_some_and(|lane| Arc::strong_count(lane) == 1)
    {
        lanes.remove(&key);
    }
    result
}

/// pi's `throwIfAborted`. Called between filesystem steps, never from a cancel listener.
pub fn throw_if_cancelled(cancel: &CancellationToken, aborted: &str) -> Result<()> {
    if cancel.is_cancelled() {
        bail!(aborted.to_owned());
    }
    Ok(())
}
