//! macOS APFS clonefile isolation.
//!
//! `clonefile(2)` reflinks an entire directory tree in one syscall. Both trees share on-disk
//! blocks until either side is modified, and the kernel handles per-block copy-on-write. The
//! clone is a separate tree with no mount to undo, so `stop` is a recursive remove. A source
//! whose `.git` is a pointer file (linked worktree, submodule) is refused, because the copied
//! pointer would leave the clone sharing the source's git state.

use std::path::Path;

#[cfg(not(target_os = "macos"))]
use super::IsoError;
use super::{BackendKind, IsoResult, IsolationBackend, ProbeResult};

pub struct ApfsBackend;

impl IsolationBackend for ApfsBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Apfs
    }

    fn probe(&self) -> ProbeResult {
        #[cfg(target_os = "macos")]
        {
            ProbeResult::available()
        }
        #[cfg(not(target_os = "macos"))]
        {
            ProbeResult::unavailable("APFS clonefile isolation is only available on macOS")
        }
    }

    fn start(&self, lower: &Path, merged: &Path) -> IsoResult<()> {
        #[cfg(target_os = "macos")]
        {
            imp::start(lower, merged)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (lower, merged);
            Err(IsoError::unavailable(
                "APFS clonefile isolation is only available on macOS",
            ))
        }
    }

    fn stop(&self, merged: &Path) -> IsoResult<()> {
        #[cfg(target_os = "macos")]
        {
            imp::stop(merged)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = merged;
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::{
        ffi::CString,
        fs,
        os::unix::ffi::OsStrExt,
        path::{Path, PathBuf},
    };

    use crate::{IsoError, IsoResult};

    pub fn start(lower: &Path, merged: &Path) -> IsoResult<()> {
        let lower = canonical_existing_dir(lower)?;
        // A cloned `.git` pointer file would share the source checkout's HEAD and index.
        if fs::symlink_metadata(lower.join(".git")).is_ok_and(|meta| meta.is_file()) {
            return Err(IsoError::unavailable(format!(
                "{} has a .git pointer file that a clone would share",
                lower.display()
            )));
        }
        if let Some(parent) = merged.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                IsoError::other(format!(
                    "unable to create parent of {}: {err}",
                    merged.display()
                ))
            })?;
        }
        // `clonefile` refuses to overwrite an existing destination, so clear a stale tree first.
        if merged.exists() {
            fs::remove_dir_all(merged).map_err(|err| {
                IsoError::other(format!(
                    "unable to clear {} before clone: {err}",
                    merged.display()
                ))
            })?;
        }

        let src_c = to_cstring(lower.as_os_str().as_bytes(), "lower")?;
        let dst_c = to_cstring(merged.as_os_str().as_bytes(), "merged")?;

        // SAFETY: both pointers are valid CStrings whose backing storage lives until after the
        // call. `clonefile` with `flags = 0` performs a recursive reflink clone and does not
        // retain the pointers past the syscall.
        let rc = unsafe { libc::clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if let Some(code) = err.raw_os_error()
            && matches!(code, libc::ENOTSUP | libc::EOPNOTSUPP | libc::EXDEV)
        {
            return Err(IsoError::unavailable(format!(
                "APFS clonefile unsupported on this volume ({err}); {} -> {}",
                lower.display(),
                merged.display()
            )));
        }
        Err(IsoError::other(format!(
            "clonefile {} -> {}: {err}",
            lower.display(),
            merged.display()
        )))
    }

    pub fn stop(merged: &Path) -> IsoResult<()> {
        match fs::remove_dir_all(merged) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(IsoError::other(format!(
                "unable to remove cloned tree {}: {err}",
                merged.display()
            ))),
        }
    }

    fn canonical_existing_dir(path: &Path) -> IsoResult<PathBuf> {
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
        };
        let meta = fs::metadata(&resolved).map_err(|err| {
            IsoError::other(format!(
                "invalid clone source {}: {err}",
                resolved.display()
            ))
        })?;
        if !meta.is_dir() {
            return Err(IsoError::other(format!(
                "clone source {} is not a directory",
                resolved.display()
            )));
        }
        Ok(fs::canonicalize(&resolved).unwrap_or(resolved))
    }

    fn to_cstring(bytes: &[u8], label: &str) -> IsoResult<CString> {
        CString::new(bytes)
            .map_err(|err| IsoError::other(format!("{label} path contains NUL byte: {err}")))
    }
}
