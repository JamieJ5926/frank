//! The scratch script `gate.scratchScript` names, which `frank doctor`'s scratch row runs. The script owns the
//! sweep rules and is run from the shell, not through a `frank` verb.

use std::path::PathBuf;

use anyhow::Result;

use crate::seams::UpdateTarget;

/// The checkout's script the gate.scratchScript setting names when the update target has it, else the script under the current directory; a relative path resolves against that directory.
pub fn script<U: UpdateTarget>(update: &Result<U>, configured: &str) -> PathBuf {
    update
        .as_ref()
        .map(|target| target.repo().join(configured))
        .ok()
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from(configured))
}
