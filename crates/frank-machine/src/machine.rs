//! The host sampler behind the panel's machine section and the daemon's Devices tab: CPU, memory,
//! disk rates, the GPU query and, for the host view, swap, cache, network rates, the root mount,
//! load and the process figures. It returns plain values and knows nothing of the panel's wire
//! format or its thread.
//! Donor: old Frank's `device_stats.rs` for the nvidia-smi query.

pub mod remote;

use std::collections::HashMap;
use std::io::{self, ErrorKind, Read};
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::str::FromStr;
use std::thread;
use std::time::{Duration, Instant};

use frank_panel_wire::{GpuInfo, HostInfo, MachineInfo, ProcessInfo};

/// How many of the busiest processes the host wire carries.
pub const TOP_PROCESS_COUNT: usize = 3;
pub const GPU_QUERY: &str = "--query-gpu=name,memory.total,memory.used,utilization.gpu,temperature.gpu,power.draw,power.limit,pcie.link.gen.current,pcie.link.width.current";
const GPU_FORMAT: &str = "--format=csv,noheader,nounits";
const GPU_WAIT: Duration = Duration::from_secs(3);
const GPU_POLL: Duration = Duration::from_millis(20);
const KILL_GRACE: Duration = Duration::from_millis(300);
const MIB: u64 = 1024 * 1024;

/// The last cumulative network counters and when they were read, so a rate is a delta.
pub type NetBaseline = Option<(Instant, u64, u64)>;

/// Samples the host. `new` reads the baselines that the CPU percentage and the disk rates are
/// measured from, so the first `sample_both` already carries real values.
pub struct Sampler {
    nvidia_smi: String,
    /// Set after the first PATH miss. A missing `nvidia-smi` is not stat'd or spawned again.
    nvidia_missing: bool,
    /// The device poll sets this when a subscriber asked for the process list. Otherwise the
    /// poll does not walk the table.
    walk_processes: bool,
    host: host::Host,
    net: NetBaseline,
    net_totals: host::NetTotals,
    /// How often the process table is walked: a walk is reused until this much time has passed.
    process_every: Duration,
    /// When `procs` was last read, None before the first read. A failed read is not stamped and is
    /// retried on the next poll.
    processes_at: Option<Instant>,
    procs: Option<Procs>,
    /// Each readable process's CPU reading from the last walk, keyed by pid, so the next walk can
    /// measure its share over the poll window.
    cpu_samples: HashMap<i32, CpuSample>,
    /// The names of the last walk's processes, keyed by pid, so argv[0] is read once per process.
    names: HashMap<i32, ProcessName>,
}

impl Sampler {
    /// Reads the CPU baseline now, so the first `sample_both` has a real percentage.
    pub fn new(nvidia_smi: String, process_every: Duration) -> Sampler {
        Sampler {
            nvidia_smi,
            nvidia_missing: false,
            walk_processes: false,
            host: host::Host::new(),
            net: None,
            net_totals: host::NetTotals::new(),
            process_every,
            processes_at: None,
            procs: None,
            cpu_samples: HashMap::new(),
            names: HashMap::new(),
        }
    }

    /// The Machine tab's figures and the Devices tab's view of this machine from one reading, so
    /// the CPU baseline, the disk counters and the GPU query are each consumed once. The first
    /// call has no rates, and neither has a call after a counter read fails.
    /// The device poll sets this before each sample. False skips the process-table walk.
    pub fn set_process_walk(&mut self, walk: bool) {
        self.walk_processes = walk;
    }

    pub fn sample_both(&mut self) -> (MachineInfo, HostInfo) {
        let (mut machine, cpu_per_core) = self.host.sample();
        machine.gpus = gpus(self);
        let swap = host::swap(&self.host);
        let (net_rx_bytes_per_sec, net_tx_bytes_per_sec) =
            net_rates(&mut self.net, self.net_totals.read());
        let [load_one, load_five, load_fifteen] = load_averages();
        let disk = disk_root();
        let now = Instant::now();
        if self.walk_processes {
            self.refresh_procs(now, frank_proc::process_table::process_table);
        } else {
            // A chat that keeps the feed open must not keep publishing the list a panel
            // walked before it disconnected.
            self.procs = None;
            self.processes_at = None;
            self.cpu_samples.clear();
            self.names.clear();
        }
        let (top_processes, processes, local_models) = match &self.procs {
            Some(procs) => (
                procs.busiest.clone(),
                Some(procs.count),
                Some(procs.local_models),
            ),
            None => (Vec::new(), None, None),
        };
        let host = HostInfo {
            cpu_percent: machine.cpu_percent,
            cpu_pressure: host::cpu_pressure(&self.host),
            cpu_per_core,
            cores: machine.cpu_threads,
            load_one,
            load_five,
            load_fifteen,
            ram_used_bytes: machine.ram_used_bytes,
            ram_total_bytes: machine.ram_total_bytes,
            swap_used_bytes: swap.map(|(used, _)| used),
            swap_total_bytes: swap.map(|(_, total)| total),
            cache_bytes: host::cache(&self.host),
            disk_mount: disk.map(|_| "/".to_owned()),
            disk_used_bytes: disk.map(|(used, _, _)| used),
            disk_total_bytes: disk.map(|(_, total, _)| total),
            disk_free_bytes: disk.map(|(_, _, free)| free),
            net_rx_bytes_per_sec,
            net_tx_bytes_per_sec,
            net_rx_history: Vec::new(),
            cpu_history: Vec::new(),
            gpus: machine.gpus.clone(),
            top: top_processes.first().cloned(),
            top_processes,
            processes,
            local_models,
            agents: None,
            gate_slots_used: None,
            gate_slots_total: None,
        };
        (machine, host)
    }

