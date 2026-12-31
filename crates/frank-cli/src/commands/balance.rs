//! `frank balance`: `probe` (one ssh probe that prints the answer tools/build-slot.sh's
//! `balance_probe` reads for DEST), `place` (build-slot.sh's pure placement decision), `disk`
//! (build-slot.sh's pure disk decision), `admit` (build-slot.sh's memory booking and admission,
//! and its memory queue with `--wait`), `release` (a finished claim's peak and its wait.log row,
//! or the state claims a holder holds), and `pause`, `drain`, `resume` and `shrink`, which read
//! and write the per-machine balance state under `<agent_dir>/data/balance`. The probe reads that
//! state here, for the `[machines.<name>]` row whose `ssh` destination is DEST, and carries it to
//! the host in the probe script. `probe`, `place` and `disk` are read-only; none dials the daemon.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use frank_loadbalance::local::{gate_occupancy, load_average};
use frank_loadbalance::memory;
use frank_loadbalance::place::{
    AltCandidate, PlaceInput, PlaceRequest, PoolMachine, PoolProbe, RouteFacts,
};
use frank_loadbalance::rank::LaneCandidate;
use frank_loadbalance::state::{Claim, MachineState};
use frank_machine::machine::{remote, Sampler, GPU_QUERY};
use frank_rpc::peers::PeerLoad;
use frank_runtime::runtime::setup::Setup;
use frank_settings::build::BuildSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::panel::PanelSettings;
use frank_settings::Settings;
use clap::Subcommand;
use frank_settings::remote::{MachinesSettings, RemoteSettings, LOCAL};
use frank_update::build_cmd::RemotePlan;
use serde_json::json;

