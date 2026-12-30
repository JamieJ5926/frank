//! The process's resource limits, raised at daemon start so every child inherits them. A daemon
//! hosts many sessions, every session starts a few children, and the daemon holds two or three
//! pipes for each of them, so a soft limit inherited from a login shell (`ulimit -n 256`) runs out
//! long before the lanes do. The same holds for `RLIMIT_NPROC`: a login shell's soft process limit
//! is what every lane's children would otherwise inherit.

/// A soft limit before and after a raise, so a start can log both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SoftLimit {
    /// The soft limit the process started with.
    pub before: u64,
    /// The soft limit in force afterwards, which every child inherits.
    pub after: u64,
}

/// The `resource` argument of `getrlimit` and `setrlimit`: libc types it `c_int` on macOS and
/// `__rlimit_resource_t` on Linux, and the `RLIMIT_*` constants carry the same type.
#[cfg(target_os = "macos")]
type Resource = libc::c_int;
#[cfg(not(target_os = "macos"))]
type Resource = libc::__rlimit_resource_t;

/// Raises the soft `RLIMIT_NOFILE` to the hard limit and reports what it was and is now.
///
/// The hard limit is kept, so nothing here admits more descriptors than the machine allows. macOS
/// refuses a soft limit above `kern.maxfilesperproc`, which an unlimited hard limit does not
/// reflect, so the target is capped there. A limit already at the target is left alone. An error
/// leaves the limit as it was and is the caller's to report, because nothing has failed yet: the
/// process simply keeps the small limit it was given.
pub fn raise_soft_limit() -> std::io::Result<SoftLimit> {
    raise(libc::RLIMIT_NOFILE, per_process_max())
}

/// Raises the soft `RLIMIT_NPROC` to the hard limit, with no cap below it, and reports what it was
/// and is now. The hard limit is kept, and an error is the caller's to report, as for
/// `raise_soft_limit`.
pub fn raise_process_limit() -> std::io::Result<SoftLimit> {
    raise(libc::RLIMIT_NPROC, None)
}

/// Sets the soft `RLIMIT_NPROC` to `min(hard, cap)`. `None` is the hard limit. Unlike
/// [`raise_process_limit`], this also lowers a soft limit that is already above the cap, so a
/// `daemon.processLimit` below the hard limit takes effect after the start-up raise.
pub fn apply_process_limit(cap: Option<u64>) -> std::io::Result<SoftLimit> {
    set_soft(libc::RLIMIT_NPROC, cap)
}

/// The soft `RLIMIT_NPROC` in force, which is what `frank daemon status` prints.
pub fn soft_process_limit() -> std::io::Result<u64> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes only into the struct passed to it.
    if unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(limit.rlim_cur)
}

/// Sets the soft limit of `resource` to the hard limit, or to `cap` when the hard limit is higher.
fn raise(resource: Resource, cap: Option<u64>) -> std::io::Result<SoftLimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes only into the struct passed to it.
    if unsafe { libc::getrlimit(resource, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let before = limit.rlim_cur;
    let target = cap.map_or(limit.rlim_max, |max| limit.rlim_max.min(max));
    if target > before {
        limit.rlim_cur = target;
        // SAFETY: setrlimit reads only the struct passed to it, and rlim_max is the one inherited.
        if unsafe { libc::setrlimit(resource, &limit) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(SoftLimit {
        before,
        after: limit.rlim_cur,
    })
}

/// Sets the soft limit to the hard limit, or to `cap` when that is lower. A limit already at the
/// target is left alone.
fn set_soft(resource: Resource, cap: Option<u64>) -> std::io::Result<SoftLimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes only into the struct passed to it.
    if unsafe { libc::getrlimit(resource, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let before = limit.rlim_cur;
    let target = cap.map_or(limit.rlim_max, |max| limit.rlim_max.min(max));
    if target != before {
        limit.rlim_cur = target;
        // SAFETY: setrlimit reads only the struct passed to it, and rlim_max is the one inherited.
        if unsafe { libc::setrlimit(resource, &limit) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(SoftLimit {
        before,
        after: limit.rlim_cur,
    })
}

/// The most descriptors one process may hold, on the systems that cap it below the hard limit.
#[cfg(target_os = "macos")]
fn per_process_max() -> Option<u64> {
    let mut per_process: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: sysctlbyname reads a sysctl of the size `size` names into the buffer it points at.
    let read = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            std::ptr::from_mut(&mut per_process).cast(),
            std::ptr::from_mut(&mut size),
            std::ptr::null_mut(),
            0,
        )
    };
    (read == 0).then(|| per_process.unsigned_abs().into())
}

/// No cap below the hard limit: on Linux the hard limit is already at most `fs.nr_open`, the most
/// one process may hold.
#[cfg(not(target_os = "macos"))]
fn per_process_max() -> Option<u64> {
    None
}
