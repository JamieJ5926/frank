//! One machine's block: its header, then its meter rows in the plan's order.

use super::meter_row::{bar_spans, meter, ramp, slot_spans};
use frank_tui_chat::chat::PanelLook;
use frank_panel_wire::{DeviceInfo, DeviceTransport, GpuInfo, HostInfo, ProcessInfo};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

const GIB: f64 = (1u64 << 30) as f64;
const MIB: f64 = (1u64 << 20) as f64;

pub fn block(device: &DeviceInfo, look: &PanelLook) -> Vec<Line<'static>> {
    let host = device.host.as_ref();
    let mut lines = vec![header(device, look)];
    let gpus: &[GpuInfo] = host.map_or(&[], |host| host.gpus.as_slice());
    lines.extend(gpus.iter().map(|gpu| gpu_row(look, gpu)));
    if !gpus.is_empty() {
        lines.push(vram_row(gpus, look));
    }
    lines.push(mem_row(host, look));
    lines.push(swap_row(host, look));
    lines.push(cache_row(host, look));
    lines.push(disk_row(host, look));
    lines.push(top_row(host, look));
    lines.push(net_row(host, look));
    lines.push(gate_row(host, look));
    lines.push(load_row(host, look));
    lines.push(cores_row(host, look));
    lines.extend(counts_rows(host, look));
    lines
}

fn header(device: &DeviceInfo, look: &PanelLook) -> Line<'static> {
    let body = Style::default().fg(Color::Indexed(look.theme.panel_body));
    let name = match device.transport {
        DeviceTransport::Local if device.name != device.id => look
            .theme
            .panel_local_header
            .replace("{name}", &device.name),
        _ => device.name.clone(),
    };
    let mut spans = vec![Span::styled(
        name,
        Style::default().fg(Color::Indexed(look.theme.panel_title)),
    )];
    if !device.reachable {
        let age = device
            .last_success_ms
            .map_or_else(|| look.theme.panel_never.clone(), age_text);
        spans.push(Span::styled(look.theme.panel_meta_separator.clone(), body));
        spans.push(Span::styled(
            look.theme.panel_unreachable.clone(),
            Style::default().fg(Color::Indexed(look.theme.panel_meter_hot)),
        ));
        spans.push(Span::styled(look.theme.panel_meta_separator.clone(), body));
        spans.push(Span::styled(
            look.theme.panel_last_ok.replace("{time}", &age),
            Style::default().fg(Color::Indexed(look.theme.panel_label)),
        ));
    }
    Line::from(spans)
}

/// How long ago `since_ms` (a unix time in milliseconds) was, as a short count of its largest unit.
fn age_text(since_ms: u64) -> String {
    let now_ms = frank_types::now_ms();
    let secs = now_ms.saturating_sub(since_ms) / 1000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn unknown(look: &PanelLook) -> String {
    look.theme.panel_unknown.clone()
}

fn joined(look: &PanelLook, parts: &[String]) -> String {
    parts.join(&look.theme.panel_meta_separator)
}

pub(in crate) fn gib(bytes: u64) -> String {
    format!("{:.1}G", bytes as f64 / GIB)
}

pub(in crate) fn rate(bytes_per_sec: Option<f64>, look: &PanelLook) -> String {
    bytes_per_sec.map_or_else(|| unknown(look), |rate| format!("{:.1}M/s", rate / MIB))
}

/// `used/total` in GiB when both are known, otherwise the unknown glyph.
pub(in crate) fn used_of_total(
    used: Option<u64>,
    total: Option<u64>,
    look: &PanelLook,
) -> String {
    match (used, total) {
        (Some(used), Some(total)) => format!("{}/{}", gib(used), gib(total)),
        _ => unknown(look),
    }
}

pub(in crate) fn fraction(used: Option<u64>, total: Option<u64>) -> Option<f64> {
    match (used, total) {
        (Some(used), Some(total)) if total > 0 => Some(used as f64 / total as f64),
        _ => None,
    }
}

fn bar_for(look: &PanelLook, fraction: Option<f64>, colour: u8) -> Vec<Span<'static>> {
    fraction.map_or_else(Vec::new, |f| bar_spans(look, f, colour))
}