use super::balance_disk::{disk, DiskArgs};
use super::balance_slot::{
    append_wait_row, clear_waiters, now_ns, own_slot, release_peak, sleep_poll,
};
use super::balance_time::{for_secs, now_secs};
use super::exit_code;
/// Subcommands of `frank balance`.
#[derive(Debug, Subcommand)]
pub enum BalanceCmd {
    #[command(about = frank_loadbalance::verbs::PROBE_ABOUT)]
    Probe {
        /// The ssh destination, passed to ssh as written.
        #[arg(long, value_name = "DEST")]
        host: String,
    },
    #[command(about = frank_loadbalance::verbs::PLACE_ABOUT)]
    Place {
        #[command(flatten)]
        args: PlaceArgs,
    },
    #[command(about = frank_loadbalance::verbs::DISK_ABOUT)]
    Disk {
        #[command(flatten)]
        args: DiskArgs,
    },
    #[command(about = frank_loadbalance::verbs::PAUSE_ABOUT)]
    Pause {
        /// The machine name, as in `[machines.<name>]`.
        machine: String,
        /// Hold new builds on MACHINE.
        #[arg(long)]
        builds: bool,
        /// Hold new lanes on MACHINE.
        #[arg(long)]
        lanes: bool,
        /// Lift the pause after this duration: `Nh` hours or `Nm` minutes.
        #[arg(long = "for", value_name = "DURATION")]
        for_dur: Option<String>,
    },
    #[command(about = frank_loadbalance::verbs::DRAIN_ABOUT)]
    Drain {
        /// The machine name, as in `[machines.<name>]`.
        machine: String,
        /// Why MACHINE is draining.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
    #[command(about = frank_loadbalance::verbs::SHRINK_ABOUT)]
    Shrink {
        /// The machine name, as in `[machines.<name>]`.
        machine: String,
        /// Cores the holder keeps.
        #[arg(long, value_name = "N")]
        cpu: u32,
        /// GiB of memory the holder keeps.
        #[arg(long, value_name = "GB")]
        ram: u32,
        /// The GPU the holder keeps; `all` for every GPU.
        #[arg(long, value_name = "GPU", default_value = "all")]
        gpu: String,
        /// The holder name the share is kept for.
        #[arg(long, value_name = "NAME")]
        holder: String,
        /// Print the claim and the state it would leave, without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
    #[command(about = frank_loadbalance::verbs::RELEASE_ABOUT)]
    Release {
        #[command(flatten)]
        args: ReleaseArgs,
    },
    /// Print a machine's effective lane and build slot caps and build nice as `key=value` lines.
    Caps {
        /// The machine name, ssh destination, or `local`.
        #[arg(long, value_name = "NAME")]
        machine: String,
    },
    /// Print build-slot.sh's memory booking and admission as `key=value` lines, together with
    /// `build_slots=` and `build_nice=` for `--host`, and with `--wait` queue for memory as the
    /// memory queue does.
    Admit {
        #[command(flatten)]
        args: AdmitArgs,
    },
    #[command(about = frank_loadbalance::verbs::RESUME_ABOUT)]
    Resume {
        /// The machine name, as in `[machines.<name>]`.
        machine: String,
    },
}

/// Runs one `frank balance` verb: `probe`, `place`, `disk`, `pause`, `drain`, `shrink`, `release`,
/// `admit`, `caps` or `resume`. A probe ssh failure prints nothing and exits 0, as the build-slot
/// probe did.
pub(crate) fn run(cmd: &BalanceCmd, trust_override: Option<bool>) -> ExitCode {
    match cmd {
        BalanceCmd::Probe { host } => exit_code(probe(host, trust_override)),
        BalanceCmd::Place { args } => exit_code(place(args, trust_override)),
        BalanceCmd::Disk { args } => exit_code(disk(args)),
        BalanceCmd::Pause {
            machine,
            builds,
            lanes,
            for_dur,
        } => exit_code(pause(machine, *builds, *lanes, for_dur.as_deref(), trust_override)),
        BalanceCmd::Drain { machine, reason } => {
            exit_code(drain(machine, reason.as_deref(), trust_override))
        }
        BalanceCmd::Shrink {
            machine,
            cpu,
            ram,
            gpu,
            holder,
            dry_run,
        } => exit_code(shrink(
            machine,
            *cpu,
            *ram,
            gpu,
            holder,
            *dry_run,
            trust_override,
        )),
        BalanceCmd::Caps { machine } => exit_code(caps(machine, trust_override)),
        BalanceCmd::Admit { args } => admit(args, trust_override),
        BalanceCmd::Release { args } => exit_code(release(args, trust_override)),
        BalanceCmd::Resume { machine } => exit_code(resume(machine, trust_override)),
    }
}

/// The flags of `frank balance place`: the routed command and target for route mode, the figures
/// build-slot.sh's placement reads for figures mode, or with `--class lane` the machine ranking
/// for a lane placement.
#[derive(Debug, clap::Args)]
pub struct PlaceArgs {
    /// Placement class: `lane` ranks the machines for a lane instead of the build-slot figures.
    #[arg(long, value_name = "CLASS", value_parser = ["lane"])]
    pub class: Option<String>,
    /// Print the ranking without placing anything (`--dry-run`); requires `--class`.
    #[arg(long, requires = "class")]
    pub dry_run: bool,
    /// Print the ranking as one JSON object; requires `--class`.
    #[arg(long, requires = "class")]
    pub json: bool,
    /// The job's command key, as build-slot.sh sets it (`cargo_build`, `cargo_run`, ...).
    #[arg(long, value_name = "CMD", conflicts_with = "class")]
    pub cmd: Option<String>,
    /// The cargo target triple the job names; picks the route machine for it.
    #[arg(long, value_name = "TRIPLE", conflicts_with = "class")]
    pub target: Option<String>,
    /// The build slot directory whose live claims count as busy; the configured one by default.
    #[arg(long, value_name = "PATH", conflicts_with = "class")]
    pub slot_dir: Option<PathBuf>,
    /// A slot directory not counted as busy: the caller's own claim.
    #[arg(long, value_name = "PATH", conflicts_with = "class")]
    pub own_slot: Option<PathBuf>,
    /// A machine to drop from the pool; repeatable.
    #[arg(long, value_name = "NAME", conflicts_with = "class")]
    pub exclude: Vec<String>,
    /// The `BUILD_REMOTE` environment value: `0` keeps one command on this Mac.
    #[arg(long, value_name = "0|1", value_parser = ["0", "1"], conflicts_with = "class")]
    pub build_remote: Option<String>,
    /// Holder name; a `land-*` holder never lands on this Mac.
    #[arg(long, value_name = "NAME")]
    pub holder: Option<String>,
    /// The route host's name.
    #[arg(long, value_name = "HOST")]
    pub route_host: Option<String>,
    /// Live claims on the route host.
    #[arg(long, value_name = "N")]
    pub route_busy: Option<u64>,
    /// Job slots on the route host.
    #[arg(long, value_name = "N")]
    pub route_slots: Option<u64>,
    /// Route load per core, as build-slot's probe prints it.
    #[arg(long, value_name = "LOAD")]
    pub route_load: Option<String>,
    /// Route free memory in kB.
    #[arg(long, value_name = "KB")]
    pub route_avail_kb: Option<u64>,
    /// The value bash uses as `cur_l` for the alt skip text (route load in the placement).
    #[arg(long, value_name = "LOAD")]
    pub route_cur_load: Option<String>,
    /// The darwin second machine's host (`routeDarwin`); absent means no alt host.
    #[arg(long, value_name = "HOST")]
    pub alt_host: Option<String>,
    /// Live claims on the alt host.
    #[arg(long, value_name = "N")]
    pub alt_busy: Option<u64>,
    /// Job slots on the alt host.
    #[arg(long, value_name = "N")]
    pub alt_slots: Option<u64>,
    /// Alt host load per core.
    #[arg(long, value_name = "LOAD")]
    pub alt_load: Option<String>,
    /// Alt host free memory in kB.
    #[arg(long, value_name = "KB")]
    pub alt_avail_kb: Option<u64>,
    /// Whether this Mac is a placement candidate: `0` or `1`.
    #[arg(long, value_name = "0|1", value_parser = ["0", "1"])]
    pub mac_ok: Option<String>,
    /// Live local claims on this Mac.
    #[arg(long, value_name = "N")]
    pub mac_busy: Option<u64>,
    /// Job slots on this Mac.
    #[arg(long, value_name = "N")]
    pub mac_slots: Option<u64>,
    /// This Mac's load per core.
    #[arg(long, value_name = "LOAD")]
    pub mac_load: Option<String>,
    /// This Mac's free memory in kB.
    #[arg(long, value_name = "KB")]
    pub mac_avail_kb: Option<u64>,
    /// The Mac gate's skip text passed to the figures placement (a historical input kept for
    /// parity); empty means the gate passed.
    #[arg(long, value_name = "TEXT")]
    pub mac_gate_skip: Option<String>,
    /// The value of `BUILD_REMOTE_OVERFLOW_LOAD_PER_CORE`.
    #[arg(long, value_name = "LOAD")]
    pub overflow_load_per_core: Option<String>,
}

/// Runs `frank balance place`: prints the machine of `--cmd` (`machine=`, `platform=`, `host=`,
/// `target=`, `why=`, and `room=` when the build pool was ranked), or with figure flags the figures placement (five rows plus
/// `why=`), or the `--class lane` machine ranking (`--dry-run --class lane --json` for one JSON
/// object).
fn place(args: &PlaceArgs, trust_override: Option<bool>) -> Result<(), String> {
    if args.class.is_some() {
        return lane_dry_run(args, trust_override);
    }
    let figures = if has_figure_flags(args) {
        Some(place_input(args)?)
    } else {
        None
    };
    let cmd = match (&args.cmd, &figures) {
        // `cargo build ...` and build-slot.sh's `cargo_build` name the same command.
        (Some(cmd), _) => cmd.split_whitespace().take(2).collect::<Vec<_>>().join("_"),
        (None, Some(_)) => String::new(),
        (None, None) => return Err("--cmd is required".to_owned()),
    };
    let cmd_line = args.cmd.clone().unwrap_or_default();
    let cwd = std::env::current_dir().map_err(|error| format!("{error:#}"))?;
    let setup = Setup::load_quiet_in(cwd, trust_override).map_err(|error| format!("{error:#}"))?;
    let route = route_facts(args, &setup);
    let request = PlaceRequest {
        cmd,
        cmd_line,
        target: args.target.clone(),
        holder: args.holder.clone(),
        build_remote: args.build_remote.as_deref().map(|value| value == "1"),
        route,
        figures,
    };
    let placement = frank_loadbalance::place::place(&request);
    // A land-* claim is pinned to its machine and a run's binary is built for one, so neither is
    // ranked.
    let ranked = placement.why == "route"
        && args.cmd.is_some()
        && placement.row.is_none()
        && request.cmd != "cargo_run"
        && !args.holder.as_deref().is_some_and(|holder| holder.starts_with("land-"));
    if ranked {
        return place_pool(args, &setup, &request);
    }
    match &placement.row {
        Some(out) => {
            println!("placed={}", out.placed);
            println!("alt_free_win={}", u8::from(out.alt_free_win));
            println!("alt_skip={}", out.alt_skip);
            println!("mac_skip={}", out.mac_skip);
            println!("place_line={}", out.place_line);
        }
        None => {
            println!("machine={}", placement.machine);
            println!("platform={}", request.route.platform);
            println!("host={}", request.route.host.as_deref().unwrap_or(""));
            println!("target={}", request.target.as_deref().unwrap_or("none"));
        }
    }
    println!("why={}", placement.why);
    Ok(())
}

/// Whether any figure flag of the figures placement was given; absent means route mode.
fn has_figure_flags(args: &PlaceArgs) -> bool {
    args.route_host.is_some()
        || args.route_busy.is_some()
        || args.route_slots.is_some()
        || args.route_load.is_some()
        || args.route_avail_kb.is_some()
        || args.route_cur_load.is_some()
        || args.alt_host.is_some()
        || args.alt_busy.is_some()
        || args.alt_slots.is_some()
        || args.alt_load.is_some()
        || args.alt_avail_kb.is_some()
        || args.mac_ok.is_some()
        || args.mac_busy.is_some()
        || args.mac_slots.is_some()
        || args.mac_load.is_some()
        || args.mac_avail_kb.is_some()
        || args.mac_gate_skip.is_some()
        || args.overflow_load_per_core.is_some()
}

/// Probes the build pool (`build.remote.machines` and the route machine) in parallel, ranks it
/// with `rank_pool` and prints the pick.
fn place_pool(args: &PlaceArgs, setup: &Setup, request: &PlaceRequest) -> Result<(), String> {
    let settings = &setup.global_only.settings;
    let build = settings.get::<BuildSettings>();
    let remote = &build.remote;
    let peak_policy = memory::PeakPolicy::with_min_records(build.peak_min_records);
    let prober = Prober::new(setup);
    let route = &request.route;
    let mut names: Vec<&str> = remote.machines.iter().map(String::as_str).collect();
    if !names.contains(&route.machine.as_str()) {
        names.push(&route.machine);
    }
    names.retain(|name| !args.exclude.iter().any(|excluded| excluded == name));
    // A pool name with no `[machines.<name>]` row is its own ssh destination, as in build-slot.sh.
    let rows: Vec<(&str, &str, u32, u32)> = names
        .iter()
        .copied()
        .map(|name| {
            let row = prober.machines.iter().find(|machine| machine.name == name);
            (
                name,
                row.map_or(name, |machine| machine.ssh.as_str()),
                row.and_then(|machine| machine.build_slots).unwrap_or(remote.slots),
                row.and_then(|machine| machine.build_memory_max_gb).unwrap_or(remote.memory_max_gb),
            )
        })
        .collect();
    let builds_path = setup.agent_dir.join("data").join("builds.tsv");
    let history_kind = frank_loadbalance::rank::build_kind(&request.cmd_line);
    let (answers, history) = std::thread::scope(|scope| {
        let prober = &prober;
        let history_handle = match history_kind.filter(|_| names.len() >= 2) {
            Some(kind) => {
                let path = &builds_path;
                let names = &names;
                Some(scope.spawn(move || {
                    frank_loadbalance::rank::BuildHistory::load(path, names, kind)
                }))
            }
            None => None,
        };
        let probes: Vec<_> = rows
            .iter()
            // A machine whose ssh fails ranks as unreachable.
            .map(|&(_, host, ..)| scope.spawn(move || prober.answer(host).map(Result::ok)))
            .collect();
        let answers = probes
            .into_iter()
            .map(|probe| probe.join().map_err(|_| "a machine probe panicked".to_owned())?)
            .collect::<Result<Vec<_>, String>>();
        let history = history_handle.and_then(|handle| handle.join().ok().flatten());
        Ok::<_, String>((answers?, history))
    })?;
    let slot_dir = match &args.slot_dir {
        Some(dir) => dir.clone(),
        None => frank_settings::gate::slot_dir(settings, &setup.agent_dir)
            .map_err(|error| format!("{error:#}"))?,
    };
    let target = request.target.as_deref().unwrap_or("");
    // The cross build (`darwin_cross_kind` in build-slot.sh) is the one way Linux takes a Mac target.
    let cross = matches!(request.cmd.as_str(), "cargo_check" | "cargo_clippy");
    let test_class = memory::is_test_class(&request.cmd);
    let balance_dir = balance_state_dir(&setup.agent_dir);
    let machines = settings.get::<MachinesSettings>();
    let now = now_secs();
    // One claim's busy count, rank and reservation share `place.lock`, so two concurrent
    // `balance place` calls cannot both see the same free slot.
    let (machine, platform, host, why, room) = memory::with_dir_lock(&slot_dir, "place.lock", || {
        let claimed = live_remote_hosts(&slot_dir, args.own_slot.as_deref());
        let mut pool = Vec::with_capacity(rows.len());
        let mut places = Vec::with_capacity(rows.len());
        let mut picked_remote = None;
        for ((name, host, slots, cap), answer) in rows.iter().copied().zip(answers.iter()) {
            // Only the probe script's Linux branch prints `stat` records.
            let darwin = answer
                .as_deref()
                .map(|text| !text.lines().any(|line| line.starts_with("stat ")));
            let compatible = match darwin {
                Some(true) => target.is_empty() || target.contains("apple-darwin"),
                Some(false) => !target.contains("apple-darwin") || cross,
                None => true,
            };
            if !compatible {
                continue;
            }
            let platform = match darwin {
                Some(true) => "darwin",
                Some(false) => "linux",
                None if name == route.machine => &route.platform,
                None if name == remote.route_darwin => "darwin",
                None => "linux",
            };
            // A machine memory admission would refuse ranks after every admitting one.
            let refused = answer.as_deref().and_then(frame).and_then(|line| {
                memory::admit(
                    &slot_dir,
                    host,
                    args.holder.as_deref().unwrap_or(""),
                    &request.cmd,
                    &line,
                    route.host.as_deref(),
                    memory::cap_gib(
                        test_class,
                        f64::from(cap),
                        Some(f64::from(remote.test_memory_max_gb)),
                    ),
                    f64::from(remote.memory_reserve_gb),
                    &peak_policy,
                    args.own_slot.as_deref(),
                    None,
                )
                .err()
                .map(|refusal| refusal.why)
                .filter(|why| memory::memory_refusal(why))
            });
            let state_key = machines.host_id(host);
            let slots = match frank_loadbalance::state::load(
                &balance_dir,
                state_key.as_deref().unwrap_or(name),
            ) {
                Ok(state) => frank_loadbalance::state::effective_build_slots(slots, &state, now),
                Err(_) => slots,
            };
            pool.push(PoolMachine {
                name: name.to_owned(),
                refused,
                busy: claimed.iter().filter(|claim| *claim == host).count() as u32,
                slots: Some(slots),
                probe: answer.as_deref().map_or(PoolProbe::Unreachable, pool_probe),
            });
            places.push((platform, host));
        }
        let (machine, platform, host, why, room) = match frank_loadbalance::place::rank_pool(
            &pool,
            Some(remote.overflow_load_per_core),
            history.as_ref(),
        ) {
            Some(pick) => {
                let (platform, host) = places[pick.index];
                if !host.is_empty() && pool[pick.index].name != LOCAL {
                    picked_remote = Some(host);
                }
                (
                    pool[pick.index].name.as_str(),
                    platform,
                    host,
                    pick.why,
                    pick.room,
                )
            }
            None => (
                route.machine.as_str(),
                route.platform.as_str(),
                route.host.as_deref().unwrap_or(""),
                "route".to_owned(),
                false,
            ),
        };
        // The bash pid that holds the reservation, from BUILD_CLAIM_PID (an older frank ignores it).
        if let Some(pid) = std::env::var("BUILD_CLAIM_PID").ok().and_then(|pid| pid.parse::<u32>().ok()) {
            let place_dir = slot_dir.join("place");
            let path = place_dir.join(pid.to_string());
            match picked_remote {
                Some(host) => {
                    let _ = fs::create_dir_all(&place_dir);
                    let _ = fs::write(&path, format!("{host}\n"));
                }
                None => {
                    let _ = fs::remove_file(&path);
                }
            }
        }
        (
            machine.to_owned(),
            platform.to_owned(),
            host.to_owned(),
            why,
            room,
        )
    })
    .map_err(|error| format!("{}: {error}", slot_dir.join("place.lock").display()))?;
    println!("machine={machine}");
    println!("platform={platform}");
    println!("host={host}");
    println!("target={}", request.target.as_deref().unwrap_or("none"));
    println!("why={why}");
    println!("room={}", u8::from(room));
    Ok(())
}

/// What one probe answer says for the pool ranking.
fn pool_probe(answer: &str) -> PoolProbe {
    if frank_loadbalance::probe::parse(answer).paused {
        return PoolProbe::Paused;
    }
    let info = remote::host_info(answer, &mut remote::Prev::default());
    let load_per_core = info.as_ref().and_then(|info| {
        let cores = info.cores.filter(|cores| *cores > 0)?;
        Some(info.load_one? / f64::from(cores))
    });
    let avail_kb = info.as_ref().and_then(|info| {
        Some(info.ram_total_bytes?.saturating_sub(info.ram_used_bytes?) / 1024)
    });
    PoolProbe::Answered {
        load_per_core,
        avail_kb,
    }
}

/// The `remote` host of every live claim in `slot_dir`'s numbered slot directories that has sent its
/// build (no `remote-wait` marker), plus the `place/<pid>` reservations of live pids that are not this
/// process and have no slot dir, `own_slot` left out.
fn live_remote_hosts(slot_dir: &Path, own_slot: Option<&Path>) -> Vec<String> {
    let Ok(entries) = fs::read_dir(slot_dir) else {
        return Vec::new();
    };
    let current_pid = std::process::id();
    let mut claim_pids = Vec::new();
    let mut hosts = Vec::new();
    for entry in entries.flatten() {
        if entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()).is_none() {
            continue;
        }
        let slot = entry.path();
        if own_slot == Some(slot.as_path()) {
            continue;
        }
        let Some(pid) = fs::read_to_string(slot.join("pid"))
            .ok()
            .and_then(|pid| pid.trim().parse::<i32>().ok())
        else {
            continue;
        };
        if !frank_proc::process_groups::process_alive(pid) {
            continue;
        }
        claim_pids.push(pid);
        // A claim still queued for a remote slot has sent no build yet, so it holds no place.
        if slot.join("remote-wait").exists() {
            continue;
        }
        if let Ok(host) = fs::read_to_string(slot.join("remote")) {
            hosts.push(host.trim().to_owned());
        }
    }
    let Ok(places) = fs::read_dir(slot_dir.join("place")) else {
        return hosts;
    };
    for entry in places.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if !entry.path().is_file()
            || pid == current_pid as i32
            || claim_pids.contains(&pid)
            || !frank_proc::process_groups::process_alive(pid)
        {
            continue;
        }
        if let Ok(host) = fs::read_to_string(entry.path()) {
            let host = host.trim();
            if !host.is_empty() {
                hosts.push(host.to_owned());
            }
        }
    }
    hosts
}