    /// Walks the process table when the last walk is older than `process_every`. A walk that finds
    /// nothing keeps the last good list and is not stamped, so the next poll retries it.
    fn refresh_procs(
        &mut self,
        now: Instant,
        walk: impl FnOnce() -> Vec<frank_proc::process_table::ProcEntry>,
    ) {
        if self
            .processes_at
            .is_some_and(|at| now.duration_since(at) < self.process_every)
        {
            return;
        }
        let entries = walk();
        if entries.is_empty() {
            return;
        }
        self.procs = Some(summarise(&entries, &mut self.cpu_samples, &mut self.names));
        self.processes_at = Some(now);
    }
}

/// The 1, 5 and 15 minute load averages. Each is absent when the probe returns fewer values.
fn load_averages() -> [Option<f64>; 3] {
    let mut loads = [0f64; 3];
    let n = unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) };
    [0, 1, 2].map(|i| (n > i as i32).then(|| loads[i]))
}

/// Used, total and free bytes of the root mount, read the way `df` reads them: used is the
/// blocks in use, and free is what an unprivileged writer can still take.
fn disk_root() -> Option<(u64, u64, u64)> {
    let mut stat = unsafe { std::mem::zeroed::<libc::statvfs>() };
    let c = std::ffi::CString::new("/").ok()?;
    if unsafe { libc::statvfs(c.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let frsize = stat.f_frsize as u64;
    let blocks = stat.f_blocks as u64;
    Some((
        blocks
            .saturating_sub(stat.f_bfree as u64)
            .saturating_mul(frsize),
        blocks.saturating_mul(frsize),
        (stat.f_bavail as u64).saturating_mul(frsize),
    ))
}

/// Turns one cumulative pair of network counters into per-second rates. The first read, a read
/// that failed, a zero interval and a counter that went backwards each give no rate.
pub fn net_rates(
    baseline: &mut NetBaseline,
    counters: Option<(u64, u64)>,
) -> (Option<f64>, Option<f64>) {
    let Some((rx, tx)) = counters else {
        *baseline = None;
        return (None, None);
    };
    let now = Instant::now();
    let Some((then, old_rx, old_tx)) = baseline.replace((now, rx, tx)) else {
        return (None, None);
    };
    let secs = now.duration_since(then).as_secs_f64();
    if secs <= 0.0 || rx < old_rx || tx < old_tx {
        return (None, None);
    }
    (
        Some((rx - old_rx) as f64 / secs),
        Some((tx - old_tx) as f64 / secs),
    )
}

/// The process figures: the count of every process, the busiest readable ones and the local model
/// servers.
struct Procs {
    count: u32,
    busiest: Vec<ProcessInfo>,
    local_models: u32,
}

/// One readable process's CPU seconds and the times they were read, from the last walk.
struct CpuSample {
    started_secs: f64,
    cpu_secs: f64,
    read_secs: f64,
}

/// One process's name as the panel shows it, and what says it is still the same program.
struct ProcessName {
    started_secs: f64,
    comm: String,
    /// argv[0]'s basename, or `comm` when argv[0] is unknown.
    name: String,
}

/// Summarises one walk of the process table. A readable process's CPU is its share of the poll
/// window since `samples` last saw it, or its lifetime average when no earlier walk saw it. `samples`
/// is replaced with this walk's readings. `names` is replaced with this walk's names; a process keeps
/// its name while its pid, start time and `comm` stay the same. An empty walk gives count 0 and no top.
fn summarise(
    entries: &[frank_proc::process_table::ProcEntry],
    samples: &mut HashMap<i32, CpuSample>,
    names: &mut HashMap<i32, ProcessName>,
) -> Procs {
    let mut procs = Procs {
        count: 0,
        busiest: Vec::new(),
        local_models: 0,
    };
    let mut next = HashMap::new();
    let mut next_names: HashMap<i32, ProcessName> = HashMap::with_capacity(entries.len());
    let mut ranked: Vec<(f64, ProcessInfo)> = Vec::new();
    for entry in entries {
        procs.count += 1;
        let known = names.remove(&entry.pid).filter(|known| {
            // With no start time (macOS: another user's process) a reused pid looks the same, so
            // it is asked again; the OS refuses that read quickly.
            entry.started_secs > 0.0
                && (known.started_secs - entry.started_secs).abs() < 1e-6
                && known.comm == entry.comm
        });
        let process = known.unwrap_or_else(|| ProcessName {
            started_secs: entry.started_secs,
            comm: entry.comm.clone(),
            name: frank_proc::process_table::arg0(entry.pid).unwrap_or_else(|| entry.comm.clone()),
        });
        let name = &next_names.entry(entry.pid).or_insert(process).name;
        if matches!(name.as_str(), "llama-server" | "ollama") {
            procs.local_models += 1;
        }
        if !entry.readable {
            continue;
        }
        let lifetime = if entry.read_secs <= entry.started_secs {
            0.0
        } else {
            entry.cpu_secs / (entry.read_secs - entry.started_secs) * 100.0
        };
        let window = samples
            .get(&entry.pid)
            .filter(|prev| {
                (prev.started_secs - entry.started_secs).abs() < 1e-6
                    && entry.read_secs > prev.read_secs
                    && entry.cpu_secs >= prev.cpu_secs
            })
            .map(|prev| {
                (entry.cpu_secs - prev.cpu_secs) / (entry.read_secs - prev.read_secs) * 100.0
            });
        let (figure, cpu_lifetime) = match window {
            Some(share) => (share, false),
            None => (lifetime, true),
        };
        next.insert(
            entry.pid,
            CpuSample {
                started_secs: entry.started_secs,
                cpu_secs: entry.cpu_secs,
                read_secs: entry.read_secs,
            },
        );
        ranked.push((
            figure,
            ProcessInfo {
                pid: entry.pid as u32,
                name: name.clone(),
                cpu_percent: Some(figure),
                mem_bytes: Some(entry.rss_kib.saturating_mul(1024)),
                cpu_lifetime,
            },
        ));
    }
    // The sort is stable, so a tie keeps the walk's order.
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    procs.busiest = ranked
        .into_iter()
        .take(TOP_PROCESS_COUNT)
        .map(|(_, info)| info)
        .collect();
    *samples = next;
    *names = next_names;
    procs
}

/// The GPUs nvidia-smi reports, one per non-empty line. A missing binary, a non-zero exit, a run
/// past the wait cap or no output gives none. A line with no name is skipped.
fn gpus(sampler: &mut Sampler) -> Vec<GpuInfo> {
    if sampler.nvidia_missing {
        return Vec::new();
    }
    // A missing binary used to be spawned, fail, and be spawned again on every poll.
    if !program_on_path(&sampler.nvidia_smi) {
        sampler.nvidia_missing = true;
        return Vec::new();
    }
    let Some(text) = run_nvidia_smi(&sampler.nvidia_smi) else {
        return Vec::new();
    };
    text.lines().filter_map(parse_gpu_line).collect()
}

/// True when `program` is executable: the path itself when it has a `/`, else an executable in a
/// `PATH` directory. Checked by a stat, so no child process starts for a missing program.
fn program_on_path(program: &str) -> bool {
    if program.contains('/') {
        return is_executable(Path::new(program));
    }
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| is_executable(&dir.join(program)))
    })
}

