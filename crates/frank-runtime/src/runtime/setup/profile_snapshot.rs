//! The profile a session ran under, kept beside its file so the session never depends on a
//! profile folder that may change or vanish.
//!
//! One file per fingerprint, `<session dir>/profiles/<fingerprint>.json`, holding the serialised
//! [`Selected`]. The name is the content's fingerprint, so two sessions that ran the same profile
//! share one file, and writing a fingerprint that is already there changes nothing.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use frank_loader::profile::Selected;

use frank_fs::durable_write::durable_write_private;

/// The folder, inside a session directory, that holds the snapshots.
pub const SNAPSHOT_DIR: &str = "profiles";

fn path_of(session_dir: &Path, fingerprint: &str) -> PathBuf {
    session_dir
        .join(SNAPSHOT_DIR)
        .join(format!("{fingerprint}.json"))
}

/// Writes `selected` under its fingerprint and returns the fingerprint. A snapshot already there
/// is left alone.
pub fn write(session_dir: &Path, selected: &Selected) -> Result<String> {
    let fingerprint = selected.fingerprint();
    let path = path_of(session_dir, &fingerprint);
    let bytes = serde_json::to_vec(selected).context("serialising the profile snapshot")?;
    put(&path, &bytes)?;
    Ok(fingerprint)
}

/// Writes `selected` like [`write`], but the fsync runs on a blocking thread so the serve thread
/// does not wait on the disk. The caller appends the record only after this returns. Returns the
/// fingerprint, so the caller need not write the snapshot again.
pub async fn write_off_thread(session_dir: &Path, selected: &Selected) -> Result<String> {
    let fingerprint = selected.fingerprint();
    let path = path_of(session_dir, &fingerprint);
    let bytes = serde_json::to_vec(selected).context("serialising the profile snapshot")?;
    tokio::task::spawn_blocking(move || put(&path, &bytes))
        .await
        .context("writing the profile snapshot on a blocking thread")??;
    Ok(fingerprint)
}

fn put(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.is_file() {
        return Ok(());
    }
    durable_write_private(path, bytes)
}

/// The snapshot named `fingerprint`, or `None` when it is missing, unreadable, or its content no
/// longer fingerprints to its name.
pub fn read(session_dir: &Path, fingerprint: &str) -> Option<Selected> {
    let bytes = std::fs::read(path_of(session_dir, fingerprint)).ok()?;
    let selected: Selected = serde_json::from_slice(&bytes).ok()?;
    (selected.fingerprint() == fingerprint).then_some(selected)
}