/// The route machine `build.remote` resolves to for `args.target`, read from the global settings
/// as `frank build remote print` reads them.
fn route_facts(args: &PlaceArgs, setup: &Setup) -> RouteFacts {
    let plan = RemotePlan::from_settings(&setup.global_only.settings, args.target.as_deref());
    RouteFacts {
        machine: plan.machine,
        host: plan.host,
        platform: if plan.darwin {
            "darwin".to_owned()
        } else {
            "linux".to_owned()
        },
        enabled: plan.enabled,
    }
}

/// Ranks the local machine and every `[machines]` row for a lane from settings and probes,
/// without dialing the daemon, and prints the ranking (one JSON object under `--json`). Lane
/// counts are not readable here, so every candidate leaves `lanes` unset and its why says so.
fn lane_dry_run(args: &PlaceArgs, trust_override: Option<bool>) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|error| format!("{error:#}"))?;
    let setup = Setup::load_quiet_in(cwd, trust_override).map_err(|error| format!("{error:#}"))?;
    let settings = &setup.global_only.settings;
    let remote = settings.get::<RemoteSettings>();
    let panel = settings.get::<PanelSettings>();
    let timeout = Duration::from_millis(panel.ssh_timeout_ms);
    let connect = remote.connect_timeout_secs;
    let stderr_cap = panel.ssh_stderr_bytes;
    let mut sampler = Sampler::new(String::new(), Duration::MAX);
    let local_load = PeerLoad::from_host(LOCAL, &sampler.sample_both().1);
    let slot_dir = frank_settings::gate::slot_dir(settings, &setup.agent_dir).ok();
    let threads = std::thread::available_parallelism().map_or(1, |cores| cores.get());
    let factor = remote.place_load_factor;
    let balance_dir = balance_state_dir(&setup.agent_dir);
    let now = now_secs();
    // The pause's hold and the balancer's busy reason, from one read of the state.
    let state_holds = |machine: &str| match frank_loadbalance::state::load(&balance_dir, machine) {
        Ok(state) => (
            frank_loadbalance::state::lanes_hold(&state, now),
            frank_loadbalance::state::busy_hold(&state, now),
        ),
        Err(err) => {
            eprintln!("{machine}: balance state unreadable: {err}");
            (Some(format!("balance state unreadable: {err}")), None)
        }
    };
    let hold = match load_average() {
        None if factor > 0.0 => Some("local load unknown".to_owned()),
        Some(load) if factor > 0.0 && load >= threads as f64 * factor => Some(format!(
            "local load {load:.1} at or over {threads} threads x remote.placeLoadFactor {factor}"
        )),
        _ => None,
    };
    let (pause, busy) = state_holds(LOCAL);
    let hold = match (pause, hold) {
        (Some(pause), Some(load)) => Some(format!("{load}; {pause}")),
        (pause, load) => pause.or(load),
    };
    let local = LaneCandidate {
        machine: LOCAL.to_owned(),
        priority: remote.local_priority,
        local: true,
        hold,
        busy,
        answered: true,
        lanes: None,
        build_slots: slot_dir.as_deref().map(gate_occupancy),
        mem: local_load.mem,
        cpu: local_load.cpu,
        draining: None,
    };
    let peers = settings
        .get::<MachinesSettings>()
        .list()
        .into_iter()
        .map(|machine| {
            let (hold, busy) = state_holds(&machine.name);
            let load = remote::poll(&machine.ssh, timeout, connect, stderr_cap)
                .ok()
                .and_then(|text| remote::host_info(&text, &mut remote::Prev::default()))
                .map(|info| PeerLoad::from_host(&machine.name, &info));
            LaneCandidate {
                machine: machine.name,
                priority: machine.priority,
                local: false,
                hold,
                busy,
                answered: load.is_some(),
                lanes: None,
                build_slots: load.as_ref().and_then(|load| load.busy_slots),
                mem: load.as_ref().and_then(|load| load.mem),
                cpu: load.as_ref().and_then(|load| load.cpu),
                draining: None,
            }
        })
        .collect();
    let ranked = frank_loadbalance::rank::rank_lanes(Some(local), peers);
    if args.json {
        let rows: Vec<serde_json::Value> = ranked
            .iter()
            .map(|rank| json!({"machine": rank.machine, "why": format!("{}; lanes not read", rank.why)}))
            .collect();
        let text = serde_json::to_string(&json!({"class": "lane", "ranked": rows}))
            .map_err(|error| format!("{error:#}"))?;
        println!("{text}");
    } else {
        for rank in &ranked {
            println!("{} {}; lanes not read", rank.machine, rank.why);
        }
    }
    Ok(())
}

