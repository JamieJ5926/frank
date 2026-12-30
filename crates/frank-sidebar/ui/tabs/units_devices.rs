//! Device strip for the Units board: one line per gate host.
//!
//! Probe data comes from the Gates worker's cache (`gates::host_probes`), so
//! this module never spawns ssh itself. The land lease is read locally.

use std::{env, path::PathBuf, process::Command};

use ratatui::{
    layout::Rect,
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

use crate::ui::{
    config,
    kit,
    tabs::{gates, units_source::{self, StageInputs}},
};

/// Host row colours from the mockup: a host with a probe, and one without.
const ROW_LIVE: ratatui::style::Color = ratatui::style::Color::Rgb(135, 215, 135);
const ROW_NO_PROBE: ratatui::style::Color = ratatui::style::Color::Rgb(88, 88, 88);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostLine {
    pub host: String,
    pub load: Option<String>,
    pub slots_busy: u32,
    pub slots_total: u32,
    pub running: Vec<String>,
    /// Unfinished receipts for this host (no exit line). Not the true gate queue.
    pub queue_len: u32,
    pub land_holds: bool,
}

/// Background thread only: spawns nothing itself, reads the probe cache and
/// the local lease.
/// One line per device the Devices tab draws, in the roster's order.
pub fn load_hosts(inputs: &StageInputs) -> Result<Vec<HostLine>, String> {
    let probes = gates::host_probes()?;
    let exclusive_host = crate::gate_devices::exclusive_host()?;
    let land_lease_held = home_pc_lease_held(&exclusive_host);
    let roster = crate::ui::devices::cache().map_or_else(Vec::new, |cache| cache.snapshot_now());
    Ok(roster
        .into_iter()
        .map(|device| {
            let host = device.name;
            let probe = probes.iter().find(|probe| probe.name == host);
            let in_flight: Vec<_> = inputs
                .gate_receipts
                .iter()
                .filter(|receipt| receipt.host == host && receipt.exit.is_none())
                .collect();
            let running = in_flight
                .iter()
                .map(|receipt| unit_for_head(inputs, &receipt.sha))
                .collect();
            HostLine {
                host: host.to_owned(),
                load: probe.and_then(|probe| match (probe.load, probe.cores) {
                    (Some(load), Some(cores)) => Some(format!("{load}/{cores}")),
                    _ => None,
                }),
                slots_busy: probe.map_or(0, |probe| probe.held),
                slots_total: probe.map_or(0, |_| gates::HOST_SLOT_COUNT as u32),
                running,
                queue_len: in_flight.len() as u32,
                land_holds: host == exclusive_host && land_lease_held,
            }
        })
        .collect())
}

/// Unit name for a head sha, or the short sha when no unit owns it.
fn unit_for_head(inputs: &StageInputs, sha: &str) -> String {
    inputs
        .units
        .iter()
        .find(|unit| unit.head.as_deref() == Some(sha))
        .map_or_else(
            || sha.chars().take(12).collect(),
            |unit| units_source::row_title(&unit.unit).to_owned(),
        )
}

/// Exclusive-host lease: symlink `$ROOT/.<exclusive_host>.exclusive` whose target is
/// `pid:epoch` (home-exclusive.sh:5, :10-17, :76-81). Held iff the pid is alive.
fn home_pc_lease_held(exclusive_host: &str) -> bool {
    let root = config::gate_root()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".omp/wt/.cargo-target-frank")
        });
    let Ok(target) = std::fs::read_link(root.join(format!(".{exclusive_host}.exclusive"))) else {
        return false;
    };
    let Some(pid) = target.to_string_lossy().split(':').next().map(str::to_owned) else {
        return false;
    };
    if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    Command::new("kill")
        .args(["-0", &pid])
        .status()
        .is_ok_and(|status| status.success())
}

pub(crate) fn render_strip(f: &mut Frame, area: Rect, hosts: &[HostLine]) {
    let width = usize::from(area.width);
    let mut lines = Vec::with_capacity(hosts.len());
    for host in hosts {
        let state = match (host.load.is_some(), host.slots_total) {
            (false, _) => "no probe",
            (true, _) if host.slots_busy >= host.slots_total && host.slots_total > 0 => "busy",
            (true, _) if !host.running.is_empty() => "busy",
            _ => "idle",
        };
        let dot = match state {
            "busy" => kit::state_dot("run"),
            "idle" => kit::state_dot("done"),
            _ => kit::state_dot("queue"),
        };
        let running = if host.running.is_empty() {
            "none".to_owned()
        } else {
            host.running.join(", ")
        };
        let fields = [
            format!("{} {state}", host.host),
            format!("load {}", host.load.as_deref().unwrap_or("?")),
            format!("busy {}/{}", host.slots_busy, host.slots_total),
            format!("running: {running}"),
            format!("in flight {}", host.queue_len),
            format!("land: {}", if host.land_holds { "holds" } else { "free" }),
        ];
        // The mockup colours the whole row by state and cuts it at the panel edge, between fields, with an ellipsis.
        let colour = if state == "no probe" { ROW_NO_PROBE } else { ROW_LIVE };
        lines.push(Line::from(vec![
            Span::styled(dot.content, ratatui::style::Style::default().fg(colour)),
            Span::styled(format!(" {}", kit::fit_fields(&fields, "  ", width.saturating_sub(2))), ratatui::style::Style::default().fg(colour)),
        ]));
    }
    f.render_widget(Paragraph::new(lines), area);
}
