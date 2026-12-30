//! Who may write a session file: the cross-process write lease, the id lock, and the ownership
//! a manager holds inside this process.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, bail};
use frank_fs::durable_write::create_dir_all_private;

use super::{SessionManager, delete_session_files};
use crate::session::store_caps::{clear_lease_pid, lease_held_elsewhere, plain_path, take_write_lease, take_write_lease_try};

/// Flocked file behind a [`WriteLease`], shared by in-process clones (flock is per open-file-description, so a second same-process `LOCK_EX` would refuse this process's own holder); released when the last clone drops.
pub(in crate::session) struct WriteLeaseInner { pub(in crate::session) file: Mutex<File>, pub(in crate::session) owner: std::sync::atomic::AtomicU64 }
impl Drop for WriteLeaseInner {
    fn drop(&mut self) {
        let file = self.file.get_mut().unwrap_or_else(|poisoned| poisoned.into_inner());
        clear_lease_pid(file); // while flock held; harmless on an `id.lock`. SAFETY: flock reads no memory; descriptor open until `file` drops.
        unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(file), libc::LOCK_UN); }
    } }
pub(in crate::session) struct WriteLease(pub(in crate::session) Arc<WriteLeaseInner>);
impl WriteLease {
    pub(in crate::session) fn direct(file: File) -> Self { Self(Arc::new(WriteLeaseInner { file: Mutex::new(file), owner: std::sync::atomic::AtomicU64::new(0) })) } pub(in crate::session) fn claim(&self) -> u64 { self.0.owner.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 } pub(in crate::session) fn claim_if_free(&self) -> Option<u64> { self.0.owner.compare_exchange(0, 1, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst).ok().map(|_| 1) } pub(in crate::session) fn owner_current(&self) -> u64 { self.0.owner.load(std::sync::atomic::Ordering::SeqCst) } }

/// Takes the exclusive lock on session id `id` in `dir`, which a new session with that id holds for
/// its first write. It blocks until the holder releases it. The name does not end in `.jsonl`, so
/// the session listing ignores it.
pub(super) fn acquire_id_lock(dir: &Path, id: &str) -> Result<WriteLease> {
    create_dir_all_private(dir)
        .with_context(|| format!("creating session directory {}", dir.display()))?;
    let lock_path = dir.join(format!("{id}.id.lock"));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("opening session id lock {}", lock_path.display()))?;
    let result =
        unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) };
    if result != 0 {
        bail!("locking session id {id}: {}", std::io::Error::last_os_error());
    }
    Ok(WriteLease::direct(file))
}

/// What a manager may do to its session file. A lease is shared by every manager of the file in
/// this process; a `Writer` owns it while its `epoch` is the latest claimed on that lease.
pub(super) enum WriteAccess {
    /// A temporary writer (a rename, rows recorded at the tip): always writes, beside the owner.
    /// Without a lease after `release_lease`.
    Side(Option<WriteLease>),
    /// Holds no lease and has not owned one: may write, and its first append takes the lease.
    Unleased,
    /// Holds a lease another manager owns.
    Candidate(WriteLease),
    /// The owner, until a later claim.
    Writer { lease: WriteLease, epoch: u64 },
    /// Owned the lease and released it: may not write.
    Released,
}

impl WriteAccess {
    /// The access of an open: owns a lease nothing owns yet, else stands behind the owner.
    pub(super) fn if_free(lease: Option<WriteLease>) -> Self {
        match lease {
            None => Self::Unleased,
            Some(lease) => match lease.claim_if_free() {
                Some(epoch) => Self::Writer { lease, epoch },
                None => Self::Candidate(lease),
            },
        }
    }

    pub(super) fn lease(&self) -> Option<&WriteLease> {
        match self {
            Self::Side(lease) => lease.as_ref(),
            Self::Candidate(lease) | Self::Writer { lease, .. } => Some(lease),
            Self::Unleased | Self::Released => None,
        }
    }

    fn check(&self) -> Result<()> {
        let may = match self {
            Self::Side(_) | Self::Unleased => true,
            Self::Writer { lease, epoch } => lease.owner_current() == *epoch,
            Self::Candidate(_) | Self::Released => false,
        };
        if !may {
            bail!("session lease superseded by a same-process reopen; this manager must not append");
        }
        Ok(())
    }