/// Figures mode: pairs the alt flags into [`AltCandidate`] and builds the figures input.
fn place_input(args: &PlaceArgs) -> Result<PlaceInput, String> {
    let alt = match args.alt_host.as_deref() {
        None | Some("") => None,
        Some(host) => Some(AltCandidate {
            host: host.to_owned(),
            busy: args
                .alt_busy
                .ok_or("--alt-busy is required with --alt-host")?,
            slots: args
                .alt_slots
                .ok_or("--alt-slots is required with --alt-host")?,
            load: args
                .alt_load
                .clone()
                .ok_or("--alt-load is required with --alt-host")?,
            avail_kb: args
                .alt_avail_kb
                .ok_or("--alt-avail-kb is required with --alt-host")?,
        }),
    };
    Ok(PlaceInput {
        holder: args.holder.clone().ok_or("--holder is required")?,
        route_host: args.route_host.clone().ok_or("--route-host is required")?,
        route_busy: args.route_busy.ok_or("--route-busy is required")?,
        route_slots: args.route_slots.ok_or("--route-slots is required")?,
        route_load: args.route_load.clone().ok_or("--route-load is required")?,
        route_avail_kb: args.route_avail_kb.ok_or("--route-avail-kb is required")?,
        route_cur_load: args
            .route_cur_load
            .clone()
            .ok_or("--route-cur-load is required")?,
        alt,
        mac_ok: args.mac_ok.as_deref().ok_or("--mac-ok is required")? == "1",
        mac_busy: args.mac_busy.ok_or("--mac-busy is required")?,
        mac_slots: args.mac_slots.ok_or("--mac-slots is required")?,
        mac_load: args.mac_load.clone().ok_or("--mac-load is required")?,
        mac_avail_kb: args.mac_avail_kb.ok_or("--mac-avail-kb is required")?,
        mac_gate_skip: args
            .mac_gate_skip
            .clone()
            .ok_or("--mac-gate-skip is required")?,
        overflow_load_per_core: args
            .overflow_load_per_core
            .clone()
            .ok_or("--overflow-load-per-core is required")?,
    })
}

/// The directory holding one `<machine>.balance.json` per machine: `data/balance` under the agent
/// directory.
fn balance_state_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("data").join("balance")
}

/// Loads the setup and returns the balance state directory it resolves to.
fn load_balance_state_dir(trust_override: Option<bool>) -> Result<PathBuf, String> {
    let cwd = std::env::current_dir().map_err(|error| format!("{error:#}"))?;
    let setup = Setup::load_quiet_in(cwd, trust_override).map_err(|error| format!("{error:#}"))?;
    Ok(balance_state_dir(&setup.agent_dir))
}

/// Runs `frank balance pause`: records the pause on `machine`, expiring after `for_dur` when given.
fn pause(
    machine: &str,
    builds: bool,
    lanes: bool,
    for_dur: Option<&str>,
    trust_override: Option<bool>,
) -> Result<(), String> {
    let dir = load_balance_state_dir(trust_override)?;
    let until_unix = match for_dur {
        Some(text) => {
            let seconds = for_secs(text)?;
            Some(
                now_secs()
                    .checked_add(seconds)
                    .ok_or_else(|| format!("--for duration '{text}' is too large"))?,
            )
        }
        None => None,
    };
    // A bare pause holds both builds and lanes; a flag narrows it to what it names.
    let (builds, lanes) = if !builds && !lanes { (true, true) } else { (builds, lanes) };
    frank_loadbalance::state::pause(&dir, machine, builds, lanes, until_unix)
        .map_err(|error| format!("{error:#}"))?;
    let until = match until_unix {
        Some(unix) => format!("until {unix}"),
        None => "until resumed".to_owned(),
    };
    println!("paused {machine}: builds={builds} lanes={lanes} {until}");
    Ok(())
}

/// Runs `frank balance drain`: marks `machine` as draining, recording `reason` when given.
fn drain(machine: &str, reason: Option<&str>, trust_override: Option<bool>) -> Result<(), String> {
    let dir = load_balance_state_dir(trust_override)?;
    frank_loadbalance::state::drain(&dir, machine, reason)
        .map_err(|error| format!("{error:#}"))?;
    match reason {
        Some(text) => println!("draining {machine}: reason {text}"),
        None => println!("draining {machine}"),
    }
    Ok(())
}

/// Runs `frank balance shrink`: records `holder`'s share of `machine`, or with `dry_run` prints what
/// it would write and leaves the state untouched.
fn shrink(
    machine: &str,
    cpu: u32,
    ram_gb: u32,
    gpu: &str,
    holder: &str,
    dry_run: bool,
    trust_override: Option<bool>,
) -> Result<(), String> {
    let dir = load_balance_state_dir(trust_override)?;
    let claim = Claim {
        holder: holder.to_owned(),
        cpu,
        ram_gb,
        gpu: gpu.to_owned(),
        lane_slots: None,
        build_slots: None,
        build_nice: None,
        expires_unix: None,
    };
    if dry_run {
        let state = frank_loadbalance::state::load(&dir, machine)
            .map_err(|error| format!("{error:#}"))?;
        let state = with_claim(state, &claim);
        let claim_json = serde_json::to_string(&claim).map_err(|error| format!("{error:#}"))?;
        let state_json = serde_json::to_string(&state).map_err(|error| format!("{error:#}"))?;
        println!("dry-run shrink {machine}: claim {claim_json}");
        println!("dry-run shrink {machine}: state {state_json}");
        return Ok(());
    }
    frank_loadbalance::state::shrink(&dir, machine, claim.clone())
        .map_err(|error| format!("{error:#}"))?;
    println!(
        "shrunk {machine}: holder {} cpu {} ram_gb {} gpu {}",
        claim.holder, claim.cpu, claim.ram_gb, claim.gpu
    );
    Ok(())
}

