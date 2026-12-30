//! The hidden `__frank-session` entry of our own binaries. std forks the whole parent for any command
//! with a `pre_exec` step, so `new_session` instead posix_spawns this executable, which gives itself
//! the session, limits, priority and owner token and then execs the real command under the same pid.

#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::OnceLock;

/// `argv[1]` of a helper run. After it come the soft and hard process limits (`-` for none), the nice
/// level, the owner token path (empty for none), the program and the program's arguments.
#[cfg(unix)]
pub(crate) const MARKER: &str = "__frank-session";

/// The path this process spawns the helper from, unset where children are forked.
#[cfg(unix)]
static HELPER: OnceLock<PathBuf> = OnceLock::new();

#[cfg(unix)]
pub(crate) fn helper() -> Option<&'static Path> {
    HELPER.get().map(PathBuf::as_path)
}

/// Must be the first statement of `main` in a binary that serves as its own exec helper. When this
/// process was started as the helper it execs the command and never returns; otherwise it registers
/// this executable as the helper for `new_session`.
pub fn init() {
    #[cfg(unix)]
    {
        let mut args = std::env::args_os();
        if args.nth(1).is_some_and(|arg| arg == *MARKER) {
            run(args);
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if HELPER.get().is_none() {
            match helper_path() {
                Ok(path) => {
                    let _ = HELPER.set(path);
                }
                Err(error) => eprintln!("frank-proc: no exec helper, children are forked: {error}"),
            }
        }
    }
}

/// A helper joins its parent's process group to call `setsid`, which it cannot when that group is
/// outside this pid namespace and reads as 0.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn visible_group() -> std::io::Result<()> {
    // SAFETY: getpgrp takes no arguments and reads no memory.
    if unsafe { libc::getpgrp() } <= 0 {
        return Err(std::io::Error::other("the process group is outside this pid namespace"));
    }
    Ok(())
}

/// The running image, which stays reachable after the binary is replaced or deleted.
#[cfg(target_os = "linux")]
fn helper_path() -> std::io::Result<PathBuf> {
    visible_group()?;
    let path = PathBuf::from("/proc/self/exe");
    std::fs::metadata(&path)?;
    Ok(path)
}

/// The directory that holds one hard link per executable image, in the install root or beside the
/// executable.
#[cfg(target_os = "macos")]
const HELPER_DIR: &str = ".frank-exec-helper";

/// Starts the name of an image's link, `image-<device>-<inode>`. It is not a number: an older
/// version removes the entries that start with the pid of a process that is gone.
#[cfg(target_os = "macos")]
const IMAGE_PREFIX: &str = "image-";

/// A hard link to this executable, so the helper survives an update that replaces or deletes the
/// binary. Every process of one image shares the link and only the first makes it: linking or
/// unlinking changes the inode's ctime, after which macOS scans the binary again.
#[cfg(target_os = "macos")]
fn helper_path() -> std::io::Result<PathBuf> {
    use std::os::fd::IntoRawFd;
    use std::os::unix::fs::MetadataExt;

    visible_group()?;
    let exe = std::env::current_exe()?.canonicalize()?;
    let Some(parent) = exe.parent() else {
        return Err(std::io::Error::other("the executable path names no directory"));
    };
    // An installed executable resolves into `.frank-install/generations/<id>/`, which a later install
    // removes. frank-update's `generations` owns that layout and leaves other `.frank-install` entries.
    let root = parent
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|part| part == ".frank-install"));
    let dir = root.unwrap_or(parent).join(HELPER_DIR);
    std::fs::create_dir_all(&dir)?;
    // A shared lock on the image until this process exits or execs: `prune` removes a link only
    // under the exclusive one. std opens the file close-on-exec, so no child keeps the lock.
    let image = std::fs::File::open(&exe)?;
    image.lock_shared()?;
    let meta = image.metadata()?;
    let entry = dir.join(format!("{IMAGE_PREFIX}{}-{}", meta.dev(), meta.ino()));
    // Before the link is made, so an entry of this name that is some other file (a copied
    // directory) is gone by then.
    prune(&dir);
    let linked = || {
        std::fs::symlink_metadata(&entry)
            .is_ok_and(|found| (found.dev(), found.ino()) == (meta.dev(), meta.ino()))
    };
    // A process that started at the same moment may make the link first.
    if !linked()
        && let Err(error) = std::fs::hard_link(&exe, &entry)
        && !linked()
    {
        return Err(error);
    }
    // Never closed, so the lock lasts as long as this process image.
    let _ = image.into_raw_fd();
    Ok(entry)
}