    /// The first write of a manager with no lease, on the one it just took: keeps it only if
    /// nothing owns it, so an owned file stays owned.
    pub(super) fn keep_if_free(&mut self, lease: &WriteLease) {
        let lease = lease.share();
        *self = match lease.claim_if_free() {
            Some(epoch) => Self::Writer { lease, epoch },
            None => Self::Unleased,
        };
    }

    /// Drops the lease. A side writer stays one; an owner may no longer write.
    fn release(&mut self) {
        *self = match self {
            Self::Side(_) => Self::Side(None),
            Self::Unleased | Self::Candidate(_) => Self::Unleased,
            Self::Writer { .. } | Self::Released => Self::Released,
        };
    }
}

impl WriteLease {
    fn share(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl SessionManager {
    /// Takes the exclusive write lease on the session. The lock sits on the open file
    /// description, which a process forked on another thread shares until it execs, so the
    /// guard unlocks explicitly and does not rely on closing the descriptor.
    pub(super) fn acquire_write_lease(path: &Path) -> Result<WriteLease> {
        take_write_lease(path, libc::LOCK_EX | libc::LOCK_NB)
    }

    /// Waits for queued transcript writes before the lease drops, so the file is never left with
    /// unlanded writes once no lease guards it.
    pub(super) fn release_lease(&mut self) {
        self.flush_transcript();
        self.write.release();
        self.close_writer();
    }

    /// Deletes this session's file with its sidecars and returns the removed paths. Refused unless
    /// this manager may write the file, so a replaced one cannot delete the new owner's. The lease
    /// is held until the files are gone; a failed delete leaves the manager writing.
    pub fn delete_files(&mut self) -> Result<Vec<PathBuf>> {
        let Some(path) = self.file.as_deref().map(plain_path) else {
            bail!("this session saves no file");
        };
        if matches!(self.write, WriteAccess::Unleased) {
            self.write = WriteAccess::if_free(Some(Self::acquire_write_lease(&path)?));
        }
        self.check_lease_owner()?;
        // No queued line or cached handle may outlive the unlink.
        self.flush_transcript();
        self.close_writer();
        let removed = delete_session_files(&path)?;
        self.write.release();
        Ok(removed)
    }

    /// `acquire_write_lease_try`: the non-blocking form, for the join poll in `persist_claimed`.
    pub(super) fn acquire_write_lease_try(path: &Path) -> Result<Option<WriteLease>> {
        take_write_lease_try(path, libc::LOCK_EX | libc::LOCK_NB)
    }

    /// The write lease on `path` without waiting: `None` when another holder owns it, so this load
    /// proceeds unleased instead of failing. Any other failure propagates, as a leased open's does.
    pub(super) fn try_acquire_write_lease(path: &Path) -> Result<Option<WriteLease>> {
        if lease_held_elsewhere(path) {
            return Ok(None);
        }
        match Self::acquire_write_lease(path) {
            Ok(lease) => Ok(Some(lease)),
            Err(error) if lease_held_elsewhere(path) => {
                let _ = error;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Makes this manager the file's writer, taking over from any other in this process: the only
    /// takeover there is. An open that finds the file free is already the writer; one that does not
    /// is a candidate and cannot write until installed. No change without a lease.
    pub fn install(&mut self) {
        let Some(lease) = self.write.lease().map(WriteLease::share) else {
            return;
        };
        let epoch = lease.claim();
        self.write = WriteAccess::Writer { lease, epoch };
    }

    /// Takes the write lease on this session's file for the session's life, unless it already holds
    /// one. A second process then fails here, not on its first append. It takes nothing over: an
    /// open's rule applies, so a file another manager of this process owns leaves a candidate.
    pub fn take_lifetime_lease(&mut self) -> Result<()> {
        let Some(path) = self.file.as_deref() else {
            return Ok(());
        };
        if self.write.lease().is_none() {
            self.write = WriteAccess::if_free(Some(Self::acquire_write_lease(&plain_path(path))?));
        }
        Ok(())
    }

    pub(in crate::session) fn check_lease_owner(&self) -> Result<()> {
        self.write.check()
    }
}
