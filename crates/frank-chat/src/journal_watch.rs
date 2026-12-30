//! Wakes the idle chat when the approval journal changes, through a kqueue `EVFILT_VNODE` watch.
//!
//! References: none found (repo grep for EVFILT_VNODE/kqueue; reference repos pi-mono, prime-agent,
//! jcode, earlier Frank release, oh-my-pi; `gh search code` for `EVFILT_VNODE kqueue`, Rust-filtered and
//! unfiltered). The hits were prose in other repos and a doc note in oh-my-pi
//! `pi-builtins/src/tail.rs`, none with a raw libc kqueue loop to lift.

#[cfg(target_os = "macos")]
mod kqueue {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::ptr;

    use tokio::io::Interest;
    use tokio::io::unix::AsyncFd;

    /// The journal file name inside the approvals directory; `TicketStore` writes this name.
    const JOURNAL: &str = "approvals.jsonl";

    const DIR_NOTES: u32 = libc::NOTE_WRITE | libc::NOTE_DELETE | libc::NOTE_RENAME;
    const FILE_NOTES: u32 = libc::NOTE_WRITE
        | libc::NOTE_EXTEND
        | libc::NOTE_DELETE
        | libc::NOTE_RENAME
        | libc::NOTE_ATTRIB;

    const NO_WAIT: libc::timespec = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };

    const EMPTY: libc::kevent = libc::kevent {
        ident: 0,
        filter: 0,
        flags: 0,
        fflags: 0,
        data: 0,
        udata: ptr::null_mut(),
    };

    /// The journal is written by the chat key, `frank approvals resolve` and the gate, which are
    /// separate processes, so the daemon cannot push verdicts and a kqueue watch is the event.
    ///
    /// Holds a kqueue over the approvals directory and, once it exists, the journal file. `changed`
    /// resolves when either one is written, renamed or deleted, or when the directory is created, removed
    /// or renamed.
    pub(crate) struct JournalWatch {
        fd: AsyncFd<OwnedFd>,
        file: PathBuf,
        /// The approvals directory, whose watch `dir_fd` holds while it is missing or not yet there.
        dir: PathBuf,
        /// Held open: the directory watch is on this descriptor's vnode, so closing it drops the watch.
        /// It is the approvals directory when `on_target`, else its nearest existing ancestor.
        dir_fd: OwnedFd,
        /// Whether `dir_fd` is the approvals directory itself. `false` while the directory is missing.
        on_target: bool,
        /// Held open for the same reason; `None` until the journal exists, and again after it is
        /// deleted or renamed away.
        file_fd: Option<OwnedFd>,
    }

    /// Opens the watch on `dir`, or on its nearest existing ancestor while `dir` is missing. `None` when
    /// the kqueue or no directory can be watched; the caller then keeps its timer. Must run inside a tokio runtime, as `AsyncFd` requires one.
    pub(crate) fn open(dir: &Path) -> Option<JournalWatch> {
        // SAFETY: kqueue takes no arguments and returns a new descriptor or -1.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return None;
        }
        // SAFETY: kqueue returned a new descriptor that nothing else owns.
        let kq = unsafe { OwnedFd::from_raw_fd(kq) };
        // SAFETY: `kq` is a descriptor this function owns; F_SETFD only sets its close-on-exec flag.
        if unsafe { libc::fcntl(kq.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return None;
        }
        let (dir_fd, on_target) = match open_path(dir) {
            Some(fd) => (fd, true),
            // Exists but cannot be opened (no read permission): a kqueue cannot watch it, so keep the timer.
            None if dir.try_exists().unwrap_or(false) => return None,
            None => (nearest(dir)?, false),
        };
        if !register(kq.as_raw_fd(), dir_fd.as_raw_fd(), DIR_NOTES) {
            return None;
        }
        let mut watch = JournalWatch {
            // SAFETY: `kq` is an owned kqueue descriptor, kept open by this struct for its whole life; a
            // kqueue is only ever readable.
            fd: unsafe { AsyncFd::register_with_interest(kq, Interest::READABLE) }.ok()?,
            file: dir.join(JOURNAL),
            dir: dir.to_path_buf(),
            dir_fd,
            on_target,
            file_fd: None,
        };
        // A removal or appearance between the look above and the registration raises no event on the new
        // watch. Re-open the target now, so the watch sits on the directory as it is after the registration.
        watch.dir_event(libc::NOTE_DELETE);
        Some(watch)
    }

    impl JournalWatch {
        /// Resolves after at least one event on the journal, or on the directory when the target is created,
        /// removed or renamed, has been drained from the kqueue. Cancel-safe: the kqueue keeps undrained
        /// events, so a dropped call loses nothing.
        pub(crate) async fn changed(&mut self) {
            loop {
                let Ok(mut ready) = self.fd.readable().await else {
                    // The reactor is gone, so no event can arrive; wait forever instead of spinning.
                    return std::future::pending().await;
                };
                let kq = ready.get_inner().as_raw_fd();
                let dir_ident = self.dir_fd.as_raw_fd() as usize;
                let mut event = EMPTY;
                let mut woke = false;
                let mut dir_fired = false;
                let mut dir_fflags = 0;
                loop {
                    // SAFETY: no change list is passed; `event` holds room for one event and `NO_WAIT` is a zero timeout.
                    let n = unsafe { libc::kevent(kq, ptr::null(), 0, &mut event, 1, &NO_WAIT) };
                    if n <= 0 {
                        break;
                    }
                    if event.ident == dir_ident {
                        dir_fired = true;
                        dir_fflags |= event.fflags;
                    } else {
                        woke = true;
                        if event.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME) != 0
                            && self
                                .file_fd
                                .as_ref()
                                .is_some_and(|f| f.as_raw_fd() as usize == event.ident)
                        {
                            self.file_fd = None;
                        }
                    }
                }
                ready.clear_ready();
                if dir_fired && self.dir_event(dir_fflags) {
                    woke = true;
                }
                if woke {
                    return;
                }
            }
        }

        /// Acts on the directory watch's events, `fflags` being their union, and reports whether they wake
        /// the caller. While the target is missing, events on its ancestor wake only once it appears.
        fn dir_event(&mut self, fflags: u32) -> bool {
            let was_on_target = self.on_target;
            if was_on_target && fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME) == 0 {
                self.watch_file();
                return true;
            }
            // The target is missing or was just removed: watch its nearest existing ancestor, which may have
            // moved since the last look, then the target if it exists. A directory made before this watch
            // registers produces no event, so resolve it again until the watch holds the directory as it stands.
            self.file_fd = None;
            loop {
                if let Some(fd) = nearest(&self.dir) {
                    self.watch_dir(fd, false);
                }
                let Some(fd) = open_path(&self.dir) else {
                    return was_on_target;
                };
                if !self.watch_dir(fd, true) {
                    break;
                }
                // A removal between open_path and the registration raised no event on the new watch: resolve again.
                if open_path(&self.dir).and_then(|now| vnode(&now)) == vnode(&self.dir_fd) {
                    break;
                }
            }
            self.watch_file();
            true
        }

        /// Moves the directory watch to `fd`. Closing the old descriptor drops its registration.
        fn watch_dir(&mut self, fd: OwnedFd, on_target: bool) -> bool {
            if register(self.fd.get_ref().as_raw_fd(), fd.as_raw_fd(), DIR_NOTES) {
                self.dir_fd = fd;
                self.on_target = on_target;
                return true;
            }
            false
        }

        /// Registers the journal watch once the journal exists and is not already watched. A failed
        /// registration is retried on the next directory event.
        fn watch_file(&mut self) {
            if self.file_fd.is_some() {
                return;
            }
            loop {
                let Some(fd) = open_path(&self.file) else {
                    return;
                };
                if !register(self.fd.get_ref().as_raw_fd(), fd.as_raw_fd(), FILE_NOTES) {
                    return;
                }
                // A rename or unlink between open_path and the registration raised no event on the new watch: resolve again.
                let same = open_path(&self.file).and_then(|now| vnode(&now));
                if same.is_some() && same == vnode(&fd) {
                    self.file_fd = Some(fd);
                    return;
                }
            }
        }
    }

    /// Adds one `EVFILT_VNODE` watch on `fd` to the kqueue `kq`, edge-triggered.
    fn register(kq: libc::c_int, fd: libc::c_int, fflags: u32) -> bool {
        let change = libc::kevent {
            ident: fd as usize,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags,
            data: 0,
            udata: ptr::null_mut(),
        };
        // SAFETY: `change` is one valid, initialized change; no event list is passed.
        unsafe { libc::kevent(kq, &change, 1, ptr::null_mut(), 0, ptr::null()) == 0 }
    }

    /// The nearest existing ancestor of `dir`, opened.
    fn nearest(dir: &Path) -> Option<OwnedFd> {
        dir.ancestors().skip(1).find_map(open_path)
    }

    /// Opens `path` read-only and close-on-exec. `None` when it does not exist or cannot be opened.
    fn open_path(path: &Path) -> Option<OwnedFd> {
        let c = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `c` is a valid NUL-terminated path that lives across the call.
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        // SAFETY: open returned a new descriptor that nothing else owns.
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// The device and inode of the vnode `fd` holds; `None` when fstat fails.
    fn vnode(fd: &OwnedFd) -> Option<(libc::dev_t, libc::ino_t)> {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstat writes into `st` only on success and reads `fd`, which this caller holds open.
        if unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) } < 0 {
            return None;
        }
        // SAFETY: fstat returned 0, so it initialised `st`.
        let st = unsafe { st.assume_init() };
        Some((st.st_dev, st.st_ino))
    }
}

#[cfg(target_os = "macos")]
pub(crate) use kqueue::{JournalWatch, open};

/// Off macOS there is no kqueue: `open` gives `None` and the chat keeps its approvals timer.
#[cfg(not(target_os = "macos"))]
pub(crate) enum JournalWatch {}

#[cfg(not(target_os = "macos"))]
pub(crate) fn open(_dir: &std::path::Path) -> Option<JournalWatch> {
    None
}

#[cfg(not(target_os = "macos"))]
impl JournalWatch {
    pub(crate) async fn changed(&mut self) {
        match *self {}
    }
}

