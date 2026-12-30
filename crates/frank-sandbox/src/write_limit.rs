//! The user's `/freeze` limit: one directory every write must land in, shared by every clone of a
//! sandbox.

use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};

use anyhow::{Result, bail};
use frank_fs::path_utils::{lexical_normalize, resolve_existing_prefix};

use super::Sandbox;
use super::write_scope::resolved_target;

/// The directory writes are limited to, or `None` for no limit. Clones share one value.
#[derive(Clone, Debug, Default)]
pub struct WriteLimit(Arc<RwLock<Option<PathBuf>>>);

impl WriteLimit {
    pub fn get(&self) -> Option<PathBuf> {
        self.0.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn set(&self, dir: Option<PathBuf>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = dir;
    }
}

impl Sandbox {
    /// Holds `check_write` to the directory `limit` names, for as long as it names one.
    pub fn with_write_limit(mut self, limit: WriteLimit) -> Self {
        self.write_limit = limit;
        self
    }

    /// Refuses a write whose target, symlinks resolved, lies outside the user's limit.
    pub(super) fn check_limit(&self, rel: &str) -> Result<()> {
        let Some(dir) = self.write_limit.get() else {
            return Ok(());
        };
        let target = resolved_target(&self.root, rel)?;
        if target.starts_with(resolve_existing_prefix(&lexical_normalize(&self.root.join(&dir)))) {
            return Ok(());
        }
        bail!(
            "the user limited edits to {} with /freeze, and {} is outside it; only the user can lift the limit",
            dir.display(),
            target.display()
        )
    }
}
