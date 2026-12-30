//! The live settings source: one install, a reload that re-reads both layers, and a publication
//! per changed generation.
//!
//! Frank has one config source, not two. `app.toml` is embedded (or replaced whole by
//! `FRANK_APP_CONFIG`) and does not change while a process runs, so the donor's separate config
//! and settings handles collapse into this one manager: it owns the pair of layer files, the
//! current snapshot, and the publisher a consumer subscribes to.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::SystemTime;

use anyhow::Result;

use frank_settings::{self, Loaded};

use frank_settings::manager::{
    DomainSubscription, Publisher, SettingsDomain, SettingsSnapshot, Subscription,
};

/// The live settings pair and its current generation.
pub struct SettingsManager {
    global: PathBuf,
    project: PathBuf,
    trusted: bool,
    current: RwLock<Arc<SettingsSnapshot>>,
    publisher: Publisher<SettingsSnapshot>,
    reload: Mutex<()>,
}

impl SettingsManager {
    /// Reads the pair once and holds the first generation.
    pub fn install(global: PathBuf, project: PathBuf, trusted: bool) -> Result<Self> {
        let loaded = frank_settings::load(&global, &project, trusted)?;
        Ok(Self {
            global,
            project,
            trusted,
            current: RwLock::new(Arc::new(SettingsSnapshot::new(1, loaded, Vec::new()))),
            publisher: Publisher::default(),
            reload: Mutex::new(()),
        })
    }

    /// The generation in force.
    pub fn current(&self) -> Arc<SettingsSnapshot> {
        Arc::clone(&self.current.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Re-reads both layers and publishes a new generation when a value changed. A read error is
    /// returned and the previous generation stays in force.
    pub fn reload(&self) -> Result<Arc<SettingsSnapshot>> {
        let _guard = self.reload.lock().unwrap_or_else(PoisonError::into_inner);
        let loaded = frank_settings::load(&self.global, &self.project, self.trusted)?;
        Ok(self.publish(loaded))
    }

    /// Publishes `loaded` as the next generation when it differs from the current one.
    pub fn publish(&self, loaded: Loaded) -> Arc<SettingsSnapshot> {
        let mut current = self.current.write().unwrap_or_else(PoisonError::into_inner);
        let changes = Loaded::changed_keys(current.loaded(), &loaded);
        if changes.is_empty() {
            return Arc::clone(&current);
        }
        let snapshot = Arc::new(SettingsSnapshot::new(
            current.revision() + 1,
            loaded,
            changes,
        ));
        *current = Arc::clone(&snapshot);
        self.publisher.send(Arc::clone(&snapshot));
        snapshot
    }

    /// Subscribes to every generation.
    pub fn subscribe(&self) -> Subscription<SettingsSnapshot> {
        self.publisher.subscribe()
    }

    /// Subscribes to the generations that changed one of the domain's keys.
    pub fn subscribe_domain<D: SettingsDomain>(&self) -> DomainSubscription<D> {
        DomainSubscription::new(self.subscribe())
    }

    /// The time either layer file last changed, for a poller that only reloads on a touch.
    pub fn modified(&self) -> Option<SystemTime> {
        [&self.global, &self.project]
            .iter()
            .filter_map(|path| std::fs::metadata(path).ok()?.modified().ok())
            .max()
    }
}