/// True when `path` is a file a process can run: a regular file with an execute bit set.
#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

fn run_nvidia_smi(program: &str) -> Option<String> {
    let mut child = Command::new(program)
        .args([GPU_QUERY, GPU_FORMAT])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    let mut stdout = child.stdout.take()?;
    if set_nonblocking(&stdout).is_err() {
        reap(&mut child);
        return None;
    }
    let mut out = Vec::new();
    loop {
        let status = child.try_wait().ok()?;
        if let Some(status) = status {
            // The child has exited, so its output is complete. Its last lines may still sit in the
            // pipe past the query cap, so they get a fresh bound of their own.
            let drained = drain(&mut stdout, &mut out, Instant::now() + KILL_GRACE);
            if !status.success() || !matches!(drained, Ok(true)) {
                return None;
            }
            return String::from_utf8(out).ok();
        }
        if drain(&mut stdout, &mut out, started + GPU_WAIT).is_err() {
            reap(&mut child);
            return None;
        }
        if started.elapsed() >= GPU_WAIT {
            reap(&mut child);
            return None;
        }
        thread::sleep(GPU_POLL);
    }
}

/// Reads what the pipe holds now, returning `true` once it is empty or closed and `false` when
/// `until` cut the read short.
fn drain(pipe: &mut ChildStdout, out: &mut Vec<u8>, until: Instant) -> io::Result<bool> {
    let mut buf = [0u8; 4096];
    while Instant::now() < until {
        match pipe.read(&mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(true),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

/// Puts the pipe in non-blocking mode, so a read returns at once instead of waiting on a child
/// that keeps the pipe open.
fn set_nonblocking(pipe: &ChildStdout) -> io::Result<()> {
    let fd = pipe.as_raw_fd();
    // SAFETY: fcntl reads and sets the status flags of the pipe's open descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Kills a query that ran past its cap and waits a short grace for it to exit.
fn reap(child: &mut Child) {
    let _ = child.kill();
    let started = Instant::now();
    while started.elapsed() < KILL_GRACE {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        thread::sleep(GPU_POLL);
    }
}

/// Parses one CSV line of the frozen query. A field that is empty or bracketed, as nvidia-smi
/// prints `[N/A]`, is absent, and so is a field the line does not have.
pub fn parse_gpu_line(line: &str) -> Option<GpuInfo> {
    let fields: Vec<&str> = line.split(',').map(str::trim).collect();
    let field = |index: usize| {
        fields
            .get(index)
            .copied()
            .filter(|text| !text.is_empty() && !text.starts_with('['))
    };
    Some(GpuInfo {
        name: field(0)?.to_owned(),
        mem_total_bytes: number::<u64>(field(1)).map(|mib| mib * MIB),
        mem_used_bytes: number::<u64>(field(2)).map(|mib| mib * MIB),
        util_percent: number(field(3)),
        temp_c: number(field(4)),
        power_w: number(field(5)),
        power_limit_w: number(field(6)),
        pcie_gen: number(field(7)),
        pcie_width: number(field(8)),
    })
}

fn number<T: FromStr>(text: Option<&str>) -> Option<T> {
    text?.parse().ok()
}

/// macOS. Disk rates are absent here: the platform exposes no per-device read and write byte
/// counters without IOKit, so `disks` stays empty. Network counters come from the routing socket's
/// interface list, read through `NetTotals`. Process figures come from `frank_proc`, so
/// nvidia-smi, run only where its binary exists, is the one child process the sampler starts.
#[cfg(target_os = "macos")]
mod host {
    use std::collections::HashMap;
    use std::ffi::{CStr, CString, c_void};
    use std::mem;
    use std::ptr;
    use std::slice;

    use frank_panel_wire::MachineInfo;

    /// Busy and total CPU ticks since boot, summed over every core.
    #[derive(Clone, Copy)]
    struct Ticks {
        busy: u64,
        total: u64,
    }

    pub struct Host {
        port: libc::mach_port_t,
        cpu: Option<Ticks>,
        cores: Vec<Ticks>,
    }

    impl Host {
        pub fn new() -> Host {
            let mut host = Host {
                port: host_port(),
                cpu: None,
                cores: Vec::new(),
            };
            host.sample();
            host
        }

        /// The machine figures, and each logical CPU's percentage when a rate exists.
        pub fn sample(&mut self) -> (MachineInfo, Vec<f64>) {
            let (cpu_percent, cpu_per_core) = cpu_usage(self);
            let memory = memory(self);
            let machine = MachineInfo {
                cpu_percent,
                cpu_cores: cores(),
                cpu_threads: threads(),
                ram_used_bytes: memory.map(|(used, _)| used),
                ram_total_bytes: memory.map(|(_, total)| total),
                disks: Vec::new(),
                gpus: Vec::new(),
            };
            (machine, cpu_per_core)
        }
    }

    /// The whole-machine CPU percentage and each logical CPU's, since the last call. Absent on the
    /// first call, and when the ticks did not move. The per-CPU list is empty unless every CPU has a rate.
    pub fn cpu_usage(host: &mut Host) -> (Option<f64>, Vec<f64>) {
        let total = cpu_ticks(host.port);
        let cores = core_ticks(host.port);
        let before = mem::replace(&mut host.cpu, total);
        let before_cores = mem::replace(&mut host.cores, cores);
        let cpu_percent = before
            .zip(total)
            .and_then(|(before, now)| share(before, now));
        let cpu_per_core = if before_cores.len() == host.cores.len() {
            before_cores
                .iter()
                .zip(&host.cores)
                .map(|(before, now)| share(*before, *now))
                .collect::<Option<Vec<f64>>>()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        (cpu_percent, cpu_per_core)
    }

    /// The busy share of the time between two tick readings. A reading that went backwards, or no
    /// time at all, gives no percentage.
    fn share(before: Ticks, now: Ticks) -> Option<f64> {
        let total = now.total.checked_sub(before.total)?;
        let busy = now.busy.checked_sub(before.busy)?;
        (total > 0).then(|| busy as f64 * 100.0 / total as f64)
    }

    /// macOS has no pressure stall information.
    pub fn cpu_pressure(_host: &Host) -> Option<f64> {
        None
    }

    pub fn cores() -> Option<u32> {
        sysctl("hw.physicalcpu").and_then(|n| u32::try_from(n).ok())
    }

    pub fn threads() -> Option<u32> {
        sysctl("hw.logicalcpu").and_then(|n| u32::try_from(n).ok())
    }

    /// The host port. libc deprecates `mach_host_self` in favour of the `mach2` crate, but
    /// macOS offers no other accessor for the port, and one lookup does not earn a second mach
    /// dependency.
    #[allow(deprecated)]
    fn host_port() -> libc::mach_port_t {
        // SAFETY: mach_host_self has no preconditions and returns this task's host port.
        unsafe { libc::mach_host_self() }
    }

    fn cpu_ticks(port: libc::mach_port_t) -> Option<Ticks> {
        // SAFETY: a zeroed host_cpu_load_info is a valid out-buffer for HOST_CPU_LOAD_INFO, and
        // the count is the flavor's size in integers.
        let mut info: libc::host_cpu_load_info = unsafe { mem::zeroed() };
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        let status = unsafe {
            libc::host_statistics(
                port,
                libc::HOST_CPU_LOAD_INFO,
                &mut info as *mut _ as libc::host_info_t,
                &mut count,
            )
        };
        if status != libc::KERN_SUCCESS {
            return None;
        }
        // The tick order is user, system, idle, nice.
        let [user, system, idle, nice] = info.cpu_ticks.map(u64::from);
        let busy = user + system + nice;
        Some(Ticks {
            busy,
            total: busy + idle,
        })
    }

    /// Busy and total CPU ticks of each logical CPU, from `host_processor_info`. Empty when the call
    /// fails, so the machine has no per-CPU figures.
    fn core_ticks(port: libc::mach_port_t) -> Vec<Ticks> {
        let mut count: libc::natural_t = 0;
        let mut info: libc::processor_info_array_t = ptr::null_mut();
        let mut info_count: libc::mach_msg_type_number_t = 0;
        // SAFETY: the out-pointers are valid for the writes the call makes. On success the kernel
        // allocates `info`, which holds `info_count` integers, and it is released below.
        let status = unsafe {
            libc::host_processor_info(
                port,
                libc::PROCESSOR_CPU_LOAD_INFO,
                &mut count,
                &mut info,
                &mut info_count,
            )
        };
        if status != libc::KERN_SUCCESS || info.is_null() {
            return Vec::new();
        }
        // SAFETY: info points at info_count integers the call just allocated, and the slice is used
        // before the array is released.
        let values = unsafe { slice::from_raw_parts(info, info_count as usize) };
        let (per_core, _) = values.as_chunks::<{ libc::CPU_STATE_MAX as usize }>();
        let cores = per_core
            .iter()
            .map(|ticks| {
                // The tick order is user, system, idle, nice, as in `cpu_ticks`.
                let [user, system, idle, nice] = [0, 1, 2, 3].map(|i| u64::from(ticks[i] as u32));
                let busy = user + system + nice;
                Ticks {
                    busy,
                    total: busy + idle,
                }
            })
            .collect();
        // SAFETY: the array was mapped into this task by the call above, and the size released is the
        // one the call reported.
        unsafe {
            libc::vm_deallocate(
                task_port(),
                info as libc::vm_address_t,
                info_count as usize * mem::size_of::<libc::integer_t>(),
            )
        };
        cores
    }

    /// This task's port, which `vm_deallocate` takes. libc deprecates `mach_task_self` in favour of
    /// the `mach2` crate, the same case as `host_port`.
    #[allow(deprecated)]
    fn task_port() -> libc::mach_port_t {
        // SAFETY: mach_task_self has no preconditions and returns this task's port.
        unsafe { libc::mach_task_self() }
    }

    fn vm_stats(host: &Host) -> Option<libc::vm_statistics64> {
        // SAFETY: a zeroed vm_statistics64 is a valid out-buffer for HOST_VM_INFO64.
        let mut stats: libc::vm_statistics64 = unsafe { mem::zeroed() };
        let mut count = libc::HOST_VM_INFO64_COUNT;
        let status = unsafe {
            libc::host_statistics64(
                host.port,
                libc::HOST_VM_INFO64,
                &mut stats as *mut _ as libc::host_info64_t,
                &mut count,
            )
        };
        (status == libc::KERN_SUCCESS).then_some(stats)
    }

    fn page_size() -> Option<u64> {
        // SAFETY: sysconf has no preconditions.
        u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()
    }

    /// Used and total physical memory in bytes. Used is total minus the free and inactive pages.
    pub fn memory(host: &Host) -> Option<(u64, u64)> {
        let total = sysctl("hw.memsize")?;
        let stats = vm_stats(host)?;
        let page = page_size()?;
        let free = (u64::from(stats.free_count) + u64::from(stats.inactive_count)) * page;
        Some((total.saturating_sub(free), total))
    }

    /// Inactive and purgeable pages, the same figure `vm_stat` reports as cache.
    pub fn cache(host: &Host) -> Option<u64> {
        let stats = vm_stats(host)?;
        let page = page_size()?;
        Some((u64::from(stats.inactive_count) + u64::from(stats.purgeable_count)) * page)
    }

    /// Used and total swap in bytes, from the `vm.swapusage` sysctl.
    pub fn swap(_host: &Host) -> Option<(u64, u64)> {
        let name = CString::new("vm.swapusage").ok()?;
        // SAFETY: a zeroed xsw_usage is a valid out-buffer for vm.swapusage, and the size passed
        // is that struct's size.
        let mut usage: libc::xsw_usage = unsafe { mem::zeroed() };
        let mut size = mem::size_of::<libc::xsw_usage>();
        let status = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                &mut usage as *mut _ as *mut c_void,
                &mut size,
                ptr::null_mut(),
                0,
            )
        };
        (status == 0).then_some((usage.xsu_used, usage.xsu_total))
    }

    /// The 2^32 step a 32-bit counter loses when it wraps.
    const WRAP: u64 = 1 << 32;

    /// The last raw counters of one interface and the wraps `NetTotals` has added to them.
    struct Counter {
        raw_rx: u64,
        raw_tx: u64,
        wrap_rx: u64,
        wrap_tx: u64,
    }

    /// Cumulative bytes received and sent over the non-loopback interfaces. Each interface has one
    /// `RTM_IFINFO2` message in the routing socket's `NET_RT_IFLIST2` dump. The `ifi_ibytes` and
    /// `ifi_obytes` in that message are 32-bit for a busy interface: the value is the true 64-bit
    /// count modulo 2^32, so it steps backwards once per 4 GiB even though the message is 64-bit.
    /// `NetTotals` keeps each interface's last raw value and adds 2^32 whenever the raw value drops,
    /// so the total keeps counting up and matches `netstat`'s deltas. The first read of an
    /// interface has no previous value and takes its raw value as is.
    #[derive(Default)]
    pub struct NetTotals {
        last: HashMap<u32, Counter>,
    }

    impl NetTotals {
        pub fn new() -> NetTotals {
            NetTotals::default()
        }

        /// Cumulative (rx, tx) bytes over the non-loopback interfaces. None when none counted.
        pub fn read(&mut self) -> Option<(u64, u64)> {
            let buf = interface_list()?;
            let mut rx = 0u64;
            let mut tx = 0u64;
            let mut seen = false;
            let mut offset = 0usize;
            let mut present: Vec<u32> = Vec::new();
            // Each message leads with its length (u16) and then its version and type bytes. A zero
            // length would never advance, so it ends the walk.
            while offset + 4 <= buf.len() {
                let len = usize::from(u16::from_ne_bytes([buf[offset], buf[offset + 1]]));
                if len == 0 {
                    break;
                }
                let ty = buf[offset + 3];
                if libc::c_int::from(ty) == libc::RTM_IFINFO2
                    && offset + mem::size_of::<libc::if_msghdr2>() <= buf.len()
                {
                    // SAFETY: the message is an if_msghdr2 and lies wholly inside buf, which
                    // read_unaligned reads without assuming alignment.
                    let msg: libc::if_msghdr2 =
                        unsafe { ptr::read_unaligned(buf.as_ptr().add(offset).cast()) };
                    if !is_loopback(msg.ifm_index) {
                        let raw_rx = msg.ifm_data.ifi_ibytes;
                        let raw_tx = msg.ifm_data.ifi_obytes;
                        present.push(msg.ifm_index.into());
                        let counter = self.last.entry(msg.ifm_index.into()).or_insert(Counter {
                            raw_rx,
                            raw_tx,
                            wrap_rx: 0,
                            wrap_tx: 0,
                        });
                        if raw_rx < counter.raw_rx {
                            counter.wrap_rx = counter.wrap_rx.saturating_add(WRAP);
                        }
                        if raw_tx < counter.raw_tx {
                            counter.wrap_tx = counter.wrap_tx.saturating_add(WRAP);
                        }
                        counter.raw_rx = raw_rx;
                        counter.raw_tx = raw_tx;
                        rx = rx.saturating_add(counter.raw_rx.saturating_add(counter.wrap_rx));
                        tx = tx.saturating_add(counter.raw_tx.saturating_add(counter.wrap_tx));
                        seen = true;
                    }
                }
                offset += len;
            }
            // An interface that left the list and returns starts its counters again, so its old
            // raw value must not make the next step look like a wrap.
            self.last.retain(|index, _| present.contains(index));
            seen.then_some((rx, tx))
        }
    }

    /// The routing socket's interface list. The first call sizes the buffer and the second reads
    /// it; when the list grew in between, the read reports ENOMEM and the pair is tried again.
    fn interface_list() -> Option<Vec<u8>> {
        let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
        let namelen = mib.len() as libc::c_uint;
        for _ in 0..3 {
            let mut size = 0usize;
            // SAFETY: a null buffer makes sysctl write nothing but the size it needs into size.
            let sized = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    namelen,
                    ptr::null_mut(),
                    &mut size,
                    ptr::null_mut(),
                    0,
                )
            };
            if sized != 0 {
                return None;
            }
            let mut buf = vec![0u8; size];
            let mut read = size;
            // SAFETY: buf holds `size` bytes and `read` says how many sysctl may write into it.
            let status = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    namelen,
                    buf.as_mut_ptr().cast(),
                    &mut read,
                    ptr::null_mut(),
                    0,
                )
            };
            if status == 0 {
                buf.truncate(read);
                return Some(buf);
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOMEM) {
                return None;
            }
        }
        None
    }

    /// True for the loopback interface, named `lo0`.
    fn is_loopback(index: u16) -> bool {
        let mut name = [0 as libc::c_char; libc::IF_NAMESIZE];
        // SAFETY: name holds IF_NAMESIZE bytes, the most if_indextoname writes.
        if unsafe { libc::if_indextoname(u32::from(index), name.as_mut_ptr()) }.is_null() {
            return false;
        }
        // SAFETY: a non-null result leaves a NUL-terminated name inside name.
        unsafe { CStr::from_ptr(name.as_ptr()) }.to_bytes() == b"lo0"
    }

    fn sysctl(name: &str) -> Option<u64> {
        let name = CString::new(name).ok()?;
        let mut value: u64 = 0;
        let mut size = mem::size_of::<u64>();
        // Integer sysctls write 4 bytes into this zeroed 8-byte buffer, so the value reads back
        // whole on the little-endian targets macOS runs on.
        // SAFETY: the buffer and its size describe one u64 that sysctlbyname may fill.
        let status = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                &mut value as *mut u64 as *mut c_void,
                &mut size,
                ptr::null_mut(),
                0,
            )
        };
        (status == 0).then_some(value)
    }
}

