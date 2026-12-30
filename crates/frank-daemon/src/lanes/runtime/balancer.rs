//! The balancer loop: one sample per machine in its balance state file, the hold a busy machine
//! gets, and a new look at queued work when a machine gains room. It never moves running work.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::{Duration, Instant};

use frank_loadbalance::local::{gate_capacity, load_average};
use frank_loadbalance::memory::builds_on;
use frank_loadbalance::state::{self, Change, Marks, Sample, record_sample};
use frank_machine::machine::Sampler;
use frank_panel_wire::HostInfo;
use frank_settings::balance::{InferenceServer, ModelServersSettings};
use frank_settings::build::BuildSettings;
use frank_settings::devices::{LOCAL_ID, roster};
use frank_settings::panel::PanelSettings;
use frank_settings::remote::{LOCAL, Machine, MachinesSettings};

use super::LaneRuntime;
use super::remote::{balance_state_dir, now_secs};
use crate::ssh_polls::SshLimits;

/// How many sample intervals a hold lasts without renewal: it outlives a few missed samples, but
/// not a stopped daemon.
const HOLD_SAMPLES: u64 = 4;

/// What the loop keeps between turns.
#[derive(Default)]
struct Balancer {
    /// The end of the last poll of each peer that was saved, so one answer is recorded once.
    recorded: BTreeMap<String, u64>,
    /// This machine's sampler, away while a turn reads it off the daemon thread.
    sampler: Option<Sampler>,
    /// The inference rows from the last live generation that was read, reused when a later read
    /// fails so live edits are not replaced by the startup settings.
    last_inference: Option<BTreeMap<String, BTreeMap<String, InferenceServer>>>,
}

impl LaneRuntime {
    /// Sample every machine now, then every `balance.sampleSecs`, for the life of the daemon. 0
    /// turns the sampling off until the setting changes.
    pub fn spawn_balancer(self: &Rc<Self>) {
        let runtime = Rc::clone(self);
        crate::slow_step::spawn_named("balancer_sample_loop", async move {
            let mut balancer = Balancer::default();
            while !runtime.is_stopping() {
                let settings = runtime.settings().get::<ModelServersSettings>();
                let (sample_secs, high, low) = (
                    settings.sample_secs,
                    settings.hold_high_load_per_core,
                    settings.hold_low_load_per_core,
                );
                let every = if sample_secs == 0 {
                    ModelServersSettings::default().sample_secs
                } else {
                    let marks = Marks {
                        high,
                        low,
                        hold_secs: HOLD_SAMPLES.saturating_mul(sample_secs),
                    };
                    balancer
                        .turn(&runtime, marks, Duration::from_secs(sample_secs))
                        .await;
                    sample_secs
                };
                tokio::time::sleep(Duration::from_secs(every)).await;
            }
        });
    }
}