/// `state` with `claim` replaced (or added) the way `state::shrink` records it.
fn with_claim(mut state: MachineState, claim: &Claim) -> MachineState {
    if let Some(existing) = state.claims.iter_mut().find(|row| row.holder == claim.holder) {
        *existing = claim.clone();
    } else {
        state.claims.push(claim.clone());
    }
    state
}

/// Runs `frank balance release`: with `--exit` or `--peak-mib` it records a finished remote
/// claim's peak (`release_peak`); otherwise it drops the balance-state claims `claim` holds
/// (`release_claim`).
fn release(args: &ReleaseArgs, trust_override: Option<bool>) -> Result<(), String> {
    if args.exit.is_some() || args.peak_mib.is_some() {
        release_peak(args)
    } else {
        release_claim(&args.claim, trust_override)
    }
}

/// Drops every balance-state claim `claim` holds, on whichever machine holds it.
fn release_claim(claim: &str, trust_override: Option<bool>) -> Result<(), String> {
    let dir = load_balance_state_dir(trust_override)?;
    let mut machines = balance_machines(&dir)?;
    machines.sort();
    let mut released = Vec::new();
    for machine in machines {
        let state = frank_loadbalance::state::load(&dir, &machine)
            .map_err(|error| format!("{error:#}"))?;
        if !state.claims.iter().any(|row| row.holder == claim) {
            continue;
        }
        frank_loadbalance::state::release(&dir, &machine, claim)
            .map_err(|error| format!("{error:#}"))?;
        released.push(machine);
    }
    if released.is_empty() {
        return Err(format!("no claim held by {claim}"));
    }
    println!("released {claim} on {}", released.join(", "));
    Ok(())
}

/// The machine names that have a state file in `dir`: every `<machine>.balance.json` entry.
fn balance_machines(dir: &Path) -> Result<Vec<String>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", dir.display())),
    };
    Ok(entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            name.strip_suffix(".balance.json").map(str::to_owned)
        })
        .collect())
}

/// Runs `frank balance resume`: clears `machine`'s pause, drain and every claim on it.
fn resume(machine: &str, trust_override: Option<bool>) -> Result<(), String> {
    let dir = load_balance_state_dir(trust_override)?;
    frank_loadbalance::state::resume(&dir, machine).map_err(|error| format!("{error:#}"))?;
    println!("resumed {machine}: pause, drain and claims cleared");
    Ok(())
}

/// Prints the probe answer for `host` when there is one: `pause` when the machine's live pause
/// stops builds, or `<avail kB> <total kB> <anon kB> <load per core> <claimed cpu> <claimed RAM
/// kB> <cores>`, as `balance_probe` reads it; an ssh failure goes to stderr.
pub(crate) fn probe(host: &str, trust_override: Option<bool>) -> Result<(), String> {
    match probe_line(host, trust_override)? {
        Ok(Some(line)) => println!("{line}"),
        Ok(None) => {}
        Err(error) => _ = writeln!(std::io::stderr(), "frank balance probe: {host}: {error}"),
    }
    Ok(())
}

/// The `frank balance probe` line for `host`, `None` when the answer is unusable, or the inner
/// ssh error. The state file is the one `pause`, `shrink`, `release` and `resume` write, named by
/// the `[machines.<name>]` row whose `ssh` is `host`; its pause and claims travel in the probe
/// script, so the remote reads no path of this machine. The ssh limits are the Devices poll ones.
fn probe_line(host: &str, trust_override: Option<bool>) -> Result<Result<Option<String>, String>, String> {
    let cwd = std::env::current_dir().map_err(|error| format!("{error:#}"))?;
    let setup = Setup::load_quiet_in(cwd, trust_override).map_err(|error| format!("{error:#}"))?;
    Ok(Prober::new(&setup)
        .answer(host)?
        .map(|answer| frame(&answer)))
}

/// What one ssh probe needs from settings, read once so probes can run in parallel.
struct Prober {
    timeout: Duration,
    connect_timeout_secs: u64,
    stderr_cap: usize,
    machines: Vec<frank_settings::remote::Machine>,
    balance_dir: PathBuf,
}

impl Prober {
    fn new(setup: &Setup) -> Prober {
        let settings = &setup.global_only.settings;
        let panel = settings.get::<PanelSettings>();
        Prober {
            timeout: Duration::from_millis(panel.ssh_timeout_ms),
            connect_timeout_secs: settings.get::<RemoteSettings>().connect_timeout_secs,
            stderr_cap: panel.ssh_stderr_bytes,
            machines: settings.get::<MachinesSettings>().list(),
            balance_dir: balance_state_dir(&setup.agent_dir),
        }
    }

    /// The raw probe answer of `host`, or the inner ssh error.
    fn answer(&self, host: &str) -> Result<Result<String, String>, String> {
        let state = match self.machines.iter().find(|machine| machine.ssh == host) {
            Some(machine) => frank_loadbalance::state::load(&self.balance_dir, &machine.name)
                .map_err(|error| format!("{error:#}"))?,
            None => MachineState::default(),
        };
        let record = frank_loadbalance::probe::state_record(&state, now_secs());
        let script = frank_loadbalance::probe::script(&record, GPU_QUERY);
        Ok(remote::poll_script(
            host,
            &script,
            self.timeout,
            self.connect_timeout_secs,
            self.stderr_cap,
        ))
    }
}

/// The flags of `frank balance release`: with `--exit` (and `--peak-mib`) the finished remote
/// claim's slot directory and exit status; without either, the holder whose balance-state claims
/// are dropped.
#[derive(Debug, clap::Args)]
pub struct ReleaseArgs {
    /// With `--exit`: the finished claim's slot directory (`$s`), whose `memneed` and `cmd` are
    /// read and whose parent (`$dir`) gets the `memclass` peak and `wait.log` row. Without
    /// `--exit`: the holder name of the balance-state claims to release.
    #[arg(value_name = "CLAIM")]
    pub claim: String,
    /// The finished claim's exit status (bash `run_status`). Required with `--peak-mib`.
    #[arg(long, value_name = "N")]
    pub exit: Option<i32>,
    /// The peak the runner printed in MiB. Without it nothing is recorded and no row is written.
    #[arg(long, value_name = "M")]
    pub peak_mib: Option<u64>,
}

