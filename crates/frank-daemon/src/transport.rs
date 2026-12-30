//! The listening half of the daemon's transport: a Unix socket that accepts [`UnixTransport`]
//! connections.
//!
//! The line stream itself lives in `frank_rpc::transport`, because the client needs the same
//! type; this file is the side only a server has: the Unix socket, and the TCP listener for
//! `daemon.listen`, whose connections the server gates on the host token.
//!
//! Source: old Frank `crates/frank_daemon/src/transport.rs` (1368 lines), the Unix-socket accept
//! half only. The rmux, pane and landing paths are dropped.

use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::path::{Path, PathBuf};

use frank_rpc::transport::{TcpTransport, UnixTransport};
use tokio::net::{TcpListener, UnixListener};

pub(crate) mod reload_gate;

/// Sets or clears `FD_CLOEXEC` on `fd`.
pub(crate) fn set_close_on_exec(fd: RawFd, on: bool) -> io::Result<()> {
    // SAFETY: fcntl with F_GETFD and F_SETFD only reads and writes the descriptor's flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let next = if on {
        flags | libc::FD_CLOEXEC
    } else {
        flags & !libc::FD_CLOEXEC
    };
    // SAFETY: as above.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, next) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Listen backlog requested by [`listen_with_backlog`].
const LISTEN_BACKLOG: libc::c_int = 1024;

/// Re-issues `listen` on `fd`, asking for a backlog of [`LISTEN_BACKLOG`] instead of the one
/// `bind` used. The kernel clamps the request to `kern.ipc.somaxconn` (128 by default on macOS;
/// raising it needs a root sysctl), so a burst beyond that while nothing accepts (as during a
/// reload's exec until the new image's accept loop runs) is refused; the client retries that (see
/// `UnixClient::connect`).
fn listen_with_backlog(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is an open stream socket bound at the daemon socket path; `listen` only sets
    // its pending-connection queue length, and calling it again on an already-listening socket
    // replaces that length.
    if unsafe { libc::listen(fd, LISTEN_BACKLOG) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The pid of the process at the other end of the connected Unix socket `fd`.
#[cfg(target_os = "macos")]
fn peer_pid(fd: RawFd) -> Option<u32> {
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `len` bytes, the size of `pid`.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        )
    };
    u32::try_from(pid).ok().filter(|&pid| rc == 0 && pid > 0)
}

/// The pid of the process that connected the Unix socket `fd`.
#[cfg(target_os = "linux")]
fn peer_pid(fd: RawFd) -> Option<u32> {
    let mut peer = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt writes at most `len` bytes, the size of `peer`.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut peer as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    u32::try_from(peer.pid).ok().filter(|&pid| rc == 0 && pid > 0)
}

/// No other target the daemon builds for is read here.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn peer_pid(_fd: RawFd) -> Option<u32> {
    None
}

/// Whether `pid` has a controlling terminal. False for a process that cannot be read.
#[cfg(target_os = "linux")]
pub(crate) fn has_controlling_terminal(pid: i32) -> bool {
    let Ok(stat) = frank_proc::process_groups::proc_file(pid, "stat") else {
        return false;
    };
    // The command name may hold spaces, so fields count from its closing parenthesis: state,
    // ppid, pgrp, session, tty_nr.
    let Some(comm_end) = stat.iter().rposition(|&byte| byte == b')') else {
        return false;
    };
    String::from_utf8_lossy(&stat[comm_end + 1..])
        .split_whitespace()
        .nth(4)
        .is_some_and(|tty| tty != "0")
}

/// Whether `pid` has a controlling terminal. False for a process that cannot be read.
#[cfg(target_os = "macos")]
pub(crate) fn has_controlling_terminal(pid: i32) -> bool {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo writes at most `size` bytes into `info`.
    let written = unsafe {
        libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size)
    };
    // SAFETY: the call wrote the whole struct when `written` is `size`. NODEV, all ones, is none.
    written == size && !matches!(unsafe { info.assume_init() }.e_tdev, 0 | u32::MAX)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn has_controlling_terminal(_pid: i32) -> bool {
    false
}

