//! Finds the installed `frank` a lane runs: the directory a lane shell's `PATH` starts with, and the
//! binary beside the running daemon.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

/// Whether `path` names an executable file: a file, and on Unix with an executable bit.
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The directory holding the `frank` a lane shell should find on its `PATH`: beside the running
/// daemon when that directory holds an executable `frank`, else the same directory
/// canonicalised (a daemon started through the `.frank-install/current` link names its
/// generation), else `.frank-install/current` under the exe directory or under the
/// `update.binDir` the daemon's global settings resolve to, else that `binDir` itself when
/// it holds one, else `None`. A daemon started from a generation directory whose exe dir
/// holds `frank-daemon` but whose `frank` file sits in `.frank-install/current` or `binDir`
/// still leaves its lanes a `frank` to run, the installed one.
pub(crate) fn frank_dir(settings: &frank_settings::Settings, agent_dir: &Path) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let bin_dir = frank_update::update::install_dirs(settings, agent_dir)
        .ok()
        .map(|dirs| dirs.bin_dir);
    let current_link = |dir: &Path| dir.join(".frank-install").join("current");
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = &exe_dir {
        candidates.push(dir.clone());
        if let Ok(canonical) = std::fs::canonicalize(dir) {
            candidates.push(canonical);
        }
        candidates.push(current_link(dir));
    }
    if let Some(dir) = &bin_dir {
        candidates.push(current_link(dir));
        candidates.push(dir.clone());
    }
    candidates
        .into_iter()
        .find(|dir| is_executable_file(&dir.join(frank_update::update::FRANK_BINARY)))
}

/// Prepends the directory [`frank_dir`] names to the lane env's `PATH`, deduped against what is
/// already there. When the env carries a `PATH` it is the base; when it carries none (a lane env
/// carries none today), the base is the daemon's inherited `PATH`, so entries such as `git`,
/// `ls` and `cargo` stay reachable behind the frank dir instead of dropping to the frank dir
/// alone. When neither carries a `PATH`, sets `PATH` to the dir alone. A `None` directory
/// leaves `env` untouched.
pub(crate) fn prepend_frank_dir(env: &mut Vec<(String, String)>, dir: Option<&Path>) {
    let Some(dir) = dir else { return };
    let dir_text = dir.to_string_lossy().into_owned();
    let base = match env.iter().find(|(key, _)| key == "PATH") {
        Some((_, value)) => std::env::split_paths(value)
            .filter(|entry| entry != dir)
            .collect::<Vec<_>>(),
        None => match std::env::var_os("PATH") {
            Some(process_path) => std::env::split_paths(&process_path)
                .filter(|entry| entry != dir)
                .collect::<Vec<_>>(),
            None => Vec::new(),
        },
    };
    let mut dirs = vec![dir.to_path_buf()];
    dirs.extend(base);
    let joined = std::env::join_paths(dirs).map_or_else(
        |_| dir_text.clone(),
        |paths| paths.to_string_lossy().into_owned(),
    );
    match env.iter_mut().find(|(key, _)| key == "PATH") {
        Some((_, value)) => *value = joined,
        None => env.push(("PATH".to_owned(), joined)),
    }
}

/// The `frank` binary beside the running daemon. The daemon ships as `frank-daemon` in the same
/// directory, so there is no PATH lookup.
pub(crate) fn frank_binary() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("the daemon binary has no directory")?;
    let frank = dir.join(frank_update::update::FRANK_BINARY);
    if !frank.is_file() {
        bail!(
            "the frank binary {} does not exist",
            frank.display()
        );
    }
    Ok(frank)
}