/// The flags of `frank balance admit`: the claim, the machine's memory limits and peak policy,
/// and with `--wait` the memory queue's limits.
#[derive(Debug, clap::Args)]
pub struct AdmitArgs {
    /// Slot directory holding `memclass`, `memwait` and `wait.log` (bash `dir`).
    #[arg(long, value_name = "DIR")]
    pub slot_dir: PathBuf,
    /// The route host (bash `BUILD_REMOTE_HOST`).
    #[arg(long, value_name = "HOST")]
    pub host: String,
    /// The claim's command name (bash `cmd`), whose recorded peaks the booking reads.
    #[arg(long, value_name = "CMD")]
    pub cmd: String,
    /// The claim's holder name (bash `holder`).
    #[arg(long, value_name = "NAME")]
    pub holder: String,
    /// The memory cap in GiB (bash `BUILD_REMOTE_MEMORY_MAX_GB`).
    #[arg(long, value_name = "GB")]
    pub cap_gb: f64,
    /// The test class's memory cap in GiB (bash `BUILD_REMOTE_TEST_MEMORY_MAX_GB`).
    #[arg(long, value_name = "GB")]
    pub test_cap_gb: Option<f64>,
    /// This claim is a test class claim (bash `test_class`).
    #[arg(long)]
    pub test_class: bool,
    /// Memory held back for the machine in GiB (bash `BUILD_REMOTE_MEMORY_RESERVE_GB`).
    #[arg(long, value_name = "GB")]
    pub reserve_gb: f64,
    /// `BUILD_PEAK_PERCENTILE`.
    #[arg(long, value_name = "N")]
    pub peak_percentile: u32,
    /// `BUILD_PEAK_WINDOW`.
    #[arg(long, value_name = "N")]
    pub peak_window: usize,
    /// `BUILD_PEAK_MIN_RECORDS`.
    #[arg(long, value_name = "N")]
    pub peak_min_records: usize,
    /// The donor host to book from when no peak is recorded on `--host` (bash `book_from_host`).
    #[arg(long, value_name = "HOST")]
    pub from_host: Option<String>,
    /// `BUILD_PRIORITY`; empty when unset.
    #[arg(long, value_name = "PRIO")]
    pub priority: Option<String>,
    /// The probe answer to admit against; without it only the booking is printed.
    #[arg(long, value_name = "ANSWER")]
    pub probe: Option<String>,
    /// Wait for memory as `admit_or_wait` does when the claim does not fit.
    #[arg(long)]
    pub wait: bool,
    /// The waiting claim's pid (bash `$$`), whose `memwait` record is cleared on entry and exit.
    #[arg(long, value_name = "PID")]
    pub pid: Option<i32>,
    /// The claim's slot directory (`$s`); its `memneed` record is kept out of this claim's live
    /// set while the claim waits and written again when it is admitted.
    #[arg(long, value_name = "DIR")]
    pub slot: Option<PathBuf>,
    /// `BUILD_SLOT_WAIT_MAX`: the whole wait's bound in seconds.
    #[arg(long, value_name = "N", default_value_t = 3300)]
    pub wait_max_secs: i64,
    /// `BUILD_REMOTE_MEMORY_POLL_SECS`: the wait's first poll interval in seconds.
    #[arg(long, value_name = "N", default_value_t = 1)]
    pub poll_secs: i64,
    /// `BUILD_REMOTE_MEMORY_POLL_MAX_SECS`: the ceiling the poll doubles to, in seconds.
    #[arg(long, value_name = "N", default_value_t = 15)]
    pub poll_max_secs: i64,
    /// `BUILD_REMOTE_LOCAL_FALLBACK`: `0` waits out low memory, anything else refuses at once.
    #[arg(long, value_name = "0|1", value_parser = ["0", "1"], default_value = "1")]
    pub local_fallback: String,
}

/// What one admission attempt decided: the admission figures, or the refusal's `remote_why`
/// token with the figures it computed before refusing.
enum AdmitOutcome {
    Admitted(memory::Admission),
    Refused {
        why: &'static str,
        admission: Option<memory::Admission>,
        message: Option<String>,
    },
}

/// The configured build slot count of machine `id` (a `[machines]` row name or `local`). For
/// `local` the baseline matches tools/build-slot.sh: the pool slots file under `BUILD_SLOT_DIR`
/// when that variable is set and holds a whole number >= 1, else `balance.local.slots` when set,
/// else the host core count.
fn configured_build_slots(settings: &Settings, machines: &MachinesSettings, id: &str) -> u32 {
    let build = settings.get::<BuildSettings>();
    if id == LOCAL {
        if let Some(dir) = std::env::var_os("BUILD_SLOT_DIR") {
            if let Ok(text) = fs::read_to_string(Path::new(&dir).join("slots")) {
                if let Some(slots) = text.trim().parse::<u32>().ok().filter(|slots| *slots >= 1) {
                    return slots;
                }
            }
        }
        if let Some(slots) = frank_settings::balance::configured_local_slots(settings)
            .and_then(|slots| u32::try_from(slots).ok())
        {
            return slots;
        }
        return std::thread::available_parallelism().map_or(1, |cores| {
            u32::try_from(cores.get()).unwrap_or(u32::MAX)
        });
    }
    build.remote.slots_on(machines.get(id).as_ref())
}

/// Runs `frank balance caps`: prints the effective `lane_slots`, `build_slots` and `build_nice`
/// of `--machine` with active inference reservations applied (`build_nice=` is empty when none
/// is active). Read-only; exits 0.
fn caps(machine: &str, trust_override: Option<bool>) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|error| format!("{error:#}"))?;
    let setup = Setup::load_quiet_in(cwd, trust_override).map_err(|error| format!("{error:#}"))?;
    let settings = &setup.global_only.settings;
    let machines = settings.get::<MachinesSettings>();
    let id = machines.host_id(machine).unwrap_or_else(|| machine.to_owned());
    let row = machines.get(&id);
    let configured_lanes = if id == LOCAL {
        u32::try_from(settings.get::<LanesSettings>().max_total).unwrap_or(u32::MAX)
    } else {
        row.as_ref().map_or(0, |row| row.slots)
    };
    let configured_build = configured_build_slots(settings, machines, &id);
    let state = frank_loadbalance::state::load(&balance_state_dir(&setup.agent_dir), &id)
        .map_err(|error| format!("{error:#}"))?;
    let now = now_secs();
    let lane_slots = frank_loadbalance::state::effective_lane_cap(configured_lanes, &state, now);
    let build_slots = frank_loadbalance::state::effective_build_slots(configured_build, &state, now);
    let build_nice = frank_loadbalance::state::active_build_nice(&state, now)
        .map_or_else(String::new, |nice| nice.to_string());
    println!("lane_slots={lane_slots}");
    println!("build_slots={build_slots}");
    println!("build_nice={build_nice}");
    Ok(())
}

/// The `build_slots` and `build_nice` lines' values for `admit`'s `--host`: both empty when the
/// host resolves to no machine id (or the settings/state cannot be read).
fn admit_build_caps(args: &AdmitArgs, trust_override: Option<bool>) -> (String, String) {
    let resolved = std::env::current_dir()
        .map_err(|error| format!("{error:#}"))
        .and_then(|cwd| {
            Setup::load_quiet_in(cwd, trust_override).map_err(|error| format!("{error:#}"))
        });
    let Ok(setup) = resolved else {
        return (String::new(), String::new());
    };
    let settings = &setup.global_only.settings;
    let machines = settings.get::<MachinesSettings>();
    let Some(id) = machines.host_id(&args.host) else {
        return (String::new(), String::new());
    };
    let Ok(state) = frank_loadbalance::state::load(&balance_state_dir(&setup.agent_dir), &id)
    else {
        return (String::new(), String::new());
    };
    let now = now_secs();
    let configured = configured_build_slots(settings, machines, &id);
    let build_slots = frank_loadbalance::state::effective_build_slots(configured, &state, now);
    let build_nice = frank_loadbalance::state::active_build_nice(&state, now)
        .map_or_else(String::new, |nice| nice.to_string());
    (build_slots.to_string(), build_nice)
}

/// Runs `frank balance admit`: prints the booking as `key=value` lines, together with `build_slots=`
/// and `build_nice=` (empty when `--host` resolves to no machine, and `build_nice=` empty when no
/// inference reservation is active) read from live state once `--wait` finishes (at once without
/// `--wait`), and with `--probe` the admission result, waiting for memory with `--wait` as
/// `admit_or_wait` does. Exits 0 when admitted and 1 when refused.
fn admit(args: &AdmitArgs, trust_override: Option<bool>) -> ExitCode {
    let policy = memory::PeakPolicy {
        percentile: args.peak_percentile,
        window: args.peak_window,
        min_records: args.peak_min_records,
    };
    let cap_gib = memory::cap_gib(args.test_class, args.cap_gb, args.test_cap_gb);
    let priority = args.priority.as_deref().unwrap_or("");
    println!("prio={}", memory::prio(&args.holder, priority));
    println!("cap_gib={cap_gib}");
    let booking = memory::booking(
        &args.slot_dir,
        &args.host,
        &args.cmd,
        args.from_host.as_deref(),
        cap_gib,
        &policy,
    );
    println!("book_kib={}", booking.kib);
    println!("book_basis={}", booking.basis);
    if args.probe.is_none() && !args.wait {
        // The book-only call (build-slot.sh after the slot is claimed) never refuses, so it books the
        // claim's memneed itself, as the admitting path does under admit.lock.
        if let Some(path) = own_slot(args).map(|slot| slot.join("memneed"))
            && path.parent().is_some_and(Path::is_dir)
        {
            let _ = fs::write(path, format!("{} {}\n", args.host, booking.kib));
        }
        let (eff_build_slots, eff_build_nice) = admit_build_caps(args, trust_override);
        println!("build_slots={eff_build_slots}");
        println!("build_nice={eff_build_nice}");
        return ExitCode::SUCCESS;
    }
    let answer = args.probe.clone().unwrap_or_default();
    let outcome = if args.wait {
        admit_or_wait(args, trust_override, &policy, cap_gib, priority, &answer)
    } else {
        admit_once(args, trust_override, &policy, cap_gib, &answer)
    };
    // Read the build caps after a blocking --wait so a queued build launches with the caps in
    // effect at admission, not at enqueue.
    let (eff_build_slots, eff_build_nice) = admit_build_caps(args, trust_override);
    match outcome {
        AdmitOutcome::Admitted(admission) => {
            println!("build_slots={eff_build_slots}");
            println!("build_nice={eff_build_nice}");
            println!("admitted=1");
            println!("why=");
            println!("need_kib={}", admission.need_kib);
            println!("admit_line={}", admission.line);
            ExitCode::SUCCESS
        }
        AdmitOutcome::Refused {
            why,
            admission,
            message,
        } => {
            println!("build_slots={eff_build_slots}");
            println!("build_nice={eff_build_nice}");
            println!("admitted=0");
            println!("why={why}");
            println!(
                "need_kib={}",
                admission
                    .as_ref()
                    .map(|a| a.need_kib.to_string())
                    .unwrap_or_default()
            );
            println!(
                "admit_line={}",
                admission
                    .as_ref()
                    .map(|a| a.line.clone())
                    .unwrap_or_default()
            );
            if let Some(message) = message {
                let _ = writeln!(std::io::stderr(), "{message}");
            }
            ExitCode::from(1)
        }
    }
}