impl Balancer {
    /// Starts the peer polls due every `every`, records this machine and every poll that ended since it was last
    /// recorded, and looks at queued work again when any machine gained room.
    async fn turn(&mut self, runtime: &Rc<LaneRuntime>, marks: Marks, every: Duration) {
        let settings = runtime.settings();
        let machines = settings.get::<MachinesSettings>().list();
        let limits = SshLimits::from_settings(settings);
        let now = Instant::now();

        let startup_balance = settings.get::<ModelServersSettings>();
        let sample_secs = startup_balance.sample_secs;
        let live = runtime.live_generation().await;
        let inference_by_machine = match &live {
            Ok(generation) => {
                let balance = generation.settings().get::<ModelServersSettings>();
                let by_machine = inference_by_machine(balance.inference());
                self.last_inference = Some(by_machine.clone());
                by_machine
            }
            Err(error) => {
                eprintln!("frank-daemon: balancer: live generation: {error}");
                match &self.last_inference {
                    Some(last) => last.clone(),
                    None => inference_by_machine(startup_balance.inference()),
                }
            }
        };
        let ssh_hosts: BTreeMap<String, String> = machines
            .iter()
            .map(|machine| (machine.name.clone(), machine.ssh.clone()))
            .collect();

        let build = settings.get::<BuildSettings>();
        // An unanswered poll records nothing: the last sample keeps its time and a hold runs out.
        let peers: Vec<(Machine, u64, HostInfo, u32, u32)> = machines
            .into_iter()
            .filter_map(|machine| {
                let sample = runtime.ssh_polls.read(&machine.ssh, now, every, limits)?;
                let at_unix = sample.finished_ms / 1000;
                if self.recorded.get(&machine.name) == Some(&at_unix) {
                    return None;
                }
                let host = sample.result.as_ref().ok()?.clone();
                let lanes = u32::try_from(runtime.running_on(&machine.name)).unwrap_or(u32::MAX);
                let slots_total = build.remote.slots_on(Some(&machine));
                Some((machine, at_unix, host, lanes, slots_total))
            })
            .collect();
        let stamps: BTreeMap<String, u64> = peers
            .iter()
            .map(|(machine, at_unix, ..)| (machine.name.clone(), *at_unix))
            .collect();

        let local_lanes = u32::try_from(runtime.local_running_on(None)).unwrap_or(u32::MAX);
        let local_slots = roster(settings, runtime.agent_dir()).ok().and_then(|roster| {
            let local = roster.devices().iter().find(|device| device.id == LOCAL_ID)?;
            Some(gate_capacity(local.slots))
        });
        let panel = settings.get::<PanelSettings>();
        let sampler = self.sampler.take();
        let nvidia_smi = panel.nvidia_smi.clone();
        let process_every = Duration::from_secs(panel.process_poll_secs);
        let slot_dir = runtime.slot_dir();
        let queue_dir: Option<PathBuf> = runtime.slot_queue_dir();
        let balance_dir = balance_state_dir(runtime.agent_dir());

        let done = tokio::task::spawn_blocking(move || {
            // The one build queue is on this Mac and all machines share it.
            let queue_depth = queue_dir.map(|dir| {
                u32::try_from(crate::feed_queue::build_slot_waiting(&dir)).unwrap_or(u32::MAX)
            });
            let mut sampler = sampler.unwrap_or_else(|| Sampler::new(nvidia_smi, process_every));
            let (_, host) = sampler.sample_both();
            let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
            let mut readings = vec![(
                LOCAL.to_owned(),
                Sample {
                    at_unix: now_secs(),
                    cpu_percent: host.cpu_percent,
                    load_per_core: load_average().map(|load| load / cores as f64),
                    mem_used: mem_used(&host),
                    slots_used: slot_dir.as_deref().map(|dir| builds_on(dir, None)),
                    slots_total: local_slots,
                    queue_depth,
                    lanes: Some(local_lanes),
                },
            )];
            for (machine, at_unix, host, lanes, slots_total) in peers {
                // The builds `tools/build-slot.sh` runs there from this Mac's pool, under the
                // machine's ssh name or its row name.
                let slots_used = slot_dir.as_deref().map(|dir| {
                    let by_name = if machine.name == machine.ssh {
                        0
                    } else {
                        builds_on(dir, Some(&machine.name))
                    };
                    builds_on(dir, Some(&machine.ssh)).saturating_add(by_name)
                });
                let sample = Sample {
                    at_unix,
                    cpu_percent: host.cpu_percent,
                    load_per_core: host
                        .load_one
                        .zip(host.cores.filter(|cores| *cores > 0))
                        .map(|(load, cores)| load / f64::from(cores)),
                    mem_used: mem_used(&host),
                    slots_used,
                    slots_total: Some(slots_total),
                    queue_depth,
                    lanes: Some(lanes),
                };
                readings.push((machine.name, sample));
            }
            let changes = record(&balance_dir, readings, marks);
            reconcile_inference(
                &balance_dir,
                &inference_by_machine,
                &ssh_hosts,
                limits,
                sample_secs,
            );
            (sampler, changes)
        })
        .await;
        let changes = match done {
            Ok((sampler, changes)) => {
                self.sampler = Some(sampler);
                changes
            }
            Err(error) => {
                eprintln!("frank-daemon: balancer: turn did not finish: {error}");
                return;
            }
        };
        for (machine, _) in &changes {
            if let Some(at_unix) = stamps.get(machine) {
                self.recorded.insert(machine.clone(), *at_unix);
            }
        }
        if changes.iter().any(|(_, change)| change.gained_room) {
            // The top-up keeps its own launch gates.
            super::super::refill::spawn_top_up(runtime);
        }
    }
}