/// Checks that `fd` is a stream socket bound at `path`, the socket a reload's previous image passed
/// on. `getsockname` reports the name the socket was bound with, so `path` is the original socket path,
/// not the parked one (a rename does not change it). SO_ACCEPTCONN is not used: macOS refuses it with
/// ENOPROTOOPT. Runs before the fd is owned, so a refused fd is never closed here.
fn check_listening_socket(fd: RawFd, path: &Path) -> io::Result<()> {
    check_listening_socket_generic(fd, path, LISTEN_FD_ENV)
}

fn check_listening_socket_generic(fd: RawFd, path: &Path, label: &str) -> io::Result<()> {
    let reason = |what: &str, error: io::Error| {
        io::Error::new(
            error.kind(),
            format!(
                "{label}={fd} is not the listening socket {}: {what}: {error}",
                path.display()
            ),
        )
    };
    let sock_opt = |name: libc::c_int| -> io::Result<libc::c_int> {
        let mut value: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: getsockopt writes at most `len` bytes, the size of `value`.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                name,
                (&mut value as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(value)
    };
    let sock_type = sock_opt(libc::SO_TYPE).map_err(|error| reason("not a socket", error))?;
    if sock_type != libc::SOCK_STREAM {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label}={fd} is not a stream socket"),
        ));
    }
    // SAFETY: a zeroed sockaddr_un is a valid buffer for getsockname, which writes at most `len` bytes.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    // SAFETY: as above; the cast is to the generic sockaddr the call takes.
    if unsafe { libc::getsockname(fd, (&mut addr as *mut libc::sockaddr_un).cast(), &mut len) } < 0 {
        return Err(reason("no bound address", io::Error::last_os_error()));
    }
    let bound = addr
        .sun_path
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8);
    if addr.sun_family as libc::c_int != libc::AF_UNIX
        || !bound.eq(path.as_os_str().as_bytes().iter().copied())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{label}={fd} is not bound at {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

/// The name a handover-capable build carries. A reload reads it from the bytes of the image it execs
/// (`target_carry`); the target is never run to ask it.
pub const HANDOVER_MARKER: &str = "frank-daemon listen-fd handover v1";

/// The environment variable a reload passes the listening fd in (`self_reload::exec_self`).
pub const LISTEN_FD_ENV: &str = "FRANK_DAEMON_LISTEN_FD";

/// The marker an image carries when it adopts relay listeners and live reverse relay `-R` ssh leases
/// across a reload exec instead of tearing them down before it.
pub const RELAY_CARRY_MARKER: &str = "frank-daemon relay listen-fd handover v2";

/// `<machine>:<fd>:<dev>:<ino>,...` of already-bound relay listeners handed across a reload exec.
pub const RELAY_LISTENERS_ENV: &str = "FRANK_DAEMON_RELAY_LISTENERS";

/// `<machine>:<ssh_pid>:<lease_fd>:<stderr_fd>,...` of live reverse relay forwards across an exec.
pub const RELAY_FORWARDS_ENV: &str = "FRANK_DAEMON_RELAY_FORWARDS";

/// One inherited live reverse relay forward read from [`RELAY_FORWARDS_ENV`].
#[derive(Debug, Clone)]
pub(crate) struct InheritedForward {
    pub name: String,
    pub pid: u32,
    pub lease_fd: RawFd,
    pub stderr_fd: RawFd,
}

/// One inherited relay listener read from [`RELAY_LISTENERS_ENV`]: `dev` and `ino` identify the
/// socket file at bind time (on Linux `fstat` on an AF_UNIX fd reports a sockfs inode instead).
#[derive(Debug, Clone)]
pub(crate) struct InheritedListener {
    pub name: String,
    pub fd: RawFd,
    pub dev: u64,
    pub ino: u64,
}

/// The relay descriptors a reload's previous image left open across this exec. Each raw fd is owned
/// by this process and claimed at most once by `RelayListeners` or `Forwards` at startup.
#[derive(Debug, Clone, Default)]
pub(crate) struct RelayCarry {
    pub listeners: Vec<InheritedListener>,
    pub forwards: Vec<InheritedForward>,
}

/// The handover markers the image at `exe` carries, read from its bytes in one pass: whether it takes
/// the listening socket open across an exec ([`HANDOVER_MARKER`] or [`LISTEN_FD_ENV`]), and whether it
/// adopts relay listeners and live reverse relay `-R` ssh leases across the exec
/// ([`RELAY_CARRY_MARKER`]). One reload asks both questions about the same image, and the markers sit
/// tens of megabytes into the file, so it is read and searched once rather than once per question.
#[derive(Clone, Copy, Default)]
pub(crate) struct TargetCarry {
    pub(crate) takes_fd: bool,
    pub(crate) relay_carry: bool,
}

/// The markers the image at `exe` carries. It takes the listening socket open when it carries
/// [`HANDOVER_MARKER`], or reads [`LISTEN_FD_ENV`] (the round-1 build, 5bdc62f7701, takes the fd and
/// never renames the path back); a target that carries neither takes the rename path
/// ([`handover_socket_path`]). A target that cannot be read counts as one that carries none.
pub(crate) fn target_carry(exe: &Path) -> TargetCarry {
    match names_in_file(
        exe,
        &[
            HANDOVER_MARKER.as_bytes(),
            LISTEN_FD_ENV.as_bytes(),
            RELAY_CARRY_MARKER.as_bytes(),
        ],
    ) {
        Ok(found) => TargetCarry {
            takes_fd: found[0] || found[1],
            relay_carry: found[2],
        },
        Err(_) => TargetCarry::default(),
    }
}

/// Takes ownership of an inherited raw `fd` that is open and not a standard stream, setting
/// close-on-exec so no child spawned before adoption inherits it. Returns `None` (closing nothing)
/// when `fd` is a standard stream or already closed.
pub(crate) fn owned_inherited_fd(fd: RawFd) -> Option<OwnedFd> {
    if fd <= libc::STDERR_FILENO {
        return None;
    }
    // SAFETY: fcntl(F_GETFD) only queries descriptor flags.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 || set_close_on_exec(fd, true).is_err() {
        return None;
    }
    // SAFETY: `fd` is open, above stderr, and nothing else in this process claims ownership of it.
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Takes ownership of inherited relay listener `fd` (closing it on any error) bound at `path`,
/// checks that `path` still names the socket file (`dev`, `ino`) captured at bind time, and returns
/// a nonblocking tokio listener.
pub(crate) fn adopt_relay_listener(
    fd: OwnedFd,
    path: &Path,
    dev: u64,
    ino: u64,
) -> io::Result<UnixListener> {
    let raw = fd.as_raw_fd();
    check_listening_socket_generic(raw, path, "relay listener fd")?;
    let meta = std::fs::metadata(path)?;
    if meta.dev() != dev || meta.ino() != ino {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "relay listener fd is not the socket currently at {}",
                path.display()
            ),
        ));
    }
    crate::perms::restrict(path, 0o600)?;
    set_close_on_exec(raw, true)?;
    listen_with_backlog(raw)?;
    let std_listener: std::os::unix::net::UnixListener = fd.into();
    std_listener.set_nonblocking(true)?;
    UnixListener::from_std(std_listener)
}