/// The effective build slot count of the machine `args.host` resolves to, or `None` when the
/// settings or the balance state cannot be read or the host names no `[machines.<name>]` row.
/// An active inference reservation is applied, as `admit_build_caps` prints it.
fn admit_host_slots(args: &AdmitArgs, trust_override: Option<bool>) -> Option<u32> {
    let cwd = std::env::current_dir().ok()?;
    let setup = Setup::load_quiet_in(cwd, trust_override).ok()?;
    let settings = &setup.global_only.settings;
    let machines = settings.get::<MachinesSettings>();
    let id = machines.host_id(&args.host)?;
    let state = frank_loadbalance::state::load(&balance_state_dir(&setup.agent_dir), &id).ok()?;
    Some(frank_loadbalance::state::effective_build_slots(
        configured_build_slots(settings, machines, &id),
        &state,
        now_secs(),
    ))
}

/// The CPU admission limit, from the environment build-slot runs under rather than a flag, so an
/// older `frank` ignores it. A non-empty `BUILD_REMOTE_ADMIT_LOAD_PER_CORE` is the limit, else
/// `BUILD_REMOTE_OVERFLOW_LOAD_PER_CORE`. The chosen value unparsable or not above 0 is off. The
/// host's effective build slot count travels in the same value (`CpuLimit::slots`): with a free
/// slot the admission does not refuse for CPU.
fn cpu_limit(args: &AdmitArgs, trust_override: Option<bool>) -> Option<memory::CpuLimit> {
    let (value, key) = match std::env::var("BUILD_REMOTE_ADMIT_LOAD_PER_CORE") {
        Ok(value) if !value.is_empty() => (value, "build.remote.admitLoadPerCore"),
        _ => (
            std::env::var("BUILD_REMOTE_OVERFLOW_LOAD_PER_CORE").ok()?,
            "build.remote.overflowLoadPerCore",
        ),
    };
    let load_per_core = value
        .parse::<f64>()
        .ok()
        .filter(|limit| limit.is_finite() && *limit > 0.0)?;
    let claim_jobs = std::env::var("BUILD_REMOTE_JOBS")
        .ok()
        .and_then(|jobs| jobs.parse().ok());
    Some(memory::CpuLimit {
        load_per_core,
        key,
        claim_jobs,
        slots: admit_host_slots(args, trust_override),
    })
}

/// The claim's first admission time (`BUILD_ADMIT_SINCE_NS`, ns since the Unix epoch), its place in
/// the memory queue when it is admitted again. From the environment like `cpu_limit`; unset, unparsable or 0 is none.
fn admit_since_ns() -> Option<u64> {
    std::env::var("BUILD_ADMIT_SINCE_NS")
        .ok()?
        .parse::<u64>()
        .ok()
        .filter(|since| *since > 0)
}

/// One `memory::admit` read against `answer`, with the claim's `memneed` written on admission or
/// removed on refusal under `<slot_dir>/admit.lock`, so concurrent claims cannot all see the same
/// free slot before one books it.
fn admit_booked(
    args: &AdmitArgs,
    trust_override: Option<bool>,
    policy: &memory::PeakPolicy,
    cap_gib: f64,
    answer: &str,
    book: bool,
) -> Result<memory::Admission, memory::Refusal> {
    let slot = own_slot(args);
    let memneed = slot.map(|slot| slot.join("memneed"));
    let check = || {
        memory::admit(
            &args.slot_dir,
            &args.host,
            &args.holder,
            &args.cmd,
            answer,
            args.from_host.as_deref(),
            cap_gib,
            args.reserve_gb,
            policy,
            slot,
            cpu_limit(args, trust_override),
        )
    };
    // A check alone (book = false) takes no lock and writes nothing: a waiting claim's queue view.
    if !book {
        return check();
    }
    memory::with_dir_lock(&args.slot_dir, "admit.lock", || {
        let result = check();
        if let Some(path) = &memneed {
            match &result {
                Ok(_) => {
                    let kib = memory::booking(
                        &args.slot_dir,
                        &args.host,
                        &args.cmd,
                        args.from_host.as_deref(),
                        cap_gib,
                        policy,
                    )
                    .kib;
                    if let Err(error) = fs::write(path, format!("{} {kib}\n", args.host)) {
                        return Err(memory::Refusal {
                            why: "remote-unreachable",
                            message: format!(
                                "build-slot: {} could not book {}: {error}",
                                args.holder,
                                path.display(),
                            ),
                            admission: None,
                        });
                    }
                }
                Err(_) => {
                    let _ = fs::remove_file(path);
                }
            }
        }
        result
    })
    .unwrap_or_else(|error| {
        Err(memory::Refusal {
            why: "remote-unreachable",
            message: format!(
                "build-slot: {} runs locally: {} could not lock {}: {error}",
                args.holder,
                args.host,
                args.slot_dir.join("admit.lock").display(),
            ),
            admission: None,
        })
    })
}

/// One `memory::admit` read against `answer`: admitted, or refused with its message.
fn admit_once(
    args: &AdmitArgs,
    trust_override: Option<bool>,
    policy: &memory::PeakPolicy,
    cap_gib: f64,
    answer: &str,
) -> AdmitOutcome {
    match admit_booked(args, trust_override, policy, cap_gib, answer, true) {
        Ok(admission) => AdmitOutcome::Admitted(admission),
        Err(refusal) => AdmitOutcome::Refused {
            why: refusal.why,
            admission: refusal.admission,
            message: Some(refusal.message),
        },
    }
}

/// The `condition=` a wait row names for the refusal the claim waits on; a claim waiting its turn
/// behind an earlier waiter is `queue`.
fn wait_condition(why: &str) -> &'static str {
    if why == "remote-cpu-busy" {
        "cpu"
    } else {
        "memory"
    }
}

