//! Resolving a spec's program to the binary that actually runs (see `resolve_program`).

use std::path::{Path, PathBuf};

/// The installed frank binaries, copied from `BINARIES` in `crates/frank-update/src/update.rs`.
/// frank-mcp (L3) cannot depend on frank-update (L3), so the list is copied here; keep the two in step.
const FRANK_BINARIES: [&str; 10] = [
    "frank",
    "frank-daemon",
    "frank-panel",
    "frank-chan",
    "frank-factory",
    "frank-remind",
    "frank-omfg",
    "frank-extract",
    "frank-github",
    "frank-print",
];

/// The program a spec runs, resolved for a known frank helper: the sibling of the running
/// executable (`current_exe`) with the same basename, when it exists, so a just-installed helper
/// beside the daemon wins over a stale copy the spec spelled (bare name or absolute path).
/// Anything else keeps the spelled program: a bare name falls through to `PATH`, an absolute
/// path stays as spelled.
pub(super) fn resolve_program(program: &str) -> PathBuf {
    let Some(name) = Path::new(program).file_name().and_then(|n| n.to_str()) else {
        return PathBuf::from(program);
    };
    if !FRANK_BINARIES.contains(&name) {
        return PathBuf::from(program);
    }
    let Ok(exe) = std::env::current_exe() else {
        return PathBuf::from(program);
    };
    let Some(dir) = exe.parent() else {
        return PathBuf::from(program);
    };
    let sibling = dir.join(name);
    if sibling.is_file() { sibling } else { PathBuf::from(program) }
}

/// The path `fingerprint_of` stats: the resolved program when absolute (a sibling hit), else the
/// spelled program joined to the spec's cwd (contains '/') or found on the spec's PATH.
pub(super) fn fingerprint_path(
    program: &str,
    cwd: &Path,
    env: &std::collections::BTreeMap<String, String>,
) -> Option<PathBuf> {
    let resolved = resolve_program(program);
    if resolved.is_absolute() {
        return Some(resolved);
    }
    if program.contains('/') {
        return Some(cwd.join(program));
    }
    let search = env.get("PATH").cloned().or_else(|| std::env::var("PATH").ok())?;
    std::env::split_paths(&search).map(|dir| dir.join(program)).find(|c| c.is_file())
}