pub(in crate) fn gpu_row(look: &PanelLook, gpu: &GpuInfo) -> Line<'static> {
    let util = gpu.util_percent.map(|p| p as f64 / 100.0);
    let util_text = gpu
        .util_percent
        .map_or_else(|| unknown(look), |p| format!("{p}%"));
    let memory = used_of_total(gpu.mem_used_bytes, gpu.mem_total_bytes, look);
    let value = joined(look, &[gpu.name.clone(), util_text, memory]);
    let bar = util.map_or_else(Vec::new, |f| bar_spans(look, f, ramp(look, f)));
    meter(look, &look.theme.panel_label_gpu, bar, &value)
}

/// A used-of-total meter whose bar takes the warn ramp at its fill.
pub(in crate) fn used_row(
    look: &PanelLook,
    label: &str,
    used: Option<u64>,
    total: Option<u64>,
) -> Line<'static> {
    let frac = fraction(used, total);
    let bar = frac.map_or_else(Vec::new, |f| bar_spans(look, f, ramp(look, f)));
    meter(look, label, bar, &used_of_total(used, total, look))
}

/// The memory of every card together, when the cards report it.
pub(in crate) fn vram_row(gpus: &[GpuInfo], look: &PanelLook) -> Line<'static> {
    used_row(
        look,
        &look.theme.panel_label_vrm,
        gpus.iter().map(|g| g.mem_used_bytes).sum::<Option<u64>>(),
        gpus.iter().map(|g| g.mem_total_bytes).sum::<Option<u64>>(),
    )
}

pub(in crate) fn memory_row(
    look: &PanelLook,
    used: Option<u64>,
    total: Option<u64>,
) -> Line<'static> {
    used_row(look, &look.theme.panel_label_memory, used, total)
}

fn mem_row(host: Option<&HostInfo>, look: &PanelLook) -> Line<'static> {
    memory_row(
        look,
        host.and_then(|h| h.ram_used_bytes),
        host.and_then(|h| h.ram_total_bytes),
    )
}

fn swap_row(host: Option<&HostInfo>, look: &PanelLook) -> Line<'static> {
    used_row(
        look,
        &look.theme.panel_label_swp,
        host.and_then(|h| h.swap_used_bytes),
        host.and_then(|h| h.swap_total_bytes),
    )
}

fn cache_row(host: Option<&HostInfo>, look: &PanelLook) -> Line<'static> {
    let cache = host.and_then(|h| h.cache_bytes);
    let ram_total = host.and_then(|h| h.ram_total_bytes);
    let bar = bar_for(
        look,
        fraction(cache, ram_total),
        look.theme.panel_meter_cool,
    );
    let value = cache.map_or_else(|| unknown(look), gib);
    meter(look, &look.theme.panel_label_cch, bar, &value)
}

fn disk_row(host: Option<&HostInfo>, look: &PanelLook) -> Line<'static> {
    let mount = host
        .and_then(|h| h.disk_mount.clone())
        .unwrap_or_else(|| unknown(look));
    let used = host.and_then(|h| h.disk_used_bytes);
    let total = host.and_then(|h| h.disk_total_bytes);
    let frac = fraction(used, total);
    let colour = match frac {
        Some(f) if f * 100.0 >= look.theme.panel_disk_warn_percent as f64 => {
            look.theme.panel_meter_hot
        }
        _ => look.theme.panel_meter_ok,
    };
    let bar = bar_for(look, frac, colour);
    let value = joined(look, &[mount, used_of_total(used, total, look)]);
    meter(look, &look.theme.panel_label_disk, bar, &value)
}

