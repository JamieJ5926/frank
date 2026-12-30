//! The Landlock box: where bubblewrap cannot run, the kernel lets a bash command write only under the box's write
//! roots and binds or connects no TCP or UDP socket. The box is applied by the Landlock wrapper, which is the command's
//! own argv: `Sandbox::landlock_command` runs this executable with `__frank-landlock-exec`, the wrapper builds the
//! ruleset and applies it to its own process, then execs the command. Argv reaches the command through the exec helper
//! and a pty, where a `pre_exec` step would not. The box needs the Landlock ABI that denies TCP and UDP ports; an older
//! kernel is not offered a box. Landlock's network rules name ports, not addresses, so a box with no network rule denies
//! loopback too: bubblewrap and Seatbelt keep loopback.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

const SYS_CREATE_RULESET: libc::c_long = 444;
const SYS_ADD_RULE: libc::c_long = 445;
const SYS_RESTRICT_SELF: libc::c_long = 446;
const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: libc::c_long = 1;

const FS_WRITE_FILE: u64 = 1 << 1;
const FS_REMOVE_DIR: u64 = 1 << 4;
const FS_REMOVE_FILE: u64 = 1 << 5;
const FS_MAKE_CHAR: u64 = 1 << 6;
const FS_MAKE_DIR: u64 = 1 << 7;
const FS_MAKE_REG: u64 = 1 << 8;
const FS_MAKE_SOCK: u64 = 1 << 9;
const FS_MAKE_FIFO: u64 = 1 << 10;
const FS_MAKE_BLOCK: u64 = 1 << 11;
const FS_MAKE_SYM: u64 = 1 << 12;
/// ABI 2.
const FS_REFER: u64 = 1 << 13;
/// ABI 3.
const FS_TRUNCATE: u64 = 1 << 14;
/// ABI 4.
const NET_BIND_TCP: u64 = 1 << 0;
const NET_CONNECT_TCP: u64 = 1 << 1;
/// ABI 10.
const NET_BIND_UDP: u64 = 1 << 2;
const NET_CONNECT_SEND_UDP: u64 = 1 << 3;

/// The write rights every box handles, on a directory.
const BASE_WRITE: u64 = FS_WRITE_FILE
    | FS_REMOVE_DIR
    | FS_REMOVE_FILE
    | FS_MAKE_CHAR
    | FS_MAKE_DIR
    | FS_MAKE_REG
    | FS_MAKE_SOCK
    | FS_MAKE_FIFO
    | FS_MAKE_BLOCK
    | FS_MAKE_SYM;

/// `struct landlock_ruleset_attr` up to its network field: the kernel accepts this size on every ABI, the zeroed
/// network field included.
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
}

