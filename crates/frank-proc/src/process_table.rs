//! The process table, read from the OS the way `ps` reads it, so a sampler never forks `ps`.

use std::collections::HashMap;

/// The Linux process filesystem.
#[cfg(target_os = "linux")]
pub const PROC: &str = "/proc";

/// One process as `ps` would list it. Every field is read from the OS, never from a child process.
pub struct ProcEntry {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    /// Percent of one core. As read, the lifetime average: the process's CPU time over its own age at its own read (`cpu_secs / (read_secs - started_secs)`), 0 when not readable. [`CpuWindow::measure`] rewrites it to the use since the caller's previous read.
    pub cpu_percent: f32,
    /// Resident set in KiB, as ps's rss column.
    pub rss_kib: u64,
    /// User plus system CPU seconds, as ps's time column.
    pub cpu_secs: f64,
    /// Last path part of the executable, as ps's comm column. Empty when unknown.
    pub comm: String,
    /// False when the OS refused this process's CPU read (macOS: another user's process), or when it is a zombie, whose exit snapshot is not a live reading. Its cpu_secs, cpu_percent and rss_kib are then 0. Linux: true whenever the row is listed.
    pub readable: bool,
    /// Exited and not yet reaped by its parent, ps's `Z` state.
    pub zombie: bool,
    /// When the process started, in seconds on the clock of `read_secs`. 0 when unknown.
    pub started_secs: f64,
    /// The clock read for this row, in seconds (unix time on macOS, /proc/uptime on Linux). Compare only within one host.
    pub read_secs: f64,
}

/// The previous read of the process table, kept by a long-lived caller that wants the CPU used between its reads.
#[derive(Default)]
pub struct CpuWindow {
    /// The earliest row's read time in the previous table; `None` before the first read.
    read_secs: Option<f64>,
    /// Per pid of the previous read: its start time, CPU seconds and read time.
    seen: HashMap<i32, (f64, f64, f64)>,
}

impl CpuWindow {
    /// Rewrite each row's `cpu_percent` to the percent of one core it used since the previous read, and keep this read for the next. False on the first read: there is no window yet, so the figures must not be used.
    pub fn measure(&mut self, table: &mut [ProcEntry]) -> bool {
        let previous = self.read_secs;
        let mut seen = HashMap::with_capacity(table.len());
        let mut earliest: Option<f64> = None;
        for entry in table {
            let (used, span) = match (self.seen.get(&entry.pid), previous) {
                (Some(&(started, cpu, read)), _) if (started - entry.started_secs).abs() < 1e-6 => {
                    ((entry.cpu_secs - cpu).max(0.0), entry.read_secs - read)
                }
                // Born inside the window (a reused pid too): all its CPU was used in it.
                (_, Some(since)) if entry.started_secs >= since => {
                    (entry.cpu_secs, entry.read_secs - since)
                }
                // Older than the window but never seen: measured from the next read.
                _ => (0.0, 0.0),
            };
            entry.cpu_percent = if span > 0.0 {
                (used / span * 100.0) as f32
            } else {
                0.0
            };
            seen.insert(
                entry.pid,
                (entry.started_secs, entry.cpu_secs, entry.read_secs),
            );
            earliest = Some(earliest.map_or(entry.read_secs, |at| at.min(entry.read_secs)));
        }
        self.seen = seen;
        self.read_secs = earliest;
        previous.is_some()
    }
}

/// Every process the OS lets this user read. Empty when the listing fails or the platform has no reader.
pub fn process_table() -> Vec<ProcEntry> {
    #[cfg(target_os = "macos")]
    {
        let timebase = mac::timebase();
        pids()
            .into_iter()
            .filter_map(|pid| mac::row(pid, timebase))
            .collect()
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: sysconf takes no pointers and only reads system configuration.
        let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
        // SAFETY: sysconf takes no pointers and only reads system configuration.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
        pids()
            .into_iter()
            .filter_map(|pid| linux_row(pid, tick, page))
            .collect()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Vec::new()
    }
}

