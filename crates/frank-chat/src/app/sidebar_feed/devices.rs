//! The daemon feed's devices as old Frank's device cache, so the Devices tab draws the machines
//! that answered instead of the demo fixture. v2 carries no per-device sessions, so those rows stay
//! empty; the GPU meter carries the current reading only.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use frank_sidebar::devices::{self, DeviceConfig, DeviceHistory, DeviceSnapshot, Transport};
use frank_types::protocol::{DeviceReport, DiskRow, GpuRow, ProcRow};
use frank_panel_wire::{DeviceInfo, DeviceTransport, HostInfo};

use super::super::Ui;
use super::home::{now_ms, unreachable_grace_ms};

const MIB: f64 = 1_048_576.0;

pub(in crate) fn publish(ui: &Ui<'_>) {
    publish_rows(ui.devices.as_deref());
}

/// The chat and the tab publish the same device rows: the chat from its `Ui`, the tab from its panel state.
pub(crate) fn publish_rows(rows: Option<&[DeviceInfo]>) {
    let Some(rows) = rows else {
        return;
    };
    // The rule Home's DEVICES and the web Machines page share: a gone machine is no row.
    let now = now_ms();
    let grace_ms = unreachable_grace_ms();
    devices::publish(
        rows.iter()
            .filter(|device| !grace_ms.is_some_and(|grace| device.gone(now, grace)))
            .map(snapshot)
            .collect(),
    );
}

fn snapshot(info: &DeviceInfo) -> DeviceSnapshot {
    let remote = matches!(info.transport, DeviceTransport::Ssh);
    DeviceSnapshot {
        name: info.name.clone(),
        config: DeviceConfig {
            name: info.id.clone(),
            transport: if remote {
                Transport::Ssh
            } else {
                Transport::Socket
            },
            ssh_host: remote.then(|| info.name.clone()),
            socket_path: PathBuf::new(),
        },
        report: info.host.as_ref().map(|host| report(info, host)),
        sessions: Vec::new(),
        observed_at: observed_at(info.last_success_ms),
        latency_ms: info.latency_ms,
        error: info.error.clone(),
        history: history(info.host.as_ref()),
        reachable: info.reachable,
        last_ok_ms: info.last_success_ms,
        lanes: info.lanes,
        machine_key: info.machine_key.clone(),
    }
}

/// The moment the last answer landed, so old Frank's `age` reads the same as the feed's.
fn observed_at(last_success_ms: Option<u64>) -> Option<Instant> {
    let age = epoch_ms().saturating_sub(last_success_ms?);
    Instant::now().checked_sub(Duration::from_millis(age))
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            since.as_millis().min(u128::from(u64::MAX)) as u64
        })
}

/// CPU is the daemon's history, its last entry read as the current reading: empty with no current
/// reading, and the current reading alone when there is no history. GPU is the current reading only;
/// NET receive is the daemon's history, and the transmit rate has no history on the wire.
fn history(host: Option<&HostInfo>) -> DeviceHistory {
    let Some(host) = host else {
        return DeviceHistory::default();
    };
    DeviceHistory {
        cpu: match host.cpu_percent {
            None => Vec::new(),
            Some(percent) if host.cpu_history.is_empty() => vec![percent / 100.0],
            Some(_) => host.cpu_history.iter().map(|percent| percent / 100.0).collect(),
        },
        gpu: host
            .gpus
            .first()
            .and_then(|gpu| gpu.util_percent)
            .map(|percent| vec![f64::from(percent) / 100.0])
            .unwrap_or_default(),
        net_down: host.net_rx_history.iter().map(|rate| rate / MIB).collect(),
        net_up: host
            .net_tx_bytes_per_sec
            .map(|rate| vec![rate / MIB])
            .unwrap_or_default(),
    }
}

fn report(info: &DeviceInfo, host: &HostInfo) -> DeviceReport {
    DeviceReport {
        host: info.name.clone(),
        role: String::new(),
        collected_ms: info.last_success_ms.unwrap_or_default(),
        cpu_per_core: host
            .cpu_per_core
            .iter()
            .map(|percent| (percent / 100.0) as f32)
            .collect(),
        load_avg: (
            host.load_one.unwrap_or_default() as f32,
            host.load_five.unwrap_or_default() as f32,
            host.load_fifteen.unwrap_or_default() as f32,
        ),
        mem_used_bytes: host.ram_used_bytes.unwrap_or_default(),
        mem_total_bytes: host.ram_total_bytes.unwrap_or_default(),
        swap_used_bytes: host.swap_used_bytes.unwrap_or_default(),
        swap_total_bytes: host.swap_total_bytes.unwrap_or_default(),
        cache_bytes: host.cache_bytes.unwrap_or_default(),
        disks: disk(host),
        net_rx_bytes: host.net_rx_bytes_per_sec.map_or(0, |rate| rate as u64),
        net_tx_bytes: host.net_tx_bytes_per_sec.map_or(0, |rate| rate as u64),
        gate_slots: host.gate_slots_used.zip(host.gate_slots_total),
        gpu: host.gpus.first().map(gpu),
        processes: host.top_processes.iter().map(process).collect(),
        local_models: Vec::new(),
        errors: Vec::new(),
    }
}

fn disk(host: &HostInfo) -> Vec<DiskRow> {
    match (host.disk_total_bytes, host.disk_free_bytes) {
        (Some(total_bytes), Some(free_bytes)) => vec![DiskRow {
            mount: host.disk_mount.clone().unwrap_or_default(),
            total_bytes,
            free_bytes,
        }],
        _ => Vec::new(),
    }
}

fn gpu(gpu: &frank_panel_wire::GpuInfo) -> GpuRow {
    GpuRow {
        name: gpu.name.clone(),
        mem_total_mib: gpu.mem_total_bytes.map_or(0, |bytes| bytes / 1_048_576),
        mem_used_mib: gpu.mem_used_bytes.map_or(0, |bytes| bytes / 1_048_576),
        util_pct: gpu.util_percent.map(|percent| percent as f32),
        temp_c: gpu.temp_c.unwrap_or_default() as f32,
        watts: gpu.power_w.map(|watts| watts as f32),
    }
}

fn process(top: &frank_panel_wire::ProcessInfo) -> ProcRow {
    ProcRow {
        pid: top.pid,
        name: top.name.clone(),
        cpu_pct: top.cpu_percent.unwrap_or_default() as f32,
        mem_bytes: top.mem_bytes.unwrap_or_default(),
        owner: None,
    }
}