/// Which of `names` occur in the file at `path`. The file is read in chunks; each chunk keeps the last
/// `longest - 1` bytes of the one before, so a name split across two chunks is still found. The read stops
/// once every name is found. Each name is searched by its first byte with `libc::memchr` and compared
/// whole at the candidate, so a name the file lacks costs one pass at memory speed.
fn names_in_file(path: &Path, names: &[&[u8]]) -> io::Result<Vec<bool>> {
    use std::io::Read;
    const CHUNK: u64 = 1 << 20;
    let overlap = names.iter().map(|name| name.len()).max().unwrap_or(1) - 1;
    let mut file = std::fs::File::open(path)?;
    let mut found = vec![false; names.len()];
    let mut window: Vec<u8> = Vec::new();
    loop {
        if (&mut file).take(CHUNK).read_to_end(&mut window)? == 0 {
            break;
        }
        for (hit, name) in found.iter_mut().zip(names) {
            if !*hit {
                *hit = contains_bytes(&window, name);
            }
        }
        if found.iter().all(|&hit| hit) {
            break;
        }
        let keep = window.len().min(overlap);
        window.drain(..window.len() - keep);
    }
    Ok(found)
}

/// Whether `needle` occurs in `haystack`.
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    let Some(&first) = needle.first() else {
        return true;
    };
    let mut rest = haystack;
    while rest.len() >= needle.len() {
        // SAFETY: `rest` is a valid slice and memchr reads at most `rest.len()` bytes of it.
        let hit = unsafe { libc::memchr(rest.as_ptr().cast(), i32::from(first), rest.len()) };
        if hit.is_null() {
            return false;
        }
        // SAFETY: a non-null memchr hit points inside `rest`.
        let tail = &rest[hit as usize - rest.as_ptr() as usize..];
        if tail.len() < needle.len() {
            return false;
        }
        if tail.starts_with(needle) {
            return true;
        }
        rest = &tail[1..];
    }
    false
}

