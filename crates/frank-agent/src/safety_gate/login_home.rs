//! The home directory of the login account, which the delete gate guards beside HOME: the installed
//! launcher sets HOME to a Frank-owned folder, so HOME alone does not name the user's own folders.

use std::path::PathBuf;

/// The home directory from the passwd entry of the user this process runs as; HOME is not read. `None`
/// when there is no entry or its directory is empty or relative.
#[cfg(unix)]
pub(super) fn login_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: a zeroed passwd is a valid out-parameter; getpwuid_r fills it and `buf` for the call.
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut entry: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: `pwd`, `buf` and `entry` are live for the call and `buf.len()` is its real size.
    let status = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut entry,
        )
    };
    if status != 0 || entry.is_null() {
        return None;
    }
    // SAFETY: `entry` is non-null, so `pwd.pw_dir` is a NUL-terminated string inside `buf`.
    let dir = unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) };
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
        .filter(|home| home.is_absolute())
}

#[cfg(not(unix))]
pub(super) fn login_home() -> Option<PathBuf> {
    None
}
