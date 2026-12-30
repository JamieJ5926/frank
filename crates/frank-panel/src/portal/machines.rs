//! The machines part of the setup page: the computers Frank runs on. Everything comes from the daemon's
//! live document (`devices`, `lanes` and `buildQueue`); this module starts no poll of its own. No
//! address or ssh name leaves it: a machine is shown by its `[machines.<name>]` name.
//!
//! One row per machine that has not left (`DeviceInfo::gone`), and one row `queue` while builds wait for a
//! place on no machine yet. A row holds only what the page shows, already rounded, so the stream sends it
//! again only when that changes.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use frank_rpc::panel::wire::{
    BuildTicket, DeviceInfo, DeviceTransport, HostInfo, LaneInfo, PanelState,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::shape::{self, Project};
use super::{Ask, Portal, Refusal, Reply, Tab};

pub const TAB: Tab = Tab {
    name: "machines",
    read: Some(read),
    acts: &[],
    rows: Some(rows),
    line: None,
    find: None,
    start: None,
};

/// The feed's name for the machine the daemon runs on.
const LOCAL: &str = "local";

/// The built-in `remote.unreachableGrace`; the registry row in `frank-settings` states the same.
const UNREACHABLE_GRACE_SECS: u64 = 120;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Card {
    id: String,
    name: String,
    /// The machine Frank itself runs on.
    here: bool,
    /// `up`, `down` (it did not answer) or `waiting` (no numbers yet).
    state: &'static str,
    /// When it last answered. To the minute while it is up.
    heard_at: Option<u64>,
    /// One-minute load for each core, to one decimal.
    load: Option<f64>,
    cores: Option<u32>,
    /// To the nearest 5.
    memory_percent: Option<u64>,
    memory_gb: Option<u64>,
    disk_free_gb: Option<u64>,
    /// The share of the disk that is not free, to the nearest 5.
    disk_percent: Option<u64>,
    agents: Option<usize>,
    builds_running: usize,
    builds_waiting: usize,
    /// The projects its running agents work on, most agents first.
    on: Vec<On>,
}

#[derive(Serialize)]
struct On {
    project: String,
    agents: usize,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SettingsFile {
    machines: BTreeMap<String, MachineRow>,
    remote: RemoteTable,
}

/// The `[remote]` key this page reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RemoteTable {
    /// Seconds the page keeps a machine that stopped answering. Key `remote.unreachableGrace`, default 120.
    unreachable_grace: u64,
}