/// Every pid on the machine. Empty when the listing fails or the platform has no reader.
#[cfg(unix)]
pub(crate) fn pids() -> Vec<i32> {
    #[cfg(target_os = "macos")]
    {
        mac::list_pids()
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(dir) = std::fs::read_dir(PROC) else {
            return Vec::new();
        };
        dir.filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
            .collect()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Vec::new()
    }
}

/// `pid`'s parent, for another user's process too. `None` when the pid is gone or unreadable.
pub fn parent_pid(pid: i32) -> Option<i32> {
    #[cfg(target_os = "macos")]
    {
        mac::parent_pid(pid)
    }
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read(format!("{PROC}/{pid}/stat")).ok()?;
        let stat = String::from_utf8_lossy(&stat);
        // The command name may hold spaces, so read after its closing parenthesis: state, then ppid.
        stat[stat.rfind(')')? + 1..].split_whitespace().nth(1)?.parse().ok()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// The path of the program `pid` runs. macOS gives it for another user's process too; Linux does not.
pub fn exe_path(pid: i32) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        mac::exe_path(pid)
    }
    #[cfg(target_os = "linux")]
    {
        let path = std::fs::read_link(format!("{PROC}/{pid}/exe")).ok()?;
        Some(path.to_string_lossy().into_owned())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// `pid`'s working directory. `None` when the pid is gone or is one we may not read.
pub fn cwd(pid: i32) -> Option<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    {
        mac::cwd(pid)
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("{PROC}/{pid}/cwd")).ok()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// Last path part of `path`, empty when there is none.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn basename(path: &str) -> String {
    use std::path::Path;
    Path::new(path)
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

/// Basename of `pid`'s argv[0], the first word of ps's args column, read from the OS on each call.
/// `None` when unknown: a kernel thread, a zombie, a process we may not read, or a pid that has gone.
/// It costs far more than a whole [`ProcEntry`] on macOS, so [`process_table`] does not read it: ask
/// only where the row's `comm` does not settle the question.
pub fn arg0(pid: i32) -> Option<String> {
    let path = argv0_path(pid)?;
    Some(basename(&path)).filter(|name| !name.is_empty())
}

/// `pid`'s argv[0] as it was started, a full path when the starter gave one. `None` as for [`arg0`].
pub fn argv0_path(pid: i32) -> Option<String> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        #[cfg(target_os = "macos")]
        let argv0 = mac::argv0(pid)?;
        #[cfg(target_os = "linux")]
        let argv0 = {
            let mut cmdline = std::fs::read(format!("{PROC}/{pid}/cmdline")).ok()?;
            if let Some(end) = cmdline.iter().position(|&b| b == 0) {
                cmdline.truncate(end);
            }
            cmdline
        };
        Some(String::from_utf8_lossy(&argv0).into_owned())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "linux")]
fn linux_row(pid: i32, tick: u64, page: u64) -> Option<ProcEntry> {
    let stat =
        String::from_utf8_lossy(&std::fs::read(format!("{PROC}/{pid}/stat")).ok()?).into_owned();
    // The command name may hold spaces, so count fields after its closing parenthesis.
    let after = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = after.split_whitespace().collect();
    let field = |i: usize| fields.get(i).copied();
    // Field numbers from proc(5) are index + 3 here, since the state is field 3.
    let ppid: i32 = field(1)?.parse().ok()?;
    let pgid: i32 = field(2)?.parse().ok()?;
    let utime: u64 = field(11)?.parse().ok()?;
    let stime: u64 = field(12)?.parse().ok()?;
    let start_ticks: u64 = field(19)?.parse().ok()?;
    let rss_pages: u64 = field(21)?.parse().ok()?;
    let read_secs = std::fs::read_to_string(format!("{PROC}/uptime"))
        .ok()?
        .split_whitespace()
        .next()?
        .parse::<f64>()
        .ok()?;

    let cpu_secs = (utime + stime) as f64 / tick as f64;
    let started_secs = start_ticks as f64 / tick as f64;
    let cpu_percent = if read_secs > started_secs {
        (cpu_secs / (read_secs - started_secs) * 100.0) as f32
    } else {
        0.0
    };
    let comm = std::fs::read(format!("{PROC}/{pid}/comm"))
        .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
        .unwrap_or_default();

    Some(ProcEntry {
        pid,
        ppid,
        pgid,
        cpu_percent,
        rss_kib: rss_pages * page / 1024,
        cpu_secs,
        comm,
        readable: true,
        zombie: field(0) == Some("Z"),
        started_secs,
        read_secs,
    })
}