/// Linux. CPU and memory come from `/proc`, and disk rates from the counter deltas in
/// `/proc/diskstats` over the wall time between samples.
#[cfg(target_os = "linux")]
mod host {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::time::Instant;

    use frank_panel_wire::{DiskInfo, MachineInfo};

    const SECTOR_BYTES: f64 = 512.0;
    /// Names `/sys/block` lists that are not disks: loop, RAM, compressed RAM, device-mapper,
    /// software RAID, optical and floppy drives.
    const VIRTUAL_PREFIXES: [&str; 7] = ["loop", "ram", "zram", "dm-", "md", "sr", "fd"];

    /// Busy and total CPU ticks since boot, summed over every core.
    #[derive(Clone, Copy)]
    struct Ticks {
        busy: u64,
        total: u64,
    }

    /// Sectors read and written per block device, from `/proc/diskstats`.
    type Counters = BTreeMap<String, (u64, u64)>;

    pub struct Host {
        cpu: Option<Ticks>,
        cores: Vec<Ticks>,
        disks: Option<(Instant, Counters)>,
    }

    impl Host {
        pub fn new() -> Host {
            let mut host = Host {
                cpu: None,
                cores: Vec::new(),
                disks: None,
            };
            host.sample();
            host
        }

        /// The machine figures, and each logical CPU's percentage when a rate exists.
        pub fn sample(&mut self) -> (MachineInfo, Vec<f64>) {
            let (cpu_percent, cpu_per_core) = cpu_usage(self);
            let memory = memory(self);
            let machine = MachineInfo {
                cpu_percent,
                cpu_cores: physical_cores(),
                cpu_threads: logical_threads(),
                ram_used_bytes: memory.map(|(used, _)| used),
                ram_total_bytes: memory.map(|(_, total)| total),
                disks: self.disks(),
                gpus: Vec::new(),
            };
            (machine, cpu_per_core)
        }