pub(in crate) fn top_row(host: Option<&HostInfo>, look: &PanelLook) -> Line<'static> {
    let top: Option<&ProcessInfo> = host.and_then(|h| h.top.as_ref());
    let cores = host.and_then(|h| h.cores).filter(|c| *c > 0);
    let cpu = top.and_then(|p| p.cpu_percent);
    let frac = match (cpu, cores) {
        (Some(cpu), Some(cores)) => Some(cpu / (100.0 * cores as f64)),
        _ => None,
    };
    let bar = frac.map_or_else(Vec::new, |f| bar_spans(look, f, ramp(look, f)));
    let name = top.map_or_else(|| unknown(look), |p| p.name.clone());
    let cpu_text = cpu.map_or_else(|| unknown(look), |c| format!("{c:.0}%"));
    let value = joined(look, &[name, cpu_text]);
    meter(look, &look.theme.panel_label_top, bar, &value)
}

fn net_row(host: Option<&HostInfo>, look: &PanelLook) -> Line<'static> {
    let down = host.and_then(|h| h.net_rx_bytes_per_sec);
    let up = host.and_then(|h| h.net_tx_bytes_per_sec);
    let value = look
        .theme
        .panel_net_format
        .replace("{down}", &rate(down, look))
        .replace("{up}", &rate(up, look));
    meter(look, &look.theme.panel_label_net, Vec::new(), &value)
}

fn gate_row(host: Option<&HostInfo>, look: &PanelLook) -> Line<'static> {
    let used = host.and_then(|h| h.gate_slots_used);
    let total = host.and_then(|h| h.gate_slots_total);
    match (used, total) {
        (Some(used), Some(total)) => meter(
            look,
            &look.theme.panel_label_gate,
            slot_spans(look, used, total),
            &format!("{used}/{total}"),
        ),
        _ => meter(
            look,
            &look.theme.panel_label_gate,
            Vec::new(),
            &unknown(look),
        ),
    }
}

pub(in crate) fn load_row(host: Option<&HostInfo>, look: &PanelLook) -> Line<'static> {
    let one = host.and_then(|h| h.load_one);
    let five = host.and_then(|h| h.load_five);
    let fifteen = host.and_then(|h| h.load_fifteen);
    let cores = host.and_then(|h| h.cores).filter(|c| *c > 0);
    let ratio = match (one, cores) {
        (Some(one), Some(cores)) => Some(one / cores as f64),
        _ => None,
    };
    let fmt2 = |v: Option<f64>| v.map_or_else(|| unknown(look), |v| format!("{v:.2}"));
    let ratio_text = ratio.map_or_else(|| unknown(look), |r| format!("{r:.2}x"));
    let value = joined(
        look,
        &[
            ratio_text,
            format!("{} {} {}", fmt2(one), fmt2(five), fmt2(fifteen)),
        ],
    );
    let bar = ratio.map_or_else(Vec::new, |r| bar_spans(look, r.min(1.0), ramp(look, r)));
    meter(look, &look.theme.panel_label_load, bar, &value)
}

fn cores_row(host: Option<&HostInfo>, look: &PanelLook) -> Line<'static> {
    let cpu = host.and_then(|h| h.cpu_percent);
    let cores = host.and_then(|h| h.cores);
    let frac = cpu.map(|c| c / 100.0);
    let bar = bar_for(
        look,
        frac,
        frac.map_or(look.theme.panel_meter_ok, |f| ramp(look, f)),
    );
    let cpu_text = cpu.map_or_else(|| unknown(look), |c| format!("{c:.0}%"));
    let cores_text = cores.map_or_else(|| unknown(look), |c| c.to_string());
    let value = joined(look, &[cpu_text, cores_text]);
    meter(look, &look.theme.panel_label_cores, bar, &value)
}

fn counts_rows(host: Option<&HostInfo>, look: &PanelLook) -> [Line<'static>; 3] {
    [
        (
            &look.theme.panel_label_processes,
            host.and_then(|h| h.processes),
        ),
        (
            &look.theme.panel_label_local_models,
            host.and_then(|h| h.local_models),
        ),
        (&look.theme.panel_label_agents, host.and_then(|h| h.agents)),
    ]
    .map(|(label, count)| {
        let text = count.map_or_else(|| unknown(look), |c| c.to_string());
        meter(look, label, Vec::new(), &text)
    })
}
