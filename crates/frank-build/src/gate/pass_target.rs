use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::git::copy_named;

/// The one `CARGO_TARGET_DIR` a gate pass gives every step, set after passEnv so a coordinator's inherited CARGO_TARGET_DIR (the warm
/// target or an outer worktree's) can never win: slot 28 reads its binary from this clone's target, but with the
/// variable unset the cargo runner re-derives its own target from the git toplevel (tools/build-slot.sh:526-530)
/// and copies a remote build back to that derivation (tools/build-slot.sh:3332), so the build landed where slot 28
/// did not look and the gate refused `built frank binary <clone>/target/debug/frank is missing`. An absolute
/// canonical path, because a relative one would resolve against the clone twice. `target/` is gitignored
/// (.gitignore:1), so `refuse_changed` never names it.
pub(super) fn pass_target_dir(repo: &Path) -> PathBuf {
    fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf()).join("target")
}

/// Copies the profile's passEnv into `cmd` and sets `CARGO_TARGET_DIR` to the gate pass target after it.
pub(super) fn apply(cmd: &mut Command, repo: &Path, pass_env: &[String]) {
    copy_named(cmd, pass_env);
    cmd.env("CARGO_TARGET_DIR", pass_target_dir(repo));
}