        fn disks(&mut self) -> Vec<DiskInfo> {
            let now = Instant::now();
            let counters = block_counters();
            let before = self.disks.replace((now, counters.clone()));
            counters
                .iter()
                .map(|(name, &(read, write))| {
                    let rates = before.as_ref().and_then(|(then, previous)| {
                        let secs = now.duration_since(*then).as_secs_f64();
                        let &(old_read, old_write) = previous.get(name)?;
                        (secs > 0.0).then(|| {
                            let rate = |new: u64, old: u64| {
                                new.saturating_sub(old) as f64 * SECTOR_BYTES / secs
                            };
                            (rate(read, old_read), rate(write, old_write))
                        })
                    });
                    DiskInfo {
                        mount: format!("/dev/{name}"),
                        read_bytes_per_sec: rates.map(|(read, _)| read),
                        write_bytes_per_sec: rates.map(|(_, write)| write),
                    }
                })
                .collect()
        }
    }

    /// The whole-machine CPU percentage and each logical CPU's, since the last call. Absent on the
    /// first call, and when the ticks did not move. The per-CPU list is empty unless every CPU has a rate.
    pub fn cpu_usage(host: &mut Host) -> (Option<f64>, Vec<f64>) {
        let (total, cores) = match cpu_ticks() {
            Some((total, cores)) => (Some(total), cores),
            None => (None, Vec::new()),
        };
        let before = std::mem::replace(&mut host.cpu, total);
        let before_cores = std::mem::replace(&mut host.cores, cores);
        let cpu_percent = before
            .zip(total)
            .and_then(|(before, now)| share(before, now));
        let cpu_per_core = if before_cores.len() == host.cores.len() {
            before_cores
                .iter()
                .zip(&host.cores)
                .map(|(before, now)| share(*before, *now))
                .collect::<Option<Vec<f64>>>()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        (cpu_percent, cpu_per_core)
    }

    /// The busy share of the time between two tick readings. A reading that went backwards, or no
    /// time at all, gives no percentage.
    fn share(before: Ticks, now: Ticks) -> Option<f64> {
        let total = now.total.checked_sub(before.total)?;
        let busy = now.busy.checked_sub(before.busy)?;
        (total > 0).then(|| busy as f64 * 100.0 / total as f64)
    }

    /// The aggregate `cpu` line of `/proc/stat` and one line per logical CPU, `cpuN`.
    fn cpu_ticks() -> Option<(Ticks, Vec<Ticks>)> {
        let stat = fs::read_to_string("/proc/stat").ok()?;
        let mut total = None;
        let mut cores = Vec::new();
        for line in stat.lines() {
            let mut parts = line.split_whitespace();
            let Some(name) = parts.next() else {
                continue;
            };
            if name == "cpu" {
                total = ticks(parts);
            } else if name
                .strip_prefix("cpu")
                .is_some_and(|index| index.parse::<u32>().is_ok())
            {
                cores.push(ticks(parts)?);
            }
        }
        Some((total?, cores))
    }

    /// The fields of one `/proc/stat` CPU line: user, nice, system, idle, iowait, irq, softirq and
    /// steal. Guest time is already in user, so it is left out of the total. iowait is time the CPU
    /// sat idle waiting on disk, so it counts as idle.
    fn ticks<'a>(parts: impl Iterator<Item = &'a str>) -> Option<Ticks> {
        let fields: Vec<u64> = parts
            .take(8)
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        let idle = *fields.get(3)? + *fields.get(4)?;
        let total: u64 = fields.iter().sum();
        Some(Ticks {
            busy: total.checked_sub(idle)?,
            total,
        })
    }