/// Where a reload parks the listening socket while its exec runs, for a target that cannot take the open
/// fd: a pre-1162 image binds the socket path itself and refuses a live socket there, so the path must be
/// empty when it starts. The image that takes the fd renames it back before it loads any state
/// (`take_exec_carry`).
pub fn handover_socket_path(path: &Path) -> PathBuf {
    let mut parked = path.as_os_str().to_owned();
    parked.push(".handover");
    PathBuf::from(parked)
}

/// Puts the socket the previous image passed on back at `path`, the name it had before the reload
/// parked it. It runs as the new image takes the fd, before any state loads, so a client that connects
/// during the rest of startup queues on the fd's backlog and finds the socket. A socket already at
/// `path` is left as it is, and never replaced by the parked name: an image built before the parked name
/// (5bdc62f7701) never parks it. A stale socket at `path` is replaced. The parked name is removed only when
/// nothing listens there. Errors when `fd` is not the listening socket bound at `path`.
pub(crate) fn restore_socket_name(fd: RawFd, path: &Path) -> io::Result<()> {
    check_listening_socket(fd, path)?;
    let parked = handover_socket_path(path);
    if socket_is_live(path) {
        if !socket_is_live(&parked) {
            let _ = std::fs::remove_file(&parked);
        }
        return Ok(());
    }
    match std::fs::rename(&parked, path) {
        Ok(()) => Ok(()),
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                && std::fs::symlink_metadata(path)
                    .map(|meta| meta.file_type().is_socket())
                    .unwrap_or(false) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// A bound Unix socket that hands out framed line streams.
pub struct UnixSocketListener {
    listener: UnixListener,
    path: PathBuf,
}

impl UnixSocketListener {
    /// Remove a stale socket file, bind, and make the socket owner-only. A live socket at `path`
    /// is an error: a second daemon must never steal a serving one's socket.
    pub async fn bind(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        if socket_is_live(path) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("refusing to replace live socket {}", path.display()),
            ));
        }
        // A socket parked by a reload whose exec never adopted it is stale unless something still listens there.
        let parked = handover_socket_path(path);
        if !socket_is_live(&parked) {
            let _ = std::fs::remove_file(&parked);
        }
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("remove stale socket {}: {error}", path.display()),
                ));
            }
        }
        let std_listener = std::os::unix::net::UnixListener::bind(path)?;
        listen_with_backlog(std_listener.as_raw_fd())?;
        std_listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(std_listener)?;
        // Another local user must not be able to drive the daemon.
        crate::perms::restrict(path, 0o600)?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
        })
    }

    /// Takes over the listening socket a reload's previous image passed across its exec, as `fd`. The
    /// kernel queue of connections is the same one, so a client that connects during the exec is
    /// accepted here instead of finding no socket. The name is restored by [`restore_socket_name`],
    /// which `take_exec_carry` runs earlier; this call repeats it, so a failure is reported here.
    ///
    /// # Safety
    ///
    /// `fd` must be an open Unix listening socket that no other owner in this process holds: the
    /// listener takes ownership and closes it on drop.
    pub unsafe fn adopt(path: &Path, fd: RawFd) -> io::Result<Self> {
        restore_socket_name(fd, path)?;
        // The path the previous image left is this listener's name: it must still be owner-only.
        crate::perms::restrict(path, 0o600)?;
        // SAFETY: `restore_socket_name` checked that `fd` is the listening socket the previous image left open for
        // this image (`keep_open_for_exec`), and nothing else in this process owns it.
        let std_listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(fd) };
        set_close_on_exec(fd, true)?;
        listen_with_backlog(fd)?;
        std_listener.set_nonblocking(true)?;
        Ok(Self {
            listener: UnixListener::from_std(std_listener)?,
            path: path.to_path_buf(),
        })
    }

    /// Clears close-on-exec on the listening fd and returns it, so the image that the next exec starts can
    /// adopt it with [`UnixSocketListener::adopt`]. `park` moves the socket file aside first
    /// ([`handover_socket_path`]); without it the socket stays bound at its path across the exec.
    pub fn keep_open_for_exec(&self, park: bool) -> io::Result<RawFd> {
        let fd = self.listener.as_raw_fd();
        set_close_on_exec(fd, false)?;
        if park {
            // Temporary rename window: this park stays only for a target that carries neither the marker nor
            // the fd name. Done when no installed or kept rollback build predates the handover marker, then it goes.
            std::fs::rename(&self.path, handover_socket_path(&self.path))?;
        }
        Ok(fd)
    }

    pub async fn accept(&self) -> io::Result<UnixTransport> {
        let (stream, _) = self.listener.accept().await?;
        let pid = peer_pid(stream.as_raw_fd());
        let mut transport = UnixTransport::new(stream);
        transport.set_peer_pid(pid);
        Ok(transport)
    }

    /// Remove the socket file when this listener still owns it, under its path or parked aside.
    pub fn remove_socket(&self) {
        for path in [self.path.clone(), handover_socket_path(&self.path)] {
            if std::fs::symlink_metadata(&path)
                .map(|meta| meta.file_type().is_socket())
                .unwrap_or(false)
            {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// A bound TCP listener (`daemon.listen`) that hands out framed line streams. Its connections are
/// not local, so the server gates every one on the host token.
pub struct TcpSocketListener {
    listener: TcpListener,
}

impl TcpSocketListener {
    /// Bind `addr`, an `ip:port` pair. A name that is not an IP address is an error.
    pub async fn bind(addr: &str) -> io::Result<Self> {
        let addr: std::net::SocketAddr = addr.parse().map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{addr:?} is not an ip:port address: {error}"),
            )
        })?;
        Ok(Self {
            listener: TcpListener::bind(addr).await?,
        })
    }

    pub async fn accept(&self) -> io::Result<TcpTransport> {
        let (stream, _) = self.listener.accept().await?;
        Ok(TcpTransport::new(stream))
    }
}

/// True when something accepts connections at `path` right now.
pub fn socket_is_live(path: &Path) -> bool {
    use std::os::unix::net::UnixStream;
    if std::fs::symlink_metadata(path).is_err() {
        return false;
    }
    UnixStream::connect(path).is_ok()
}

