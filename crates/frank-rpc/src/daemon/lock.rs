//! The two flock files a daemon run needs: the startup lock that decides who may spawn, and the
//! lifetime lock that says which process is the daemon.
//!
//! Source: old Frank `crates/frank_daemon/src/startup_lock.rs` (167 lines) and `daemon_lock.rs`
//! (55) for the flock and `Drop` shape; the lock paths now come from
//! [`DaemonPaths`](super::DaemonPaths) instead of a fixed home directory.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

/// One held lock file. The flock is released when the value drops or the process exits.
#[derive(Debug)]
pub struct FileLock {
    file: File,
    path: PathBuf,
}

impl FileLock {
    /// Take the lock at `path`, waiting for another holder to release it.
    pub fn exclusive(path: &Path) -> io::Result<Self> {
        Self::acquire(path, libc::LOCK_EX)
    }

    /// Take the lock at `path` without waiting. Another holder surfaces as
    /// [`io::ErrorKind::WouldBlock`] naming the file.
    pub fn try_exclusive(path: &Path) -> io::Result<Self> {
        Self::acquire(path, libc::LOCK_EX | libc::LOCK_NB)
    }

    fn acquire(path: &Path, operation: libc::c_int) -> io::Result<Self> {
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        // SAFETY: the descriptor is open for the life of `file`, and flock takes no pointer.
        if unsafe { libc::flock(file.as_raw_fd(), operation) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!(
                        "{} is locked by another frank daemon: {error}",
                        path.display()
                    ),
                ));
            }
            return Err(error);
        }
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // SAFETY: the descriptor is still open here; LOCK_UN on drop is what bounds the lock to
        // this value rather than to the process.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}