/// Removes the links of images that have no other name left and that no process holds, and the
/// `<pid>-<binary name>` entries older versions made for processes that are gone. An entry that
/// cannot be read or removed is left for a later start.
#[cfg(target_os = "macos")]
fn prune(dir: &Path) {
    use std::os::unix::fs::MetadataExt;

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        if name.starts_with(IMAGE_PREFIX) {
            // A link with another name left is not opened. The lock lasts over the removal.
            if std::fs::symlink_metadata(&path).is_ok_and(|found| found.nlink() == 1)
                && let Ok(image) = std::fs::File::open(&path)
                && image.try_lock().is_ok()
            {
                let _ = std::fs::remove_file(&path);
            }
        } else {
            let pid = name.split_once('-').and_then(|(pid, _)| pid.parse::<i32>().ok());
            if pid.is_some_and(|pid| pid > 0 && !crate::process_groups::process_exists(pid)) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// Removes the images under an install root that no name and no process keeps. `prune` otherwise runs only when
/// a process starts from that directory, so a binary a reload replaced stayed on disk until the next start.
pub fn prune_installed(install_root: &std::path::Path) {
    #[cfg(target_os = "macos")]
    {
        let dir = install_root.join(HELPER_DIR);
        if dir.is_dir() {
            prune(&dir);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = install_root;
}

/// The helper run: sets this process up and replaces it with the command.
#[cfg(unix)]
fn run(mut args: std::env::ArgsOs) -> ! {
    let mut next = || args.next();
    let (Some(soft), Some(hard), Some(nice), Some(token), Some(program)) =
        (next(), next(), next(), next(), next())
    else {
        eprintln!("frank: {MARKER} is missing arguments");
        std::process::exit(126);
    };
    let error = exec(&soft, &hard, &nice, &token, &program, args);
    eprintln!("frank: cannot run {}: {error}", program.to_string_lossy());
    std::process::exit(if error.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 });
}

/// Returns only on failure.
#[cfg(unix)]
fn exec(
    soft: &std::ffi::OsStr,
    hard: &std::ffi::OsStr,
    nice: &std::ffi::OsStr,
    token: &std::ffi::OsStr,
    program: &std::ffi::OsStr,
    args: std::env::ArgsOs,
) -> std::io::Error {
    use std::os::fd::IntoRawFd;
    use std::os::unix::process::CommandExt;

    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidInput);
    let number = |text: &std::ffi::OsStr| text.to_str().and_then(|text| text.parse::<libc::rlim_t>().ok());
    let limit = if soft == "-" {
        None
    } else {
        let (Some(rlim_cur), Some(rlim_max)) = (number(soft), number(hard)) else {
            return invalid();
        };
        Some(libc::rlimit { rlim_cur, rlim_max })
    };
    let Some(nice) = nice.to_str().and_then(|text| text.parse::<u8>().ok()) else {
        return invalid();
    };
    // The descriptor is never closed here: exec closes the original, and the copy on `OWNER_FD` stays.
    let token = if token.is_empty() {
        None
    } else {
        match std::fs::OpenOptions::new().append(true).open(token) {
            Ok(file) => Some(file.into_raw_fd()),
            Err(error) => {
                eprintln!("frank-proc: lane owner token {}: {error}", token.to_string_lossy());
                None
            }
        }
    };
    if let Err(error) =
        lead_own_session().and_then(|()| crate::process_groups::set_up_child(token, limit, nice))
    {
        return error;
    }
    std::process::Command::new(program).args(args).exec()
}

/// posix_spawn made this process its group's leader, and `setsid` refuses a leader. It rejoins the
/// parent's group and calls `setsid` at once: `kill(-pid)` misses only between those two calls. With
/// the parent gone its group is in another session or unreadable, and this fails.
#[cfg(unix)]
fn lead_own_session() -> std::io::Result<()> {
    // SAFETY: these calls read no memory; setpgid changes only this process's group.
    if unsafe { libc::setpgid(0, libc::getpgid(libc::getppid())) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    crate::process_groups::lead_session()
}
