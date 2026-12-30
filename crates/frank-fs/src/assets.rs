//! The asset files the install ships beside the binary. Nothing here is compiled into the binary,
//! so editing one takes effect without a rebuild. A file the install did not copy is an error that
//! names the path it tried, never a silent fallback to a copy current at build time.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static SHIPPED_DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// The directory the install ships beside the binary: `<dir of the executable>/assets`. The pinned
/// one after [`pin_shipped_dir`], else resolved on every call.
pub fn shipped_dir() -> Result<PathBuf, String> {
    match SHIPPED_DIR.get() {
        Some(pinned) => pinned.clone(),
        None => resolve_shipped_dir(),
    }
}

/// Resolves the directory now and keeps it, so an install that flips the launcher symlink
/// (P/frank -> .frank-install/current/frank) does not redirect this process. Only the daemon pins,
/// because it leases its generation; an unleased one can be pruned by a later install, so every
/// other process follows the current generation.
pub fn pin_shipped_dir() {
    SHIPPED_DIR.get_or_init(resolve_shipped_dir);
}

fn resolve_shipped_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("resolve the frank binary for its assets: {error}"))?;
    // A launcher symlink resolves to the generation binary it points at now.
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let dir = exe.parent().ok_or_else(|| {
        format!(
            "the frank binary {} has no parent directory to hold assets/",
            exe.display()
        )
    })?;
    Ok(dir.join("assets"))
}

/// The path `rel` names under the shipped assets directory. Existence is not checked.
pub fn shipped_path(rel: &str) -> Result<PathBuf, String> {
    Ok(shipped_dir()?.join(rel))
}

/// The text of the shipped asset `rel`. A missing or unreadable file is the error naming its path:
/// there is no compiled copy to fall back to.
pub fn shipped_text(rel: &str) -> Result<String, String> {
    let path = shipped_path(rel)?;
    std::fs::read_to_string(&path).map_err(|error| format!("read {}: {error}", path.display()))
}

/// Every non-dot file under `dir`, in name order, walked to any depth. `skip_top` names a
/// first-level directory left out.
pub fn files_under(dir: &Path, skip_top: Option<&str>) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    walk(dir, dir, skip_top, &mut files)?;
    Ok(files)
}

fn walk(
    root: &Path,
    dir: &Path,
    skip_top: Option<&str>,
    files: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|error| format!("reading {}: {error}", dir.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<PathBuf>>>()
        .map_err(|error| format!("reading {}: {error}", dir.display()))?;
    entries.sort();
    for path in entries {
        let hidden = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with('.'));
        if hidden {
            continue;
        }
        if path.is_dir() {
            let skipped = path
                .strip_prefix(root)
                .is_ok_and(|rel| Some(rel) == skip_top.map(Path::new));
            if !skipped {
                walk(root, &path, skip_top, files)?;
            }
        } else {
            files.push(path);
        }
    }
    Ok(())
}