fn inference_by_machine(
    rows: &BTreeMap<String, InferenceServer>,
) -> BTreeMap<String, BTreeMap<String, InferenceServer>> {
    let mut by_machine: BTreeMap<String, BTreeMap<String, InferenceServer>> = BTreeMap::new();
    for (name, row) in rows {
        let machine_id = if row.machine == LOCAL {
            LOCAL.to_owned()
        } else {
            row.machine.clone()
        };
        by_machine
            .entry(machine_id)
            .or_default()
            .insert(name.clone(), row.clone());
    }
    by_machine
}

/// Renews `inference:<row>` shrink claims for inference processes running now, releases the
/// claims of processes that are not running or whose row is no longer configured on the machine,
/// and leaves every non-`inference:` holder, every manual claim without an expiry, and every
/// machine with no rows untouched.
fn reconcile_inference(
    dir: &Path,
    by_machine: &BTreeMap<String, BTreeMap<String, InferenceServer>>,
    ssh_hosts: &BTreeMap<String, String>,
    limits: SshLimits,
    sample_secs: u64,
) {
    let now = now_secs();
    for (machine_id, rows) in by_machine {
        if rows.is_empty() {
            continue;
        }
        let active = if machine_id == LOCAL {
            local_running_processes()
        } else {
            let Some(ssh) = ssh_hosts.get(machine_id) else {
                eprintln!(
                    "frank-daemon: balancer: inference: machine {machine_id} has no [machines] row"
                );
                continue;
            };
            match remote_running_processes(ssh, limits) {
                Ok(active) => active,
                Err(error) => {
                    eprintln!("frank-daemon: balancer: inference: {machine_id}: {error}");
                    continue;
                }
            }
        };
        if let Err(error) = state::edit(dir, machine_id, |held| {
            let mut releases: BTreeSet<String> = BTreeSet::new();
            for claim in &held.claims {
                if claim.expires_unix.is_some()
                    && let Some(row_name) = claim.holder.strip_prefix("inference:")
                    && !rows.contains_key(row_name)
                {
                    releases.insert(claim.holder.clone());
                }
            }
            for (row_name, row) in rows {
                let holder = format!("inference:{row_name}");
                if active.contains(&row.process) {
                    if let Some(existing) =
                        held.claims.iter_mut().find(|claim| claim.holder == holder)
                    {
                        if existing.expires_unix.is_none() {
                            continue;
                        }
                        *existing = state::Claim {
                            holder,
                            cpu: row.cpu_reserve,
                            ram_gb: row.ram_gb,
                            gpu: String::new(),
                            lane_slots: Some(row.lane_slots),
                            build_slots: Some(row.build_slots),
                            build_nice: Some(row.build_nice),
                            expires_unix: Some(
                                now.saturating_add(HOLD_SAMPLES.saturating_mul(sample_secs)),
                            ),
                        };
                    } else {
                        held.claims.push(state::Claim {
                            holder,
                            cpu: row.cpu_reserve,
                            ram_gb: row.ram_gb,
                            gpu: String::new(),
                            lane_slots: Some(row.lane_slots),
                            build_slots: Some(row.build_slots),
                            build_nice: Some(row.build_nice),
                            expires_unix: Some(
                                now.saturating_add(HOLD_SAMPLES.saturating_mul(sample_secs)),
                            ),
                        });
                    }
                } else if held
                    .claims
                    .iter()
                    .any(|claim| claim.holder == holder && claim.expires_unix.is_some())
                {
                    releases.insert(holder);
                }
            }
            held.claims
                .retain(|claim| !releases.contains(&claim.holder));
        }) {
            eprintln!("frank-daemon: balancer: {machine_id} inference claims: {error}");
        }
    }
}

