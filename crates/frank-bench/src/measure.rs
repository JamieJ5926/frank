//! The process's own OS numbers: resident memory (frank-proc's `phys_footprint`, which is the
//! resident set on Linux and the physical footprint on macOS), the thread count (`/proc/self/status`
//! on Linux, the Mach thread list on macOS) and CPU time (`getrusage`).

use anyhow::{Context, Result};

#[derive(Debug, Clone, Copy)]
pub struct Os {
    pub threads: u64,
    pub rss_bytes: u64,
}

/// The process's CPU time since it started, in microseconds.
#[derive(Debug, Clone, Copy)]
pub struct Cpu {
    pub user_us: u64,
    pub sys_us: u64,
}

impl Cpu {
    pub fn total_us(self) -> u64 {
        self.user_us + self.sys_us
    }
}

pub fn sample() -> Result<Os> {
    let rss_bytes = frank_proc::process_groups::phys_footprint(std::process::id())
        .context("read this process's memory footprint")?;
    Ok(Os {
        threads: threads()?,
        rss_bytes,
    })
}

pub fn threads() -> Result<u64> {
    imp::threads()
}

pub fn cpu() -> Result<Cpu> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage writes one `rusage` into the pointer it is given; a non-zero return is
    // checked below and the struct is read only after a zero return.
    let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if status != 0 {
        return Err(std::io::Error::last_os_error()).context("getrusage(RUSAGE_SELF)");
    }
    // SAFETY: a zero return means the call wrote the whole struct.
    let usage = unsafe { usage.assume_init() };
    Ok(Cpu {
        user_us: timeval_us(usage.ru_utime),
        sys_us: timeval_us(usage.ru_stime),
    })
}

fn timeval_us(time: libc::timeval) -> u64 {
    (time.tv_sec as u64) * 1_000_000 + time.tv_usec as u64
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;

    pub fn threads() -> Result<u64> {
        let status = std::fs::read_to_string("/proc/self/status").context("read /proc/self/status")?;
        let line = status
            .lines()
            .find_map(|line| line.strip_prefix("Threads:"))
            .context("Threads: in /proc/self/status")?;
        Ok(line.trim().parse()?)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use anyhow::bail;

    // libc at the locked version declares neither this call nor the task port without a
    // deprecation warning, so both are declared here: the task port is the system's own global.
    unsafe extern "C" {
        static mach_task_self_: libc::mach_port_t;
        fn mach_port_deallocate(task: libc::mach_port_t, name: libc::mach_port_t) -> libc::kern_return_t;
    }

    fn task() -> libc::mach_port_t {
        // SAFETY: the system's task port is a process-wide constant set before main runs.
        unsafe { mach_task_self_ }
    }

    /// The number of Mach threads in this task. `task_threads` hands back one send right per
    /// thread and an array it allocated; both are released before the count is returned.
    pub fn threads() -> Result<u64> {
        let mut list: libc::thread_act_array_t = std::ptr::null_mut();
        let mut count: libc::mach_msg_type_number_t = 0;
        // SAFETY: the task is this process's own task port; task_threads writes the array pointer
        // and count it is given.
        let kr = unsafe { libc::task_threads(task(), &mut list, &mut count) };
        if kr != libc::KERN_SUCCESS {
            bail!("task_threads returned {kr}");
        }
        for index in 0..count as usize {
            // SAFETY: task_threads returned `count` thread ports in `list`, and each is released once.
            unsafe { mach_port_deallocate(task(), *list.add(index)) };
        }
        let size = count as usize * std::mem::size_of::<libc::thread_act_t>();
        // SAFETY: `list` is the array task_threads allocated, of `size` bytes, freed once.
        unsafe { libc::vm_deallocate(task(), list as libc::vm_address_t, size as libc::vm_size_t) };
        Ok(u64::from(count))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::*;
    use anyhow::bail;

    pub fn threads() -> Result<u64> {
        bail!("the runner reads the thread count on Linux and macOS only")
    }
}
