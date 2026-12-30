//! The device block of the panel document: the local machine and each configured ssh host, each
//! sampled on its own schedule. A row keeps its last good reading, so a host that drops out still
//! shows the numbers it had, while `reachable` and `error` say what is wrong now.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use frank_loadbalance::local::gate_occupancy;
use frank_machine::machine::Sampler;
use frank_rpc::daemon::{DeviceConfig, GateConfig};
use frank_types::now_ms;
use frank_panel_wire::{DeviceInfo, DeviceTransport, HostInfo, MachineInfo};
use tokio::sync::mpsc;

use crate::ssh_polls::{Sample, SshLimits, SshPolls};

/// The fastest a poll repeats, whatever the setting says.
const MIN_POLL_MS: u64 = 250;

/// The network receive rates a row keeps for its sparkline: the newest 16 samples.
const NET_HISTORY_LEN: usize = 16;

/// How long a row keeps its CPU readings: two minutes.
const CPU_HISTORY_MS: u64 = 120_000;

#[derive(Default)]
struct Status {
    host: Option<HostInfo>,
    /// Receive rates in bytes per second, oldest first, bounded by `NET_HISTORY_LEN`.
    net_rx_history: VecDeque<f64>,
    /// CPU percent readings with the time each finished, oldest first, spanning at most `CPU_HISTORY_MS`.
    cpu_history: VecDeque<(u64, f64)>,
    reachable: bool,
    error: Option<String>,
    last_success_ms: Option<u64>,
    latency_ms: Option<u64>,
    started: Option<Instant>,
    busy: bool,
}

struct Remote {
    host: String,
    status: Status,
    /// The sample the row last took in, so each one is taken in once.
    taken: Option<Arc<Sample>>,
}

struct Done {
    sampler: Box<Sampler>,
    machine: MachineInfo,
    host: HostInfo,
    finished_ms: u64,
}

/// Owns the local sampler and the ssh hosts' rows. Each source has at most one poll in flight, and a
/// poll runs off the daemon thread so its event loop never waits on a host or on `ps`. The ssh polls
/// are the daemon's shared ones ([`SshPolls`]).
pub struct DevicePoller {
    interval: Duration,
    ssh_limits: SshLimits,
    ssh: SshPolls,
    local_name: String,
    local: Status,
    sampler: Option<Sampler>,
    machine: Option<MachineInfo>,
    gate: Option<GateConfig>,
    remotes: Vec<Remote>,
    done_tx: mpsc::UnboundedSender<Done>,
    done_rx: mpsc::UnboundedReceiver<Done>,
}