    /// Used and total memory in bytes. Used is total minus `MemAvailable`.
    pub fn memory(_host: &Host) -> Option<(u64, u64)> {
        let total = meminfo_kib("MemTotal:")?;
        let available = meminfo_kib("MemAvailable:")?;
        Some((total.saturating_sub(available), total))
    }

    /// None on a kernel without pressure stall information.
    pub fn cpu_pressure(_host: &Host) -> Option<f64> {
        fs::read_to_string("/proc/pressure/cpu")
            .ok()?
            .lines()
            .find_map(super::remote::parse_cpu_pressure)
    }

    /// `Cached:` from `/proc/meminfo`, the page cache that the kernel can reclaim.
    pub fn cache(_host: &Host) -> Option<u64> {
        meminfo_kib("Cached:")
    }

    /// Used and total swap in bytes. Zero total is a real value: the host has no swap.
    pub fn swap(_host: &Host) -> Option<(u64, u64)> {
        let total = meminfo_kib("SwapTotal:")?;
        let free = meminfo_kib("SwapFree:")?;
        Some((total.saturating_sub(free), total))
    }

    /// The named `/proc/meminfo` field in bytes.
    fn meminfo_kib(key: &str) -> Option<u64> {
        let text = fs::read_to_string("/proc/meminfo").ok()?;
        text.lines()
            .find_map(|line| line.strip_prefix(key).and_then(kib))
    }