/// `struct landlock_path_beneath_attr`, packed as the kernel reads it.
#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// The highest Landlock ABI the kernel reports, or -1 when it has none.
fn abi() -> libc::c_long {
    // SAFETY: a null attribute with size 0 and the version flag only asks for the ABI number.
    unsafe {
        libc::syscall(
            SYS_CREATE_RULESET,
            std::ptr::null::<libc::c_void>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    }
}

/// The Landlock ABI that denies TCP and UDP ports. Below it the box cannot deny the network, so no box is offered.
const NETWORK_ABI: libc::c_long = 10;

/// Whether the kernel applies the box here: a Landlock ABI that denies the network.
pub(crate) fn works() -> bool {
    abi() >= NETWORK_ABI
}

/// A ruleset that grants the write rights under each write root and no network right.
pub(crate) struct Ruleset {
    fd: OwnedFd,
}

impl Ruleset {
    /// The ruleset for a box that writes under `write_roots` and `/dev/null`. A root that does not exist is an error.
    pub(crate) fn new(write_roots: &[PathBuf]) -> io::Result<Self> {
        if abi() < NETWORK_ABI {
            return Err(io::Error::from_raw_os_error(libc::ENOSYS));
        }
        let fs = BASE_WRITE | FS_REFER | FS_TRUNCATE;
        let net = NET_BIND_TCP | NET_CONNECT_TCP | NET_BIND_UDP | NET_CONNECT_SEND_UDP;
        let attr = RulesetAttr {
            handled_access_fs: fs,
            handled_access_net: net,
        };
        // SAFETY: `attr` is a live `RulesetAttr` of the size passed, and the flags are zero.
        let raw = unsafe {
            libc::syscall(
                SYS_CREATE_RULESET,
                &attr as *const RulesetAttr,
                std::mem::size_of::<RulesetAttr>(),
                0u32,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful `landlock_create_ruleset` returns a new descriptor this process owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw as libc::c_int) };
        let ruleset = Self { fd };
        for root in write_roots {
            ruleset.allow(root, fs)?;
        }
        ruleset.allow(&Path::new(crate::DEV_DIR).join("null"), FS_WRITE_FILE)?;
        Ok(ruleset)
    }

    /// Adds a rule granting `rights` under `path`. A file takes only the rights a file has.
    fn allow(&self, path: &Path, rights: u64) -> io::Result<()> {
        let c_path = CString::new(path.as_os_str().as_encoded_bytes()).map_err(io::Error::other)?;
        // SAFETY: `c_path` is a NUL-terminated path; `O_PATH` opens it without reading it.
        let opened = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if opened < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `open` returned a new descriptor this process owns.
        let parent = unsafe { OwnedFd::from_raw_fd(opened) };
        let allowed = if path.is_dir() {
            rights
        } else {
            rights & (FS_WRITE_FILE | FS_TRUNCATE)
        };
        let rule = PathBeneathAttr {
            allowed_access: allowed,
            parent_fd: parent.as_raw_fd(),
        };
        // SAFETY: `rule` is a live `PathBeneathAttr` and both descriptors are open.
        let added = unsafe {
            libc::syscall(
                SYS_ADD_RULE,
                self.fd.as_raw_fd(),
                RULE_PATH_BENEATH,
                &rule as *const PathBeneathAttr,
                0u32,
            )
        };
        if added < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Applies `ruleset` to the calling process: no new privileges, then the restriction. The process and every program it
/// execs keep it.
pub(crate) fn restrict(ruleset: &Ruleset) -> io::Result<()> {
    // SAFETY: `prctl` with these arguments only sets the no-new-privileges bit.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is the ruleset `Ruleset::new` built and it stays open until the exec.
    if unsafe { libc::syscall(SYS_RESTRICT_SELF, ruleset.fd.as_raw_fd(), 0u32) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The wrapper's argv after the marker: `<write-root>... -- <program> [argument]...`. It applies the box to this
/// process, then execs the program with its arguments; the program is this process's image from then on. A failure
/// prints a plain line and exits 126, or 127 when the program is missing, so the command never runs unboxed.
pub(crate) fn exec_wrapped(mut args: std::env::ArgsOs) -> ! {
    use std::os::unix::process::CommandExt;

    let mut roots = Vec::new();
    for arg in args.by_ref() {
        if arg.as_encoded_bytes() == b"--" {
            break;
        }
        roots.push(PathBuf::from(arg));
    }
    let Some(program) = args.next() else {
        eprintln!("frank: {} is missing its program", crate::LANDLOCK_EXEC_MARKER);
        std::process::exit(126);
    };
    if let Err(error) = Ruleset::new(&roots).and_then(|ruleset| restrict(&ruleset)) {
        eprintln!("frank: cannot apply the Landlock box to {}: {error}", program.to_string_lossy());
        std::process::exit(126);
    }
    let error = std::process::Command::new(&program).args(args).exec();
    eprintln!("frank: cannot run {}: {error}", program.to_string_lossy());
    std::process::exit(if error.kind() == std::io::ErrorKind::NotFound { 127 } else { 126 });
}
