//! Ownership proof for lane directories, on the guest and on this host.
//!
//! Cleanup deletes whatever it is pointed at, so every removal is gated on a
//! marker this backend wrote when it created the directory. A path that sits
//! in the right place but was not created here is refused, not destroyed.

use std::path::Path;

use super::ssh::SshTransport;
use super::ssh_sync::expect_ok;
use super::{IsoError, IsoResult};
use frank_proc::shell_quote;

/// File written into a lane directory when it is created. Its presence
/// authorises a later removal of that directory.
pub const OWNERSHIP_MARKER: &str = ".frank-owned";

/// Create a guest lane directory and mark it owned. `start` calls this before
/// any sync, so a later [`remove`] is authorised.
pub async fn claim(transport: &SshTransport, remote_dir: &str) -> IsoResult<()> {
    let marker = format!("{remote_dir}/{OWNERSHIP_MARKER}");
    let out = transport
        .raw(&format!(
            "mkdir -p {} && : > {}",
            shell_quote(remote_dir),
            shell_quote(&marker)
        ))
        .await?;
    expect_ok(out, "claim remote lane")
}

/// Remove a guest lane directory, behind [`guard_owned_remote`].
pub async fn remove(transport: &SshTransport, remote_dir: &str) -> IsoResult<()> {
    guard_owned_remote(transport, remote_dir).await?;
    let out = transport
        .raw(&format!("rm -rf -- {}", shell_quote(remote_dir)))
        .await?;
    expect_ok(out, "remote remove")
}

/// Refuse unless `remote_dir` is a direct lane under the configured base and
/// carries the marker. Both checks run before anything is deleted.
pub async fn guard_owned_remote(transport: &SshTransport, remote_dir: &str) -> IsoResult<()> {
    let lane = remote_dir.rsplit('/').next().unwrap_or("");
    let expected = transport.config().lane_path(lane)?;
    if expected != remote_dir {
        return Err(IsoError::other(format!(
            "refusing remote cleanup of {remote_dir}: not a direct lane under {}",
            transport.config().spec.path()
        )));
    }
    let marker = format!("{remote_dir}/{OWNERSHIP_MARKER}");
    if !transport.marker_present(&marker).await {
        return Err(IsoError::other(format!(
            "refusing remote cleanup of {remote_dir}: no {OWNERSHIP_MARKER} marker"
        )));
    }
    Ok(())
}

/// Create `dir` and write the marker into it, so a later [`remove_local`] is
/// authorised.
pub fn claim_local(dir: &Path) -> IsoResult<()> {
    require_absolute(dir)?;
    std::fs::create_dir_all(dir)
        .map_err(|e| IsoError::other(format!("create {}: {e}", dir.display())))?;
    std::fs::write(dir.join(OWNERSHIP_MARKER), b"")
        .map_err(|e| IsoError::other(format!("write marker in {}: {e}", dir.display())))
}

/// Refuse unless `dir` carries the marker. A link standing in for the marker does not count.
pub fn guard_local(dir: &Path) -> IsoResult<()> {
    require_absolute(dir)?;
    let marker = dir.join(OWNERSHIP_MARKER);
    let owned = std::fs::symlink_metadata(&marker)
        .map(|m| m.is_file())
        .unwrap_or(false);
    if !owned {
        return Err(IsoError::other(format!(
            "refusing to remove unowned directory {}",
            dir.display()
        )));
    }
    Ok(())
}

/// Remove `dir` recursively, but only when it carries the marker.
pub fn remove_local(dir: &Path) -> IsoResult<()> {
    guard_local(dir)?;
    std::fs::remove_dir_all(dir)
        .map_err(|e| IsoError::other(format!("remove {}: {e}", dir.display())))
}

fn require_absolute(dir: &Path) -> IsoResult<()> {
    if dir.is_absolute() {
        Ok(())
    } else {
        Err(IsoError::other(format!(
            "lane directory {} must be absolute",
            dir.display()
        )))
    }
}