#[cfg(target_os = "macos")]
mod mac {
    use super::{ProcEntry, basename};
    use std::ffi::c_void;
    use std::mem::{MaybeUninit, size_of};

    /// Kernel mach ticks to nanoseconds, as numer and denom.
    #[allow(
        deprecated,
        reason = "libc deprecates mach_timebase_info in favour of mach2, which frank-proc does not depend on"
    )]
    pub fn timebase() -> (u32, u32) {
        let mut tb = libc::mach_timebase_info { numer: 0, denom: 0 };
        // SAFETY: mach_timebase_info writes the two fields of the struct it is given.
        unsafe { libc::mach_timebase_info(&mut tb) };
        (tb.numer, tb.denom)
    }

    pub fn list_pids() -> Vec<i32> {
        // SAFETY: a null buffer with size 0 asks only for the number of pids.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if count <= 0 {
            return Vec::new();
        }
        // Slack for pids started between the two calls.
        let mut pids = vec![0i32; count as usize + 64];
        let bytes = (pids.len() * size_of::<i32>()) as libc::c_int;
        // SAFETY: the buffer is `bytes` bytes of i32, which is what the call may write.
        let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        if got <= 0 {
            return Vec::new();
        }
        pids.truncate(got as usize);
        pids
    }

    /// One pid's row. `None` only when the pid is gone; a call that fails leaves its field zero or empty.
    pub fn row(pid: i32, (numer, denom): (u32, u32)) -> Option<ProcEntry> {
        let mut bsd = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: proc_pidinfo writes at most `size` bytes into `bsd`.
        // The flag 1 asks for a zombie too: with 0 the call fails ESRCH for a child awaiting reaping,
        // so the row vanished and its parent (the daemon's exec hand-off, an earlier issue) was unreadable.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                1,
                bsd.as_mut_ptr().cast(),
                size,
            )
        };
        // EPERM is a process of another user: its row stays, with zero identity fields.
        if written != size && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return None;
        }
        // SAFETY: the call wrote the whole struct when `written` is `size`.
        let bsd = (written == size).then(|| unsafe { bsd.assume_init() });
        let (ppid, pgid, started_secs) = bsd.as_ref().map_or((0, 0, 0.0), |b| {
            let started = b.pbi_start_tvsec as f64 + b.pbi_start_tvusec as f64 / 1e6;
            (b.pbi_ppid as i32, b.pbi_pgid as i32, started)
        });

        let mut ru = MaybeUninit::<libc::rusage_info_v2>::zeroed();
        // SAFETY: RUSAGE_INFO_V2 writes a rusage_info_v2 into the buffer, which is that struct.
        let rusage_ok =
            unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, ru.as_mut_ptr().cast()) }
                == 0;
        // Read after the CPU read, so this row's age belongs to the same sample.
        let read_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        // A zombie answers rusage with its exit snapshot, which would count as its live rss (an earlier issue).
        let zombie = bsd.as_ref().is_some_and(|b| b.pbi_status == libc::SZOMB);
        let readable = rusage_ok && bsd.is_some() && !zombie;
        let (cpu_secs, rss_kib) = if readable {
            // SAFETY: the call returned 0, so it wrote the struct.
            let ru = unsafe { ru.assume_init() };
            let ticks = ru.ri_user_time as f64 + ru.ri_system_time as f64;
            (
                ticks * f64::from(numer) / f64::from(denom) / 1e9,
                ru.ri_resident_size / 1024,
            )
        } else {
            (0.0, 0)
        };
        let cpu_percent = if readable && read_secs > started_secs {
            (cpu_secs / (read_secs - started_secs) * 100.0) as f32
        } else {
            0.0
        };

        let comm = exe_path(pid).map_or_else(String::new, |path| basename(&path));

        Some(ProcEntry {
            pid,
            ppid,
            pgid,
            cpu_percent,
            rss_kib,
            cpu_secs,
            comm,
            readable,
            zombie,
            started_secs,
            read_secs,
        })
    }

    pub fn exe_path(pid: i32) -> Option<String> {
        let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: proc_pidpath writes at most `path.len()` bytes into `path`.
        let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
        (len > 0).then(|| String::from_utf8_lossy(&path[..len as usize]).into_owned())
    }

    pub fn parent_pid(pid: i32) -> Option<i32> {
        // PROC_PIDT_SHORTBSDINFO, not in the libc crate, answers for another user's process too,
        // which PROC_PIDTBSDINFO does not. Its `struct proc_bsdshortinfo` is 64 bytes: pid, ppid, ...
        const PROC_PIDT_SHORTBSDINFO: libc::c_int = 13;
        let mut info = [0u32; 16];
        let size = size_of::<[u32; 16]>() as libc::c_int;
        // SAFETY: proc_pidinfo writes at most `size` bytes into `info`.
        let written = unsafe {
            libc::proc_pidinfo(pid, PROC_PIDT_SHORTBSDINFO, 0, info.as_mut_ptr().cast(), size)
        };
        (written == size).then_some(info[1] as i32)
    }

    pub fn cwd(pid: i32) -> Option<std::path::PathBuf> {
        use std::os::unix::ffi::OsStringExt;
        // `struct proc_vnodepathinfo` holds the cwd and the root, each a 152-byte vnode_info and a
        // MAXPATHLEN path.
        const VNODE_INFO_BYTES: usize = 152;
        const MAXPATHLEN: usize = 1024;
        let mut info = [0u8; 2 * (VNODE_INFO_BYTES + MAXPATHLEN)];
        let size = info.len() as libc::c_int;
        // SAFETY: proc_pidinfo writes at most `size` bytes into `info`.
        let written = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, info.as_mut_ptr().cast(), size)
        };
        if written != size {
            return None;
        }
        let path = &info[VNODE_INFO_BYTES..VNODE_INFO_BYTES + MAXPATHLEN];
        let path = &path[..path.iter().position(|&b| b == 0)?];
        (!path.is_empty()).then(|| std::ffi::OsString::from_vec(path.to_vec()).into())
    }

    /// argv[0] from KERN_PROCARGS2: an i32 argc, the exec path, NUL padding, then the NUL-terminated argv strings.
    pub fn argv0(pid: i32) -> Option<Vec<u8>> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut len: libc::size_t = 0;
        // SAFETY: a null buffer asks sysctl only for the size it needs.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            return None;
        }
        let mut buf = vec![0u8; len];
        // SAFETY: `buf` holds `len` bytes, the size sysctl reported.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast::<c_void>(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            return None;
        }
        buf.truncate(len);
        let rest = buf.get(4..)?;
        let path_end = rest.iter().position(|&b| b == 0)?;
        let argv_start = path_end + rest[path_end..].iter().position(|&b| b != 0)?;
        let argv = &rest[argv_start..];
        let end = argv.iter().position(|&b| b == 0).unwrap_or(argv.len());
        Some(argv[..end].to_vec())
    }
}