    fn kib(rest: &str) -> Option<u64> {
        let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
        Some(kib * 1024)
    }

    /// Cumulative bytes received and sent over the non-loopback interfaces in `/proc/net/dev`.
    pub fn net_counters() -> Option<(u64, u64)> {
        let text = fs::read_to_string("/proc/net/dev").ok()?;
        let mut rx = 0u64;
        let mut tx = 0u64;
        let mut seen = false;
        for line in text.lines().skip(2) {
            let Some((iface, values)) = line.split_once(':') else {
                continue;
            };
            if iface.trim() == "lo" {
                continue;
            }
            let values: Vec<u64> = values
                .split_whitespace()
                .filter_map(|value| value.parse().ok())
                .collect();
            if values.len() >= 9 {
                rx = rx.saturating_add(values[0]);
                tx = tx.saturating_add(values[8]);
                seen = true;
            }
        }
        seen.then_some((rx, tx))
    }

    pub struct NetTotals;

    impl NetTotals {
        pub fn new() -> NetTotals {
            NetTotals
        }

        pub fn read(&mut self) -> Option<(u64, u64)> {
            net_counters()
        }
    }

    fn logical_threads() -> Option<u32> {
        // SAFETY: sysconf has no preconditions.
        let online = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
        u32::try_from(online).ok().filter(|&n| n > 0)
    }