/// `admit_or_wait` (bash 3488-3550): admit against `answer` at once; when the claim must wait
/// for memory or CPU or for earlier waiters whose memory fits, record the waiter in `memwait`,
/// write the running-wait row, re-probe on a doubling poll up to `--wait-max-secs`, and write the
/// ended-wait row when admitted.
fn admit_or_wait(
    args: &AdmitArgs,
    trust_override: Option<bool>,
    policy: &memory::PeakPolicy,
    cap_gib: f64,
    priority: &str,
    answer: &str,
) -> AdmitOutcome {
    let slot_dir: &Path = &args.slot_dir;
    let memwait = slot_dir.join("memwait");
    let own_record = memwait.join(std::process::id().to_string());
    clear_waiters(&memwait, &own_record, args.pid);
    // A claim queues with no booking of its own: a memneed left by the book-only call would count in
    // `ahead`, which adds the claim's existing booking back to the fit it is tested against.
    if let Some(path) = own_slot(args).map(|slot| slot.join("memneed")) {
        let _ = fs::remove_file(path);
    }
    let cond;
    let mut initial_why: &'static str = "";
    let admit_now =
        |answer: &str| admit_booked(args, trust_override, policy, cap_gib, answer, false);
    let carried_since = admit_since_ns();
    let mut first = admit_now(answer);
    let mut blocker: Option<PathBuf> = None;
    if let Ok(admission) = &first {
        match memory::ahead(
            slot_dir,
            &args.host,
            &args.holder,
            priority,
            carried_since,
            own_slot(args),
            admission,
        ) {
            Some((_, record)) => {
                blocker = Some(record);
                // A claim held behind an earlier waiter holds no memory booking.
                if let Some(slot) = own_slot(args) {
                    let _ = fs::remove_file(slot.join("memneed"));
                }
            }
            // A claim that left the queue since the read above has booked its memory by now.
            None => first = admit_now(answer),
        }
    }
    // Booked under admit.lock only when no earlier waiter is ahead; the queued path books below.
    if blocker.is_none() && first.is_ok() {
        first = admit_booked(args, trust_override, policy, cap_gib, answer, true);
    }
    let initial = match first {
        Ok(admission) => {
            if blocker.is_none() {
                return AdmitOutcome::Admitted(admission);
            }
            cond = "queue";
            admission
        }
        Err(refusal) => {
            if args.local_fallback != "0" || !memory::waitable(refusal.why) {
                return AdmitOutcome::Refused {
                    why: refusal.why,
                    admission: refusal.admission,
                    message: Some(refusal.message),
                };
            }
            initial_why = refusal.why;
            cond = wait_condition(refusal.why);
            match refusal.admission {
                Some(admission) => admission,
                None => {
                    return AdmitOutcome::Refused {
                        why: refusal.why,
                        admission: None,
                        message: Some(refusal.message),
                    };
                }
            }
        }
    };
    let first_avail = initial.avail_kib / 1024;
    let first_peak = initial.peak_kib / 1024;
    let first_live = initial.live_kib / 1024;
    let first_reserve = initial.reserve_kib / 1024;
    let since_ns = carried_since.unwrap_or_else(now_ns);
    let started = Instant::now();
    let _ = fs::create_dir_all(&memwait);
    let _ = memory::write_waiter(
        slot_dir,
        &args.host,
        &args.holder,
        priority,
        since_ns,
        initial.peak_kib,
    );
    let mut first_behind = memory::ahead(
        slot_dir,
        &args.host,
        &args.holder,
        priority,
        Some(since_ns),
        own_slot(args),
        &initial,
    )
    .map(|(holder, record)| {
        if cond == "queue" {
            blocker = Some(record);
        }
        holder
    });
    let mut cond = cond;
    let mut last_why: &'static str = if cond == "queue" {
        "remote-memory-queue"
    } else {
        initial_why
    };
    let reading = if initial.line.is_empty() {
        "no reading".to_owned()
    } else {
        initial.line.clone()
    };
    let behind = |holder: &Option<String>| holder.clone().unwrap_or_else(|| "none".to_owned());
    let wait_note = if cond == "queue" {
        format!(
            "build-slot: {} waits its turn on {} behind {}: its memory fits, {reading}",
            args.holder,
            args.host,
            behind(&first_behind)
        )
    } else {
        let short_of = if cond == "cpu" { "CPU" } else { "memory" };
        format!(
            "build-slot: {} waits for {short_of} on {} behind {}: {reading}",
            args.holder,
            args.host,
            behind(&first_behind)
        )
    };
    let _ = writeln!(std::io::stderr(), "{wait_note}");
    let why_field = if cond == "cpu" {
        " why=remote-cpu-busy"
    } else {
        ""
    };
    append_wait_row(
        slot_dir,
        &format!(
            "holder={} waiting machine={}{why_field} condition={cond} need_mib={} avail_mib={first_avail} behind={} cmd={}",
            args.holder,
            args.host,
            initial.need_kib / 1024,
            behind(&first_behind),
            args.cmd
        ),
    );
    // A claim that waits holds no memory, so its memneed record goes while it waits and is
    // written again when it is admitted.
    if let Some(slot) = own_slot(args) {
        let _ = fs::remove_file(slot.join("memneed"));
    }
    let poll_max = args.poll_max_secs.max(1);
    let mut poll = args.poll_secs;
    let waited = || started.elapsed().as_secs() as i64;
    let mut peak_kib = initial.peak_kib;
    let mut last_admission = initial;
    while waited() < args.wait_max_secs {
        if poll < 1 {
            poll = 1;
        }
        // Only a full interval backs off; leaving early for the queue keeps the poll as it is.
        if sleep_poll(Duration::from_secs(poll as u64), blocker.take().as_deref()) {
            poll = (poll * 2).min(poll_max);
        }
        let answer = match probe_line(&args.host, trust_override) {
            Ok(Ok(Some(line))) => line,
            _ => String::new(),
        };
        let mut result = admit_now(&answer);
        let mut held = None;
        if let Ok(admission) = &result {
            held = memory::ahead(
                slot_dir,
                &args.host,
                &args.holder,
                priority,
                Some(since_ns),
                own_slot(args),
                admission,
            );
            // A claim that left the queue since the read above has booked its memory by now.
            if held.is_none() {
                result = admit_now(&answer);
            }
        }
        match &result {
            Ok(admission) => {
                peak_kib = admission.peak_kib;
                last_admission = admission.clone();
                last_why = "";
            }
            Err(refusal) => {
                if let Some(admission) = &refusal.admission {
                    peak_kib = admission.peak_kib;
                    last_admission = admission.clone();
                }
                last_why = refusal.why;
            }
        }
        let _ = memory::write_waiter(
            slot_dir,
            &args.host,
            &args.holder,
            priority,
            since_ns,
            peak_kib,
        );
        if let Some((ahead_holder, record)) = held {
            // Held behind an earlier waiter: its memneed booking goes until it is admitted.
            if let Some(slot) = own_slot(args) {
                let _ = fs::remove_file(slot.join("memneed"));
            }
            if first_behind.is_none() {
                first_behind = Some(ahead_holder);
            }
            blocker = Some(record);
            last_why = "remote-memory-queue";
            cond = "queue";
            continue;
        }
        if matches!(result, Ok(_)) {
            // The queue view above only checked: book now, under admit.lock, against the same answer.
            result = admit_booked(args, trust_override, policy, cap_gib, &answer, true);
            if let Err(refusal) = &result {
                last_why = refusal.why;
            }
        }
        if result.is_ok() {
            // A CPU wait keeps the `memory-wait=` key: the wait-log readers take it as the
            // resource-wait span.
            let span = if cond == "queue" { "queue" } else { "memory" };
            append_wait_row(
                slot_dir,
                &format!(
                    "holder={} {span}-wait={}s machine={} condition={cond} behind={} cmd={} avail_mib={first_avail} peak_mib={first_peak} live_mib={first_live} reserve_mib={first_reserve}",
                    args.holder,
                    waited(),
                    args.host,
                    behind(&first_behind),
                    args.cmd
                ),
            );
            // The claim booked its memory above, before the waiter record goes: the claim behind wakes on that removal.
            clear_waiters(&memwait, &own_record, args.pid);
            return AdmitOutcome::Admitted(last_admission);
        }
        if !memory::waitable(last_why) {
            break;
        }
        cond = wait_condition(last_why);
    }
    clear_waiters(&memwait, &own_record, args.pid);
    AdmitOutcome::Refused {
        why: last_why,
        admission: Some(last_admission),
        message: None,
    }
}

/// The line `balance_probe` reads for one probe answer, built from the parsers the Devices poll
/// uses: `pause` when a live pause stops builds; `<avail kB> <total kB> <anon kB> <load per core>
/// <claimed cpu> <claimed RAM kB> <cores>` with the load to two decimals; or `None` when the
/// answer holds no complete set of figures.
pub(crate) fn frame(answer: &str) -> Option<String> {
    let facts = frank_loadbalance::probe::parse(answer);
    if facts.paused {
        return Some("pause".to_owned());
    }
    let info = remote::host_info(answer, &mut remote::Prev::default())?;
    let total_bytes = info.ram_total_bytes?;
    let used_bytes = info.ram_used_bytes?;
    let cores = info.cores.filter(|cores| *cores > 0)?;
    let load_per_core = info.load_one? / f64::from(cores);
    Some(format!(
        "{} {} {} {load_per_core:.2} {} {} {cores}",
        total_bytes.saturating_sub(used_bytes) / 1024,
        total_bytes / 1024,
        facts.anon_kb,
        facts.claim_cpu,
        facts.claim_ram_kb
    ))
}