impl Default for RemoteTable {
    fn default() -> Self {
        Self {
            unreachable_grace: UNREACHABLE_GRACE_SECS,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct MachineRow {
    ssh: String,
}

fn read(portal: &Portal, _ask: &Ask<'_>) -> Result<Reply, Refusal> {
    let Some(state) = portal.feed.now() else {
        return Err(Refusal::Down("Frank is not running.".to_owned()));
    };
    let rows: Vec<Value> = rows(portal, &state)
        .into_iter()
        .map(|(_, row)| row)
        .collect();
    Ok(Reply::Json(json!({ "rows": rows })))
}

fn rows(portal: &Portal, state: &PanelState) -> Vec<(String, Value)> {
    let settings = settings_file(&portal.agent_dir);
    let grace_ms = settings.remote.unreachable_grace.saturating_mul(1000);
    let names = machine_names(settings.machines);
    let now = now_ms();
    let projects = shape::projects(portal);
    let queue = state.build_queue.as_deref().unwrap_or_default();
    let lanes = state.lanes.as_deref().unwrap_or_default();
    let mut rows: Vec<(String, Value)> = state
        .devices
        .iter()
        .flatten()
        .enumerate()
        .filter(|(_, device)| !device.gone(now, grace_ms))
        .map(|(at, device)| {
            let card = card(at, device, &names, &projects, lanes, queue);
            (card.id.clone(), json!(card))
        })
        .collect();
    let waiting = queue
        .iter()
        .filter(|ticket| ticket.machine.is_none() && ticket.waited_secs.is_some())
        .count();
    if waiting > 0 {
        rows.push((
            "queue".to_owned(),
            json!({ "id": "queue", "waiting": waiting }),
        ));
    }
    rows
}

/// The settings this page reads, each at its default when the file is missing or is not TOML.
fn settings_file(agent_dir: &Path) -> SettingsFile {
    std::fs::read_to_string(agent_dir.join("settings.toml"))
        .ok()
        .and_then(|text| toml::from_str::<SettingsFile>(&text).ok())
        .unwrap_or_default()
}

/// Each configured machine's name, by the ssh destination the feed knows it by.
fn machine_names(machines: BTreeMap<String, MachineRow>) -> BTreeMap<String, String> {
    machines.into_iter().map(|(name, row)| (row.ssh, name)).collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

fn card(
    at: usize,
    device: &DeviceInfo,
    names: &BTreeMap<String, String>,
    projects: &[Project],
    lanes: &[LaneInfo],
    queue: &[BuildTicket],
) -> Card {
    let here = device.transport == DeviceTransport::Local;
    // The name a lane row gives this machine as its host.
    let (id, host_name) = if here {
        (LOCAL.to_owned(), LOCAL.to_owned())
    } else {
        let name = names
            .get(&device.id)
            .cloned()
            .unwrap_or_else(|| format!("Computer {}", at + 1));
        (name.clone(), name)
    };
    let name = match (here, device.name.as_str()) {
        (true, LOCAL) if cfg!(target_os = "macos") => "This Mac".to_owned(),
        (true, LOCAL) => "This computer".to_owned(),
        (true, own) => own.to_owned(),
        (false, _) => host_name.clone(),
    };
    // The local machine is always reachable, so it is up once it has a sample. A remote one that
    // has not answered and has no error has not been polled yet.
    let status = match (device.reachable, &device.host, &device.error) {
        (true, Some(_), _) => "up",
        (false, _, Some(_)) => "down",
        _ => "waiting",
    };
    let heard_at = device.last_success_ms.map(|heard| {
        if status == "up" {
            heard / 60_000 * 60_000
        } else {
            heard
        }
    });
    let host = device.host.as_ref();
    let builds = |waiting: bool| {
        queue
            .iter()
            .filter(|ticket| ticket.machine.as_deref() == Some(device.id.as_str()))
            .filter(|ticket| ticket.waited_secs.is_some() == waiting)
            .count()
    };
    Card {
        id,
        name,
        here,
        state: status,
        heard_at,
        load: host.and_then(load_per_core),
        cores: host.and_then(|host| host.cores),
        memory_percent: host
            .and_then(|host| used_percent(host.ram_used_bytes?, host.ram_total_bytes?)),
        memory_gb: host.and_then(|host| Some(gigabytes(host.ram_total_bytes?))),
        disk_free_gb: host.and_then(|host| Some(gigabytes(host.disk_free_bytes?))),
        disk_percent: host.and_then(|host| {
            let total = host.disk_total_bytes?;
            used_percent(total.saturating_sub(host.disk_free_bytes?), total)
        }),
        agents: device.lanes,
        builds_running: builds(false),
        builds_waiting: builds(true),
        on: working_on(&host_name, projects, lanes),
    }
}

fn load_per_core(host: &HostInfo) -> Option<f64> {
    let cores = host.cores.filter(|&cores| cores > 0)?;
    Some((host.load_one? / f64::from(cores) * 10.0).round() / 10.0)
}

/// `used` as a percent of `total`, to the nearest 5.
fn used_percent(used: u64, total: u64) -> Option<u64> {
    (total > 0).then(|| (used as f64 * 20.0 / total as f64).round() as u64 * 5)
}

/// Bytes as whole decimal gigabytes, as disks are sold and the Mac shows them.
fn gigabytes(bytes: u64) -> u64 {
    (bytes + 500_000_000) / 1_000_000_000
}

fn working_on(host: &str, projects: &[Project], lanes: &[LaneInfo]) -> Vec<On> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for lane in lanes {
        let lane_host = if lane.host.is_empty() {
            LOCAL
        } else {
            lane.host.as_str()
        };
        if lane.state.as_str() != "running" || lane_host != host {
            continue;
        }
        let Some(folder) = lane.project.as_deref() else {
            continue;
        };
        let Some(project) = shape::project_of(projects, folder) else {
            continue;
        };
        *counts.entry(project.key.as_str()).or_default() += 1;
    }
    let mut on: Vec<On> = counts
        .into_iter()
        .map(|(project, agents)| On {
            project: project.to_owned(),
            agents,
        })
        .collect();
    on.sort_by_key(|on| Reverse(on.agents));
    on
}
