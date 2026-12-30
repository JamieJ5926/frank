//! The ssh half of the Devices tab: one one-shot poll of a configured host, and the parser that
//! turns its frame into a `HostInfo`.
//!
//! A frame is plain text, one record per line, each keyed by its first word. The parser reads the
//! records that are there and leaves a field whose record is missing `None`, never zero.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{GPU_QUERY, NetBaseline, TOP_PROCESS_COUNT, net_rates, parse_gpu_line};
use frank_fmt::text::first_nonblank_line;
use frank_panel_wire::{GpuInfo, HostInfo, ProcessInfo};

/// Longest stdout kept from one poll. A frame is a few kilobytes, so this only bounds a runaway host.
const STDOUT_CAP: usize = 1 << 20;
const POLL_STEP: Duration = Duration::from_millis(20);

/// The one-shot run on the remote host. Each record is prefixed with its key, so the parser needs
/// no column positions beyond the ones each key documents.
pub fn script() -> String {
    frank_loadbalance::probe::script("", GPU_QUERY)
}

/// What the poller keeps between two frames of one host: the last CPU totals and network counters.
#[derive(Debug, Default)]
pub struct Prev {
    cpu: Option<CpuTotals>,
    cores: Vec<CpuTotals>,
    net: NetBaseline,
}

/// The ssh arguments every machine call shares: no prompt, the connect timeout, and `--` before the
/// destination, so a destination is never read as an option.
pub fn ssh_args(host: &str, connect_timeout_secs: u64) -> Vec<String> {
    vec![
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        format!("ConnectTimeout={connect_timeout_secs}"),
        "--".to_owned(),
        host.to_owned(),
    ]
}

/// Runs the one-shot on `host` over ssh and returns its stdout. `connect_timeout_secs` is the ssh
/// `ConnectTimeout`, the `remote.connectTimeoutSecs` setting. The child is killed and reaped when
/// the timeout passes; stderr keeps only its first `stderr_cap` bytes, and its first line is the
/// error a failed poll reports.
pub fn poll(
    host: &str,
    timeout: Duration,
    connect_timeout_secs: u64,
    stderr_cap: usize,
) -> Result<String, String> {
    poll_script(host, &script(), timeout, connect_timeout_secs, stderr_cap)
}

/// Runs the given `script` on `host` over ssh, with the same limits and result as `poll`. The disk
/// probe uses it.
pub fn poll_script(
    host: &str,
    script: &str,
    timeout: Duration,
    connect_timeout_secs: u64,
    stderr_cap: usize,
) -> Result<String, String> {
    let mut child = Command::new("ssh")
        .args(ssh_args(host, connect_timeout_secs))
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("ssh: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .map(|pipe| thread::spawn(move || keep(pipe, STDOUT_CAP)));
    let stderr = child
        .stderr
        .take()
        .map(|pipe| thread::spawn(move || keep(pipe, stderr_cap)));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL_STEP),
            Ok(None) => {
                stop(&mut child);
                return Err(format!("timed out after {} ms", timeout.as_millis()));
            }
            Err(error) => {
                stop(&mut child);
                return Err(format!("ssh: {error}"));
            }
        }
    };
    let out = join(stdout);
    let err = join(stderr);
    if status.success() {
        Ok(String::from_utf8_lossy(&out).into_owned())
    } else {
        let text = String::from_utf8_lossy(&err);
        Err(first_nonblank_line(&text)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("ssh exited with {status}")))
    }
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Reads a pipe to its end, keeping at most `cap` bytes. The rest is drained, so a chatty child
/// never blocks on a full pipe.
fn keep(mut pipe: impl Read, cap: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let room = cap.saturating_sub(kept.len());
                kept.extend_from_slice(&chunk[..read.min(room)]);
            }
        }
    }
    kept
}

fn join(handle: Option<JoinHandle<Vec<u8>>>) -> Vec<u8> {
    handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default()
}