impl DevicePoller {
    pub(crate) fn new(config: &DeviceConfig, ssh: SshPolls) -> Self {
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        Self {
            interval: Duration::from_millis(config.poll_ms).max(Duration::from_millis(MIN_POLL_MS)),
            ssh_limits: SshLimits {
                timeout: Duration::from_millis(config.ssh_timeout_ms),
                connect_timeout_secs: config.ssh_connect_timeout_secs,
                stderr_cap: config.ssh_stderr_bytes,
            },
            ssh,
            local_name: if config.machine_name.is_empty() {
                "local".to_owned()
            } else {
                config.machine_name.clone()
            },
            local: Status::default(),
            sampler: Some(Sampler::new(
                config.nvidia_smi.clone(),
                std::time::Duration::from_secs(config.process_poll_secs),
            )),
            machine: None,
            gate: config.gate.clone(),
            remotes: config
                .hosts
                .iter()
                .map(|host| Remote {
                    host: host.clone(),
                    status: Status::default(),
                    taken: None,
                })
                .collect(),
            done_tx,
            done_rx,
        }
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Takes in every poll that has finished. It starts none.
    pub fn drain(&mut self) {
        while let Ok(done) = self.done_rx.try_recv() {
            self.absorb(done);
        }
        for remote in &mut self.remotes {
            if let Some(sample) = self.ssh.last(&remote.host) {
                remote.take_in(sample);
            }
        }
    }

    /// Takes in finished polls, then starts each source that is due. Called from the daemon's
    /// tick, so a source is never sampled while no panel is listening.
    pub fn poll(&mut self, now: Instant, walk_processes: bool) {
        self.drain();
        if due(&self.local, now, self.interval) {
            self.start_local(now, walk_processes);
        }
        for remote in &self.remotes {
            self.ssh
                .read(&remote.host, now, self.interval, self.ssh_limits);
        }
    }

    /// The device rows in panel order: the local machine first, then the ssh hosts. `agents` is the
    /// live agent count, or `None` when the caller cannot count them.
    pub fn document(&self, agents: Option<u32>) -> Vec<DeviceInfo> {
        let mut local_host = with_history(&self.local);
        if let Some(host) = local_host.as_mut() {
            host.agents = agents;
        }
        let mut rows = vec![DeviceInfo {
            id: "local".to_owned(),
            name: self.local_name.clone(),
            transport: DeviceTransport::Local,
            reachable: true,
            error: None,
            last_success_ms: self.local.last_success_ms,
            latency_ms: None,
            host: local_host,
            lanes: None,
            machine_key: None,
            lane_slots_total: None,
            subtitle: None,
        }];
        rows.extend(self.remotes.iter().map(|remote| DeviceInfo {
            id: remote.host.clone(),
            name: remote.host.clone(),
            transport: DeviceTransport::Ssh,
            reachable: remote.status.reachable,
            error: remote.status.error.clone(),
            last_success_ms: remote.status.last_success_ms,
            latency_ms: remote.status.latency_ms,
            host: with_history(&remote.status),
            lanes: None,
            machine_key: None,
            lane_slots_total: None,
            subtitle: None,
        }));
        rows
    }

    /// The Machine tab's figures from the same reading as the local row, or `None` before the
    /// first sample lands.
    pub fn machine(&self) -> Option<MachineInfo> {
        self.machine.clone()
    }

    fn start_local(&mut self, now: Instant, walk_processes: bool) {
        let Some(mut sampler) = self.sampler.take() else {
            return;
        };
        sampler.set_process_walk(walk_processes);
        self.local.busy = true;
        self.local.started = Some(now);
        let tx = self.done_tx.clone();
        let gate = self.gate.clone();
        tokio::task::spawn_blocking(move || {
            let (machine, mut host) = sampler.sample_both();
            if let Some(gate) = gate {
                host.gate_slots_total = Some(gate.slots);
                host.gate_slots_used = Some(gate_occupancy(&gate.slot_dir));
            }
            let _ = tx.send(Done {
                sampler: Box::new(sampler),
                machine,
                host,
                finished_ms: now_ms(),
            });
        });
    }

    fn absorb(&mut self, done: Done) {
        let Done {
            sampler,
            machine,
            host,
            finished_ms,
        } = done;
        self.sampler = Some(*sampler);
        self.local.busy = false;
        self.local.reachable = true;
        self.local.error = None;
        push_rate(&mut self.local.net_rx_history, host.net_rx_bytes_per_sec);
        push_cpu(&mut self.local.cpu_history, finished_ms, host.cpu_percent);
        self.local.host = Some(host);
        self.machine = Some(machine);
        self.local.last_success_ms = Some(finished_ms);
    }
}

impl Remote {
    /// Puts `sample` on the row, unless the row already has it.
    fn take_in(&mut self, sample: Arc<Sample>) {
        if self.taken.as_ref().is_some_and(|taken| Arc::ptr_eq(taken, &sample)) {
            return;
        }
        let status = &mut self.status;
        status.latency_ms = Some(sample.latency.as_millis() as u64);
        match &sample.result {
            Ok(host) => {
                push_rate(&mut status.net_rx_history, host.net_rx_bytes_per_sec);
                push_cpu(&mut status.cpu_history, sample.finished_ms, host.cpu_percent);
                status.host = Some(host.clone());
                status.reachable = true;
                status.error = None;
                status.last_success_ms = Some(sample.finished_ms);
            }
            Err(error) => {
                status.reachable = false;
                status.error = Some(error.clone());
            }
        }
        self.taken = Some(sample);
    }
}

/// Keeps the newest `NET_HISTORY_LEN` rates. A sample with no rate, such as the first one, adds nothing.
fn push_rate(history: &mut VecDeque<f64>, rate: Option<f64>) {
    let Some(rate) = rate else {
        return;
    };
    if history.len() == NET_HISTORY_LEN {
        history.pop_front();
    }
    history.push_back(rate);
}

/// Keeps the CPU readings of the last `CPU_HISTORY_MS`. A sample with no reading adds nothing.
fn push_cpu(history: &mut VecDeque<(u64, f64)>, finished_ms: u64, percent: Option<f64>) {
    let Some(percent) = percent else {
        return;
    };
    history.push_back((finished_ms, percent));
    let oldest = finished_ms.saturating_sub(CPU_HISTORY_MS);
    while history.front().is_some_and(|&(at, _)| at < oldest) {
        history.pop_front();
    }
}

/// The row's host with its receive and CPU histories copied in, oldest first.
fn with_history(status: &Status) -> Option<HostInfo> {
    let mut host = status.host.clone()?;
    host.net_rx_history = status.net_rx_history.iter().copied().collect();
    host.cpu_history = status.cpu_history.iter().map(|&(_, percent)| percent).collect();
    Some(host)
}

fn due(status: &Status, now: Instant, interval: Duration) -> bool {
    !status.busy
        && status
            .started
            .is_none_or(|at| now.duration_since(at) >= interval)
}
