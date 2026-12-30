//! The activation record: pending, ready, draining, failed or stopped, with the pid, build and
//! socket.
//!
//! The spawner reads the record as its readiness signal, and `frank-daemon` publishes it in the
//! bind-then-publish order. The record is the activation state; the daemon holds no second copy.
//!
//! Source: old Frank `crates/frank_daemon/src/activation.rs` (82 lines) and
//! `activation_server.rs` (356) for the pending/ready/failed states. The build-record staging is
//! dropped: `frank build request` owns build records, and `activation.json` carries the build sha
//! the socket serves.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::paths::DaemonPaths;

/// The `activation.json` record. A spawner reads it on every start to learn that this pid bound
/// this socket, and `--foreground` reports a failure from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivationRecord {
    pub state: StateWord,
    pub pid: u32,
    pub build: String,
    pub socket: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Unix milliseconds by which a reloaded image must reach Ready; set only on the exec's pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_by_ms: Option<u64>,
    /// The version line the self-reload probe read for the exec target, written with `ready_by_ms`
    /// so a rollback can tell which build failed to reach Ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reload_build: Option<String>,
    /// The sha of the build the reload replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_build: Option<String>,
    /// Unix milliseconds of the last publish of this record by a live daemon. A record whose pid
    /// is dead and whose heartbeat is old was left by a daemon that died without logging how it
    /// ended; the boot time against this value tells a host restart from a kill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateWord {
    /// A daemon is starting, or a running one is exec'ing its newer image (the exec keeps the pid).
    Pending,
    Ready,
    /// A stop is finishing the running work: the daemon admits no new connection and still holds
    /// the lifetime lock, so a start waits for it to exit instead of colliding with the lock.
    Draining,
    Failed,
    Stopped,
}

/// Runs `critical` as the one writer of the activation record in this process. A reloaded image
/// publishes Ready from its main thread while its reload deadline thread may restore the previous
/// build and exit; both run under this lock, so a Ready cannot land between the deadline's check of
/// the record and its restore.
pub fn with_record_lock<T>(critical: impl FnOnce() -> T) -> T {
    static RECORD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = RECORD_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    critical()
}

/// The record a daemon last published, when one is there.
pub fn read_record(paths: &DaemonPaths) -> Option<ActivationRecord> {
    let text = std::fs::read_to_string(paths.activation()).ok()?;
    serde_json::from_str(&text).ok()
}
