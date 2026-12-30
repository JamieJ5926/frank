//! Owner-only permissions for the SQLite stores that hold chat text: the session archive and the
//! metrics/search index. The transcripts already use the same private helpers in
//! `frank_fs::durable_write`; these extend that rule to the databases and their folder.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use frank_fs::durable_write::{create_dir_all_private, create_private_dir, resolve_write_target};

/// The files SQLite may keep beside its database.
const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

/// Creates the store folder owner-only, and tightens Frank's own `<agent dir>/data` folder when it
/// already exists. Any other folder, whatever its name, keeps its mode; the database files in it are
/// still 0600.
pub(crate) fn private_dir(dir: &Path) -> Result<()> {
    create_dir_all_private(dir).with_context(|| format!("creating {}", dir.display()))?;
    let data = frank_config::app::version_agent_dir(|_| Ok(()))?.join("data");
    // Canonical on both sides, so a linked or relative spelling of the folder still matches.
    if matches!((dir.canonicalize(), data.canonicalize()), (Ok(dir), Ok(data)) if dir == data) {
        create_private_dir(dir)
            .with_context(|| format!("setting permissions on {}", dir.display()))?;
    }
    Ok(())
}

/// Makes the SQLite database at `path` owner-only. A missing file is created 0600 before SQLite
/// opens it, so SQLite gives any sidecar it creates the same mode; an existing file and its
/// sidecars are tightened to 0600. A linked database is followed first, because SQLite keeps its
/// sidecars beside the file the link names.
pub(crate) fn private_sqlite(path: &Path) -> Result<()> {
    let path =
        &resolve_write_target(path).with_context(|| format!("resolving {}", path.display()))?;
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            restrict(path, 0o600)
                .with_context(|| format!("setting permissions on {}", path.display()))?;
        }
        Err(error) => {
            return Err(error).with_context(|| format!("creating {}", path.display()));
        }
    }
    for suffix in SIDECARS {
        let sidecar = with_suffix(path, suffix);
        match restrict(&sidecar, 0o600) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("setting permissions on {}", sidecar.display()));
            }
        }
    }
    Ok(())
}

/// Sets `path` to `mode`, for a file that must be owner-only.
pub(crate) fn restrict(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}