/// Builds one host's facts from one frame. The CPU percentage and the network rates need the
/// previous frame, which `prev` carries. `None` when the frame holds no record this parser knows:
/// that is an unreadable sample, not an empty host.
pub fn host_info(text: &str, prev: &mut Prev) -> Option<HostInfo> {
    let mut known = false;
    let mut cpu = None;
    let mut sampled_cpu = None;
    let mut per_core: Vec<Option<CpuTotals>> = Vec::new();
    let mut cores = None;
    let mut load: [Option<f64>; 3] = [None; 3];
    let mut memory = Memory::default();
    let mut cpu_pressure = None;
    let mut net = None;
    let mut disk = None;
    let mut processes = None;
    let mut top_rows: Vec<ProcessInfo> = Vec::new();
    let mut gpus: Vec<GpuInfo> = Vec::new();
    for line in text.lines() {
        let line = line.trim_start();
        let (key, rest) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "stat" => cpu = parse_stat(rest),
            "cpu" => {
                sampled_cpu = rest
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|percent| (0.0..=100.0).contains(percent));
            }
            "core" => per_core.push(parse_stat(rest)),
            "loadavg" => load = parse_loadavg(rest),
            "cores" => cores = rest.trim().parse().ok(),
            "mem" => memory.record(rest),
            "psi" => cpu_pressure = cpu_pressure.or_else(|| parse_cpu_pressure(rest)),
            "net" => {
                if let Some((_, rx, tx)) = parse_net(rest).filter(|(iface, _, _)| *iface != "lo") {
                    let (sum_rx, sum_tx) = net.unwrap_or((0, 0));
                    net = Some((sum_rx + rx, sum_tx + tx));
                }
            }
            "df" => disk = parse_df(rest),
            "procs" => {
                processes = rest
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .map(|lines| lines.saturating_sub(1));
            }
            "top" => top_rows.extend(parse_top(rest)),
            "gpu" => gpus.extend(parse_gpu_line(rest.trim())),
            _ => continue,
        }
        known = true;
    }
    if !known {
        return None;
    }
    // The rows of a frame that sent a `cpu` figure are shares of its own sample, not lifetime
    // averages.
    for row in &mut top_rows {
        row.cpu_lifetime = sampled_cpu.is_none();
    }

    let per_core: Vec<CpuTotals> = per_core
        .into_iter()
        .collect::<Option<_>>()
        .unwrap_or_default();
    let cpu_percent = sampled_cpu.or_else(|| {
        cpu.zip(prev.cpu)
            .and_then(|(now, before)| busy_percent(before, now))
    });
    let cpu_per_core = if prev.cores.len() == per_core.len() {
        per_core
            .iter()
            .zip(&prev.cores)
            .map(|(now, before)| busy_percent(*before, *now))
            .collect::<Option<Vec<f64>>>()
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if cpu.is_some() {
        prev.cpu = cpu;
    }
    if !per_core.is_empty() {
        prev.cores = per_core;
    }
    let (net_rx_bytes_per_sec, net_tx_bytes_per_sec) = net_rates(&mut prev.net, net);

    let (disk_mount, disk_used_bytes, disk_total_bytes, disk_free_bytes) = match disk {
        Some(disk) => (
            Some(disk.mount),
            Some(disk.used),
            Some(disk.total),
            Some(disk.free),
        ),
        None => (None, None, None, None),
    };
    Some(HostInfo {
        cpu_percent,
        cpu_pressure,
        cpu_per_core,
        cores,
        load_one: load[0],
        load_five: load[1],
        load_fifteen: load[2],
        ram_used_bytes: memory
            .total
            .zip(memory.available)
            .map(|(total, available)| total.saturating_sub(available)),
        ram_total_bytes: memory.total,
        swap_used_bytes: memory
            .swap_total
            .zip(memory.swap_free)
            .map(|(total, free)| total.saturating_sub(free)),
        swap_total_bytes: memory.swap_total,
        cache_bytes: memory.cached,
        disk_mount,
        disk_used_bytes,
        disk_total_bytes,
        disk_free_bytes,
        net_rx_bytes_per_sec,
        net_tx_bytes_per_sec,
        net_rx_history: Vec::new(),
        cpu_history: Vec::new(),
        gpus,
        top: top_rows.first().cloned(),
        top_processes: top_rows.into_iter().take(TOP_PROCESS_COUNT).collect(),
        processes,
        local_models: None,
        agents: None,
        gate_slots_used: None,
        gate_slots_total: None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CpuTotals {
    total: u64,
    idle: u64,
}

/// The aggregate `cpu` line of `/proc/stat`: user, nice, system, idle, iowait, irq, softirq, steal.
/// Idle counts iowait, as `top` does, so a waiting disk is not reported as work.
fn parse_stat(rest: &str) -> Option<CpuTotals> {
    let values = rest
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(str::parse::<u64>)
        .collect::<Result<Vec<u64>, _>>()
        .ok()?;
    if values.len() < 4 {
        return None;
    }
    let total = values.iter().sum();
    let idle = values[3] + values.get(4).copied().unwrap_or(0);
    Some(CpuTotals { total, idle })
}

/// `avg10` of the `some` line of `/proc/pressure/cpu`: the percent of the last 10 s in which a
/// runnable task waited for a CPU. The `full` line gives None.
pub(super) fn parse_cpu_pressure(line: &str) -> Option<f64> {
    line.strip_prefix("some ")?
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse()
        .ok()
}

/// The busy share of the time between two reads. A read that went backwards, or no time at all,
/// gives no percentage rather than a fake one.
fn busy_percent(before: CpuTotals, now: CpuTotals) -> Option<f64> {
    let total = now.total.checked_sub(before.total)?;
    let idle = now.idle.checked_sub(before.idle)?;
    if total == 0 {
        return None;
    }
    Some(100.0 * total.saturating_sub(idle) as f64 / total as f64)
}

/// One row of the busiest processes: `pid comm pcpu rss`, with `rss` in KiB. The command name is
/// every field between the pid and the two figures, so a name with a space still parses. `pcpu` is
/// `ps`'s lifetime average here; `host_info` clears `cpu_lifetime` on a frame whose `cpu` record
/// makes the rows shares of the probe's own sample instead.
fn parse_top(rest: &str) -> Option<ProcessInfo> {
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let [pid, name @ .., cpu, rss] = fields.as_slice() else {
        return None;
    };
    if name.is_empty() {
        return None;
    }
    Some(ProcessInfo {
        pid: pid.parse().ok()?,
        name: name.join(" "),
        cpu_percent: Some(cpu.parse().ok()?),
        cpu_lifetime: true,
        mem_bytes: Some(rss.parse::<u64>().ok()?.saturating_mul(1024)),
    })
}

fn parse_loadavg(rest: &str) -> [Option<f64>; 3] {
    let mut fields = rest
        .split_whitespace()
        .map(|field| field.parse::<f64>().ok());
    [
        fields.next().flatten(),
        fields.next().flatten(),
        fields.next().flatten(),
    ]
}

/// The `/proc/meminfo` figures the panel shows, in bytes. The file reports kibibytes.
#[derive(Default)]
struct Memory {
    total: Option<u64>,
    available: Option<u64>,
    cached: Option<u64>,
    swap_total: Option<u64>,
    swap_free: Option<u64>,
}

impl Memory {
    fn record(&mut self, rest: &str) {
        let mut fields = rest.split_whitespace();
        let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
            return;
        };
        let Ok(kib) = value.parse::<u64>() else {
            return;
        };
        let bytes = kib.saturating_mul(1024);
        let slot = match key.trim_end_matches(':') {
            "MemTotal" => &mut self.total,
            "MemAvailable" => &mut self.available,
            "Cached" => &mut self.cached,
            "SwapTotal" => &mut self.swap_total,
            "SwapFree" => &mut self.swap_free,
            _ => return,
        };
        *slot = Some(bytes);
    }
}

struct Disk {
    mount: String,
    total: u64,
    used: u64,
    free: u64,
}

/// One `df -kP /` data row: `Filesystem 1024-blocks Used Available Capacity Mounted-on`. The header
/// row fails to parse, so it is skipped.
fn parse_df(rest: &str) -> Option<Disk> {
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let bytes = |index: usize| {
        fields
            .get(index)?
            .parse::<u64>()
            .ok()
            .map(|blocks| blocks.saturating_mul(1024))
    };
    Some(Disk {
        total: bytes(1)?,
        used: bytes(2)?,
        free: bytes(3)?,
        mount: fields.get(5..)?.join(" "),
    })
}

/// One interface row of `/proc/net/dev`: the name, then receive bytes (field 0) and transmit bytes
/// (field 8) after the name.
fn parse_net(rest: &str) -> Option<(&str, u64, u64)> {
    let fields: Vec<&str> = rest.split_whitespace().collect();
    Some((
        fields.first()?.trim_end_matches(':'),
        fields.get(1)?.parse().ok()?,
        fields.get(9)?.parse().ok()?,
    ))
}