/// Process names as one path or name per line: on Linux the `ps` `comm` and `exe` columns (plus
/// argv[0] from `/proc/<pid>/cmdline` where an exe column is `-` or unreadable, and a per-pid
/// `readlink` fallback when `ps` has no `exe` column); elsewhere `ps -eo comm=` (macOS reports
/// the full executable path there).
const PROCESS_NAMES_SCRIPT: &str = r#"if [ -d /proc ]; then
  ps -eo comm=
  exe=$(ps -eo exe= 2>/dev/null) || exe=
  if [ -n "$exe" ]; then
    printf '%s\n' "$exe"
    pids=$(ps -eo pid=,exe= --no-headers | awk '$NF == "-" { print $1 }')
    for p in $pids; do
      l=
      IFS= read -r l < "/proc/$p/cmdline" 2>/dev/null
      if [ -n "$l" ]; then
        a=$(tr '\0' '\n' < "/proc/$p/cmdline" 2>/dev/null | head -n 1)
        [ -n "$a" ] && printf '%s\n' "$a"
      fi
    done
  else
    for p in /proc/[0-9]*; do
      [ -d "$p" ] || continue
      e=$(readlink "$p/exe" 2>/dev/null) || e=
      if [ -n "$e" ]; then
        printf '%s\n' "$e"
      else
        l=
        IFS= read -r l < "$p/cmdline" 2>/dev/null
        if [ -n "$l" ]; then
          a=$(tr '\0' '\n' < "$p/cmdline" 2>/dev/null | head -n 1)
          [ -n "$a" ] && printf '%s\n' "$a"
        fi
      fi
    done
  fi
else
  ps -eo comm=
fi"#;

/// The process basenames `PROCESS_NAMES_SCRIPT` reports locally.
fn local_running_processes() -> BTreeSet<String> {
    match Command::new("sh")
        .args(["-c", PROCESS_NAMES_SCRIPT])
        .output()
    {
        Ok(output) if output.status.success() => {
            process_basenames(&String::from_utf8_lossy(&output.stdout))
        }
        Ok(output) => {
            eprintln!(
                "frank-daemon: balancer: process listing exited with {}",
                output.status
            );
            BTreeSet::new()
        }
        Err(error) => {
            eprintln!("frank-daemon: balancer: process listing did not run: {error}");
            BTreeSet::new()
        }
    }
}

/// The process basenames `PROCESS_NAMES_SCRIPT` over ssh reports on `ssh`.
fn remote_running_processes(ssh: &str, limits: SshLimits) -> Result<BTreeSet<String>, String> {
    let out = frank_machine::machine::remote::poll_script(
        ssh,
        PROCESS_NAMES_SCRIPT,
        limits.timeout,
        limits.connect_timeout_secs,
        limits.stderr_cap,
    )?;
    Ok(process_basenames(&out))
}

fn process_basenames(out: &str) -> BTreeSet<String> {
    out.lines()
        .filter_map(|line| {
            let name = line.trim();
            let name = name.strip_suffix(" (deleted)").unwrap_or(name);
            let base = name.rsplit('/').next().unwrap_or(name);
            (!base.is_empty() && base != "-").then(|| base.to_owned())
        })
        .collect()
}

/// The share of RAM in use, 0 to 1.
fn mem_used(host: &HostInfo) -> Option<f64> {
    let total = host.ram_total_bytes.filter(|total| *total > 0)?;
    Some(host.ram_used_bytes? as f64 / total as f64)
}

/// Saves each machine's sample under `dir`, logs each transition and returns what changed for every
/// machine that was saved. A file that fails is logged and does not stop the others.
fn record(dir: &Path, readings: Vec<(String, Sample)>, marks: Marks) -> Vec<(String, Change)> {
    let mut changes = Vec::with_capacity(readings.len());
    for (machine, sample) in readings {
        let load = sample.load_per_core;
        let change = match record_sample(dir, &machine, sample, marks) {
            Ok(change) => change,
            Err(error) => {
                eprintln!("frank-daemon: balancer: {machine}: {error}");
                continue;
            }
        };
        if change.held
            && let Some(load) = load
        {
            eprintln!(
                "frank-daemon: balancer: holds {machine}: load {load:.2} per core at or above {:.2}",
                marks.high
            );
        }
        if change.released {
            match load {
                Some(load) if load < marks.low => eprintln!(
                    "frank-daemon: balancer: releases {machine}: load {load:.2} per core below {:.2}",
                    marks.low
                ),
                Some(load) => eprintln!(
                    "frank-daemon: balancer: releases {machine}: its hold ran out, load {load:.2} per core"
                ),
                None => eprintln!(
                    "frank-daemon: balancer: releases {machine}: its hold ran out, no load reading"
                ),
            }
        }
        if change.gained_room {
            eprintln!("frank-daemon: balancer: {machine} has room, looking at queued work again");
        }
        changes.push((machine, change));
    }
    changes
}
