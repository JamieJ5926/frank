//! Guard a session's project directory before a chat is built on it.
//!
//! `Chat` resolves its setup, its tools and its session directory against the cwd it is given, and
//! the session directory code synthesizes a missing leaf below an existing parent. A cwd a client
//! typed wrong would therefore produce a chat that runs in a directory nobody asked for. This
//! refuses it and names the path instead.
//!
//! `std::fs::metadata` separates three cases `is_dir()` conflates: an existing directory is
//! accepted, an existing non-directory is refused as `cwd is not a directory: <path>`, a missing
//! path is refused as `cwd does not exist: <path>`, and any other stat failure propagates.
//!
//! Source: old Frank `crates/frank_daemon/src/run_cwd.rs` at b134a9536, taken as `&Path` rather
//! than `&str` because the wire carries a path.

use std::path::Path;

pub fn require_existing_cwd(cwd: &Path) -> anyhow::Result<()> {
    match std::fs::metadata(cwd) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => anyhow::bail!("cwd is not a directory: {}", cwd.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            anyhow::bail!("cwd does not exist: {}", cwd.display())
        }
        Err(error) => Err(error.into()),
    }
}
