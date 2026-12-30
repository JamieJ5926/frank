use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use frank_rpc::daemon::{DaemonPaths, Limits};
use frank_settings::Settings;

/// What `held::connect` read off the daemon's session-control handle.
pub struct DaemonLink {
    pub socket: PathBuf,
    pub subscriber_queue_depth: usize,
    pub attach_max_bytes: usize,
    pub reattach_wait: Duration,
}

pub trait DaemonPort: Send + Sync {
    /// Resolves the daemon for trust_override; starts it when start_when_due is set.
    fn link<'a>(&'a self, trust_override: Option<bool>, start_when_due: bool)
        -> Pin<Box<dyn Future<Output = anyhow::Result<DaemonLink>> + 'a>>;
    /// The daemon limits for these settings and agent dir.
    fn limits(&self, all: &Settings, agent_dir: &Path) -> Limits;
    /// Starts the daemon at paths with limits; the error is text.
    fn start<'a>(&'a self, paths: &'a DaemonPaths, limits: &'a Limits, timeout: Duration)
        -> Pin<Box<dyn Future<Output = Result<(), String>> + 'a>>;
}
