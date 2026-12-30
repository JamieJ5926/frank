//! The host state every session and task child on one host shares.

use std::sync::{Arc, PoisonError, RwLock};

use anyhow::Result;
use frank_ext_wire::ext::ResourceRoots;

use crate::generation::{self, Generation, ReloadOutcome};
use crate::runtime::setup::Setup;
use frank_tools_lanes::spawn_host::{SpawnHost, SpawnSource};

/// What every session and task child on one host reads by `Arc`. A reload swaps the whole
/// generation, never one field of it. Per-field permits and the watch channel the architecture
/// doc names are not part of this unit.
pub struct Shared {
    generation: RwLock<Arc<Generation>>,
}

impl Shared {
    /// Loads the first generation from `setup`.
    pub fn load(setup: Arc<Setup>) -> Result<Self> {
        Ok(Self {
            generation: RwLock::new(Arc::new(Generation::load(setup)?)),
        })
    }

    /// The current generation. The lock is held only for the clone.
    pub fn generation(&self) -> Arc<Generation> {
        Arc::clone(
            &self
                .generation
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Rebuilds the generation from its files and swaps it in. The loads run without the lock, so
    /// readers keep the previous generation until the swap.
    pub fn reload(&self) -> (Arc<Generation>, ReloadOutcome) {
        self.reload_with_profile(None)
    }

    /// `reload`, switching the session's profile to `profile` when one is given. The switch is
    /// held by the new generation's setup, so it writes no settings file.
    pub fn reload_with_profile(&self, profile: Option<&str>) -> (Arc<Generation>, ReloadOutcome) {
        let current = self.generation();
        let (next, outcome) = generation::reload_with_profile(&current, profile);
        let next = Arc::new(next);
        *self
            .generation
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::clone(&next);
        (next, outcome)
    }

    /// Reloads when a settings file or `models.toml` changed since the current generation read it.
    /// An unchanged file is not parsed. Returns whether it reloaded.
    pub fn reload_settings_if_stale(&self) -> bool {
        let Some(next) = self.generation().reload_settings_if_changed() else {
            return false;
        };
        *self
            .generation
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(next);
        true
    }

    /// Adds the resource roots extensions advertise to the current generation and swaps the result
    /// in. The build runs off the loop, and runs again when another generation was installed
    /// meanwhile, so it never replaces a newer one. Returns the generation it built from and the one
    /// it installed; a `/reload` that then fails undoes the swap with `restore`.
    pub async fn install_with_extension_roots(
        &self,
        roots: Vec<ResourceRoots>,
    ) -> Result<(Arc<Generation>, Arc<Generation>)> {
        loop {
            let base = self.generation();
            let (from, contributed) = (Arc::clone(&base), roots.clone());
            let next = Arc::new(
                tokio::task::spawn_blocking(move || {
                    Generation::with_extension_roots(&from, contributed)
                })
                .await??,
            );
            let mut slot = self
                .generation
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            if Arc::ptr_eq(&slot, &base) {
                *slot = Arc::clone(&next);
                return Ok((base, next));
            }
        }
    }

    /// Puts `back` in place of `ours` when `ours` is still the current generation. A `/reload` that
    /// fails after installing `ours` undoes its swap this way, and a generation another reload
    /// installed meanwhile stays.
    pub fn restore(&self, ours: &Arc<Generation>, back: Arc<Generation>) {
        let mut slot = self
            .generation
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if Arc::ptr_eq(&slot, ours) {
            *slot = back;
        }
    }
}

impl SpawnSource for Shared {
    fn current(&self) -> Arc<dyn SpawnHost> {
        self.generation()
    }
}
