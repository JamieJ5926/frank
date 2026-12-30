//! Build identity (L0).
//!
//! Source: upstream build-metadata `build.rs` @ 2a9e7f6 lines 37, 52-66 and 113-124 (the short sha command, the dirty detection and the dirty build string),
//! and old Frank `crates/frank_run_record/build.rs` @ 362917b0 lines 1-49 (git path resolution),
//! per Process Design section 8.
//! The type and the process-wide identity live here. The value is built in frank-build-stamp's `build.rs`, not in this crate, so only the thin binary rebuilds on a new commit.

use std::sync::OnceLock;

/// The identity of the running binary: its version and the commit it was built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildId {
    /// The crate version of the binary crate (its manifest version). A compile-time literal, never empty.
    pub version: &'static str,
    /// The short commit the frank-build-stamp build script read (`git rev-parse --short HEAD`), with `-dirty` appended when the build tree had uncommitted changes. `unknown` when git was unavailable. A compile-time literal, never empty.
    pub sha: &'static str,
}

/// What the `sha` reads before a binary installs its identity, and in a test process.
pub const UNINSTALLED_SHA: &str = "unknown";

static BUILD_ID: OnceLock<BuildId> = OnceLock::new();

/// Records the running binary's build identity, which the binary's own build script computed. Each
/// binary calls this first in `main`; the first call wins. The libraries read the identity through
/// `build_id`, so a commit reruns the binaries' build scripts and no library's.
pub fn install_build_id(id: BuildId) {
    let _ = BUILD_ID.set(id);
}

/// The build identity both ends compare. Before `install_build_id` runs, `sha` is `unknown`.
pub fn build_id() -> BuildId {
    BUILD_ID.get().copied().unwrap_or(BuildId {
        version: env!("CARGO_PKG_VERSION"),
        sha: UNINSTALLED_SHA,
    })
}
