//! The build identity every Frank binary prints for `--version`: the landing version and the commit,
//! computed once per build by this crate's `build.rs`. `cargo:rustc-env` reaches only the package
//! whose build script emitted it, so the values are read here and handed on as one const.
//! Only binary targets compile the stamp: `frank-daemon` and `frank-panel` depend on this crate, and
//! `frank-cli` runs this `build.rs` as its own and includes this file in its two binaries, so its library
//! takes no commit-dependent input.

/// `version` is the landing version `build.rs` recorded in `FRANK_VERSION`, `sha` the commit it
/// recorded in `FRANK_BUILD_SHA`.
pub const BUILD_ID: frank_types::BuildId = frank_types::BuildId {
    version: env!("FRANK_VERSION"),
    sha: env!("FRANK_BUILD_SHA"),
};
