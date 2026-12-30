//! The poll interval for an exec'd start waiting on a lock that is still held.

use std::time::Duration;

const EXEC_LOCK_POLL_MS: u64 = 10;

/// How often an exec'd start polls a lock that is still held.
pub(crate) const EXEC_LOCK_POLL: Duration = Duration::from_millis(EXEC_LOCK_POLL_MS);