    /// The distinct (`physical id`, `core id`) pairs in `/proc/cpuinfo`, one per physical core.
    /// A block that names no `physical id` is taken as socket 0. Absent when no block names a core.
    fn physical_cores() -> Option<u32> {
        let text = fs::read_to_string("/proc/cpuinfo").ok()?;
        let cores: BTreeSet<(u32, u32)> = text
            .split("\n\n")
            .filter_map(|block| {
                let mut socket = None;
                let mut core = None;
                for line in block.lines() {
                    let Some((key, value)) = line.split_once(':') else {
                        continue;
                    };
                    match key.trim() {
                        "physical id" => socket = value.trim().parse().ok(),
                        "core id" => core = value.trim().parse().ok(),
                        _ => {}
                    }
                }
                Some((socket.unwrap_or(0), core?))
            })
            .collect();
        u32::try_from(cores.len()).ok().filter(|&n| n > 0)
    }

    /// Sectors read and written for each whole block device listed in `/sys/block`, skipping the
    /// virtual devices named by `VIRTUAL_PREFIXES`.
    fn block_counters() -> Counters {
        let Ok(entries) = fs::read_dir("/sys/block") else {
            return Counters::new();
        };
        let devices: BTreeSet<String> = entries
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| {
                !VIRTUAL_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
            })
            .collect();
        let Ok(stats) = fs::read_to_string("/proc/diskstats") else {
            return Counters::new();
        };
        stats
            .lines()
            .filter_map(|line| {
                let fields: Vec<&str> = line.split_whitespace().collect();
                let name = *fields.get(2)?;
                if !devices.contains(name) {
                    return None;
                }
                let read = fields.get(5)?.parse().ok()?;
                let write = fields.get(9)?.parse().ok()?;
                Some((name.to_owned(), (read, write)))
            })
            .collect()
    }
}

/// Any other platform reports no host figures, so every host field is absent.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod host {
    use frank_panel_wire::MachineInfo;

    pub struct Host;

    impl Host {
        pub fn new() -> Host {
            Host
        }

        pub fn sample(&mut self) -> (MachineInfo, Vec<f64>) {
            let machine = MachineInfo {
                cpu_percent: None,
                cpu_cores: None,
                cpu_threads: None,
                ram_used_bytes: None,
                ram_total_bytes: None,
                disks: Vec::new(),
                gpus: Vec::new(),
            };
            (machine, Vec::new())
        }
    }

    pub fn cache(_host: &Host) -> Option<u64> {
        None
    }

    pub fn swap(_host: &Host) -> Option<(u64, u64)> {
        None
    }

    pub struct NetTotals;

    impl NetTotals {
        pub fn new() -> NetTotals {
            NetTotals
        }

        pub fn read(&mut self) -> Option<(u64, u64)> {
            net_counters()
        }
    }

    pub fn net_counters() -> Option<(u64, u64)> {
        None
    }
}

