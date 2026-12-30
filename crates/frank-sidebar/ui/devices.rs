//! Polling cache for configured devices. Rendering reads snapshots and never performs I/O.

use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, OnceLock, RwLock},
    time::{Duration, Instant},
};

use frank_types::protocol::{DeviceReport, SessionSummary};

#[derive(Clone, Debug, Deserialize)]
pub struct DeviceConfig {
    pub name: String,
    pub transport: Transport,
    #[serde(default)]
    pub ssh_host: Option<String>,
    pub socket_path: PathBuf,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Ssh,
    Socket,
}

#[derive(Clone, Debug, Default)]
pub struct DeviceHistory {
    pub cpu: Vec<f64>,
    pub gpu: Vec<f64>,
    pub net_down: Vec<f64>,
    pub net_up: Vec<f64>,
}

#[derive(Debug, Clone)]
pub struct DeviceSnapshot {
    /// The display name the card title reads (the feed's `DeviceInfo.name`).
    pub name: String,
    pub config: DeviceConfig,
    pub report: Option<DeviceReport>,
    pub sessions: Vec<SessionSummary>,
    pub observed_at: Option<Instant>,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
    pub history: DeviceHistory,
    pub reachable: bool,
    pub last_ok_ms: Option<u64>,
    /// Lanes running on this machine, from the feed's `DeviceInfo.lanes`. `None` without a report.
    pub lanes: Option<usize>,
    /// The configured `[machines.<name>]` key the feed sends for an ssh device; None when unknown or local.
    pub machine_key: Option<String>,
}
impl DeviceSnapshot {
    pub fn age(&self) -> Option<Duration> {
        self.observed_at.map(|at| at.elapsed())
    }
}

#[derive(Clone)]
pub struct DeviceCache {
    entries: Arc<RwLock<BTreeMap<String, DeviceSnapshot>>>,
}
impl DeviceCache {
    /// Snapshot for the render loop. The writer holds the lock only to swap the map, so a frame
    /// waits for that swap instead of drawing an empty device list.
    pub fn snapshot_now(&self) -> Vec<DeviceSnapshot> {
        self.entries.read().expect("the device cache lock is never held across a panic").values().cloned().collect()
    }

    fn empty() -> Self {
        Self { entries: Arc::new(RwLock::new(BTreeMap::new())) }
    }

    /// Replace every reading with the caller's own, keyed by device name. The caller owns
    /// collection now, so this is the whole write half of the cache. It waits for a reader: the
    /// lock is never held across an await, and readers hold it only to clone the snapshots.
    pub fn publish(&self, snapshots: Vec<DeviceSnapshot>) {
        let mut entries = self.entries.write().expect("the device cache lock is never held across a panic");
        *entries = snapshots.into_iter().map(|snapshot| (snapshot.config.name.clone(), snapshot)).collect();
    }
}

static CACHE: OnceLock<DeviceCache> = OnceLock::new();

/// The cache the render loop reads. The caller that owns the readings fills it through `publish`
/// before each paint, so nothing here starts a socket or SSH poll.
pub fn cache() -> Option<&'static DeviceCache> {
    Some(CACHE.get_or_init(DeviceCache::empty))
}

/// Replace every reading with the caller's own, for the caller that owns collection.
pub fn publish(snapshots: Vec<DeviceSnapshot>) {
    CACHE.get_or_init(DeviceCache::empty).publish(snapshots);
}

