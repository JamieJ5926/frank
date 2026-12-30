//! The shell a command runs in, and the exit status a command reports.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use anyhow::{Result, bail};

/// Picks the shell that runs commands. An empty `configured` is the unset case: find bash in the
/// order `/bin/bash`, then `bash` on PATH, then `sh`. A set path is the user's choice and
/// must exist, with no fallback.
pub fn resolve_shell(
    configured: &Path,
    exists: impl Fn(&Path) -> bool,
    find_on_path: impl Fn(&str) -> Option<PathBuf>,
) -> Result<PathBuf> {
    if !configured.as_os_str().is_empty() {
        if exists(configured) {
            return Ok(configured.to_path_buf());
        }
        bail!("Custom shell path not found: {}", configured.display());
    }
    if exists(Path::new("/bin/bash")) {
        return Ok(PathBuf::from("/bin/bash"));
    }
    Ok(find_on_path("bash").unwrap_or_else(|| PathBuf::from("sh")))
}

/// The first executable named `name` on PATH, the way `which` finds it.
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

/// The exit status as the tool reports it: the code, or `128 + signal` when a signal ended the
/// shell, as the shell itself reports it.
pub fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}
