use std::path::Path;
use std::process::ExitCode;

use crate::build_queue::request_build;
use frank_settings::gate::GateSettings;
use frank_settings::{
    self as settings,
    Loaded, Settings,
    build::BuildSettings,
    remote::{MachinesSettings, RemoteSettings},
};

/// Prints the `frank build request` line and returns the build's exit code. A non-zero build exit is
/// `Ok`; only a frank failure is `Err`.
pub fn run(
    agent_dir: &Path,
    build: &BuildSettings,
    scope: &Path,
    command: &[String],
) -> anyhow::Result<ExitCode> {
    // Both build keys are global-only, so a project file must not be able to move the store or locks.
    let outcome = request_build(agent_dir, build, scope, command)?;
    println!("build {} exit {}", outcome.log.display(), outcome.exit);
    Ok(ExitCode::from(outcome.exit))
}

/// The `build.remote` values resolved against `[machines.<name>]`: what a build would do and,
/// when the machine row is missing, why it would not run remotely.
#[derive(Debug, Clone, PartialEq)]
pub struct RemotePlan {
    /// Routed builds require `build.remote.enabled`; only an explicit peer build opts in directly.
    pub enabled: bool,
    /// `build.remote.localFallback`: false refuses a checking command the machine cannot take.
    pub local_fallback: bool,
    pub machine: String,
    pub host: Option<String>,
    pub cpuset: String,
    pub nice: u32,
    pub jobs: u32,
    /// `build.remote.jobTokens`: tokens of the machine's shared jobserver, 0 for its core count.
    pub job_tokens: u32,
    /// `build.remote.cpuQuotaPercent`: most CPU one remote build may use, percent of one core, as its systemd scope's `CPUQuota`; 0 is no quota.
    pub cpu_quota_percent: u32,
    /// `build.remote.cpuWeights`: the systemd scope's `CPUWeight` by queue priority 0,1,2,3.
    pub cpu_weights: [u32; 4],
    /// `build.remote.copyBackKibPerSec`: KiB per second the copy-back may take; 0 is no bound, the default.
    pub copy_back_kib_per_sec: u64,
    pub copy_back_bins: Vec<String>,
    pub work_dir: String,
    pub connect_timeout_secs: u64,
    pub slots: u32,
    /// `build.remote.overflowLoadPerCore`: one-minute load per core above which an admitted
    /// route overflows to the next pool machine; 0 is off, and the default is 1.5.
    pub overflow_load_per_core: f64,
    /// `build.remote.admitLoadPerCore`: the CPU refusal limit; unset uses the overflow value, 0 is off.
    pub admit_load_per_core: Option<f64>,
    pub memory_max_gb: u32,
    /// `build.remote.testMemoryMaxGb`: the global cap on a test-class claim's memory. No machine override.
    pub test_memory_max_gb: u32,
    pub memory_reserve_gb: u32,
    /// The route's target is `apple-darwin`: the machine runs the darwin path of `tools/build-slot.sh`.
    pub darwin: bool,
    /// The machine's `buildTargetMaxGb`, else `build.remote.targetMaxGb`: GiB cap on its holder targets.
    pub target_max_gb: u32,
    /// The machine's `buildCacheGb`, else `build.remote.cacheGb`: GiB cap on the shared remote compile seed and the sccache dir. 0 turns both off.
    pub cache_gb: u32,
    /// `build.remote.gateTargetPool`: persistent remote target dirs gate-* holders rotate through. 0 keeps one target per holder.
    pub gate_target_pool: u32,
    /// `build.remote.verifyTargetPool`: pooled remote target+worktree slots verify-kit-* holders share. 0 gives every verify-kit build its own cold target.
    pub verify_target_pool: u32,
    /// `build.remote.runTimeoutSecs`: whole seconds one remote run may take before the claim ends it; 0 is no bound.
    pub run_timeout_secs: u64,
    /// `build.remote.controlPersistSecs`: seconds the shared ssh control master stays open after its last use; 0 is multiplexing off.
    pub control_persist_secs: u64,
    /// `build.remote.worktreeIdleHours`: hours a `wt/<holder>` worktree must sit idle before the remote prune reaps it; 0 disables the idle worktree reap. Idle `.cargo-target-frank/<holder>` target dirs are reaped by the same pass, oldest last use first.
    pub worktree_idle_hours: u64,
    /// The machine's `buildDiskFloorGb`, else `gate.diskFloorGb`: free GiB under which the machine refuses a claim.
    pub disk_floor_gb: u64,
    /// The machine's `metadataMaxPercent`, else `build.remote.metadataMaxPercent`: btrfs metadata ceiling.
    pub metadata_max_percent: u32,
    /// The machine's `balanceCommand`, empty when unset: run on the machine when the ceiling is crossed.
    pub balance_command: String,
    /// `gate.cargoThreads`: total cargo threads the local build slots hold at once.
    pub cargo_threads: u64,
    /// `build.peakMinRecords`: fewest recorded peaks before a claim books the peak percentile.
    pub peak_min_records: usize,
    /// The setting says on but no `[machines.<name>]` row answers the name.
    pub missing_machine: bool,
}

impl RemotePlan {
    /// Reads the global settings only: both `build.remote` and `machines` are global-layer keys,
    /// so a project file cannot move a build to another machine. `target` picks the machine by its
    /// cargo target triple (`build.remote.routeLinux`, `routeDarwin`); `None` is the default machine.
    pub fn from_settings(settings: &Settings, target: Option<&str>) -> RemotePlan {
        let remote = &settings.get::<BuildSettings>().remote;
        let route = remote.route(target);
        Self::resolve(settings, route.machine, route.darwin, remote.enabled)
    }

    /// An explicit host update always builds on the named peer. The caller leaves the platform
    /// unset for build-slot to probe, since there is no target triple to route here.
    pub fn for_machine(settings: &Settings, machine: &str) -> Self {
        Self::resolve(settings, machine, false, true)
    }

    fn resolve(settings: &Settings, machine: &str, darwin: bool, enabled: bool) -> Self {
        let remote = &settings.get::<BuildSettings>().remote;
        let row = settings.get::<MachinesSettings>().get(machine);
        let host = row.as_ref().map(|machine| machine.ssh.clone());
        let slots = remote.slots_on(row.as_ref());
        let memory_max_gb = row
            .as_ref()
            .and_then(|machine| machine.build_memory_max_gb)
            .unwrap_or(remote.memory_max_gb);
        let target_max_gb = row
            .as_ref()
            .and_then(|machine| machine.build_target_max_gb)
            .unwrap_or(remote.target_max_gb);
        let cache_gb = row.as_ref().and_then(|machine| machine.build_cache_gb).unwrap_or(remote.cache_gb);
        let disk_floor_gb = match row.as_ref().and_then(|machine| machine.build_disk_floor_gb) {
            Some(gb) => u64::from(gb),
            None => {
                settings.get::<GateSettings>().disk_floor_gb
            }
        };
        let metadata_max_percent = row
            .as_ref()
            .and_then(|machine| machine.metadata_max_percent)
            .unwrap_or(remote.metadata_max_percent);
        let balance_command = row
            .as_ref()
            .and_then(|machine| machine.balance_command.clone())
            .unwrap_or_default();
        let missing_machine = enabled && host.is_none();
        RemotePlan {
            enabled,
            local_fallback: remote.local_fallback,
            machine: machine.to_owned(),
            host,
            cpuset: remote.cpuset.clone(),
            nice: remote.nice,
            jobs: remote.jobs,
            job_tokens: remote.job_tokens,
            cpu_quota_percent: remote.cpu_quota_percent,
            cpu_weights: remote.cpu_weights,
            copy_back_kib_per_sec: remote.copy_back_kib_per_sec,
            copy_back_bins: remote.copy_back_bins.clone(),
            work_dir: remote.work_dir.clone(),
            connect_timeout_secs: settings
                .get::<RemoteSettings>()
                .connect_timeout_secs,
            slots,
            overflow_load_per_core: remote.overflow_load_per_core,
            admit_load_per_core: remote.admit_load_per_core,
            memory_max_gb,
            test_memory_max_gb: remote.test_memory_max_gb,
            memory_reserve_gb: remote.memory_reserve_gb,
            darwin,
            target_max_gb,
            cache_gb,
            gate_target_pool: remote.gate_target_pool,
            verify_target_pool: remote.verify_target_pool,
            run_timeout_secs: remote.run_timeout_secs,
            control_persist_secs: remote.control_persist_secs,
            worktree_idle_hours: remote.worktree_idle_hours,
            disk_floor_gb,
            metadata_max_percent,
            balance_command,
            cargo_threads: settings.get::<GateSettings>().cargo_threads,
            peak_min_records: settings.get::<BuildSettings>().peak_min_records,
            missing_machine,
        }
    }

    /// A build runs remotely when the setting says so and the machine row resolves. The missing
    /// machine is a config error, not a remote run: the script falls back to this machine.
    pub fn enabled(&self) -> bool {
        self.enabled && self.host.is_some() && !self.machine.is_empty()
    }

    /// The `KEY=value` lines `tools/build-slot.sh` evals. Values are single-quoted, so a space in
    /// a path survives the eval.
    pub fn print_lines(&self) -> String {
        let mut lines = String::new();
        for (key, value) in self.env_pairs() {
            let value = match key {
                "BUILD_REMOTE_ENABLED" | "BUILD_REMOTE_LOCAL_FALLBACK" => value,
                _ => frank_proc::shell_quote(&value),
            };
            lines.push_str(&format!("{key}={value}\n"));
        }
        lines
    }

    /// Raw environment values for build-slot, before shell quoting.
    pub fn env_pairs(&self) -> Vec<(&'static str, String)> {
        let nice = self.nice.to_string();
        let jobs = self.jobs.to_string();
        let job_tokens = self.job_tokens.to_string();
        let cpu_quota = self.cpu_quota_percent.to_string();
        let cpu_weights = self
            .cpu_weights
            .iter()
            .map(|weight| weight.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let copy_back = self.copy_back_kib_per_sec.to_string();
        let copy_back_bins = self.copy_back_bins.join(" ");
        let timeout = self.connect_timeout_secs.to_string();
        let control_persist = self.control_persist_secs.to_string();
        let worktree_idle_hours = self.worktree_idle_hours.to_string();
        let slots = self.slots.to_string();
        let overflow_load = self.overflow_load_per_core.to_string();
        // Empty is unset; `0` must stay `0`, which turns the refusal off.
        let admit_load = self
            .admit_load_per_core
            .map_or_else(String::new, |load| load.to_string());
        let memory_max = self.memory_max_gb.to_string();
        let test_memory_max = self.test_memory_max_gb.to_string();
        let memory_reserve = self.memory_reserve_gb.to_string();
        let target_max = self.target_max_gb.to_string();
        let gate_pool = self.gate_target_pool.to_string();
        let verify_pool = self.verify_target_pool.to_string();
        let cache = self.cache_gb.to_string();
        let run_timeout = self.run_timeout_secs.to_string();
        let disk_floor = self.disk_floor_gb.to_string();
        let metadata_max = self.metadata_max_percent.to_string();
        let peak_min_records = self.peak_min_records.to_string();
        let cargo_threads = self.cargo_threads.to_string();
        let platform = if self.darwin { "darwin" } else { "linux" };
        let enabled = u8::from(self.enabled()).to_string();
        let fallback = u8::from(self.local_fallback).to_string();
        [
            ("BUILD_REMOTE_ENABLED", enabled.as_str()),
            ("BUILD_REMOTE_LOCAL_FALLBACK", fallback.as_str()),
            ("BUILD_REMOTE_HOST", self.host.as_deref().unwrap_or("")),
            ("BUILD_REMOTE_MACHINE", self.machine.as_str()),
            ("BUILD_REMOTE_PLATFORM", platform),
            ("BUILD_REMOTE_CPUSET", self.cpuset.as_str()),
            ("BUILD_REMOTE_NICE", nice.as_str()),
            ("BUILD_REMOTE_JOBS", jobs.as_str()),
            ("BUILD_REMOTE_JOB_TOKENS", job_tokens.as_str()),
            ("BUILD_REMOTE_CPU_QUOTA_PERCENT", cpu_quota.as_str()),
            ("BUILD_REMOTE_CPU_WEIGHTS", cpu_weights.as_str()),
            ("BUILD_REMOTE_COPY_BACK_KIB_PER_SEC", copy_back.as_str()),
            ("BUILD_REMOTE_COPY_BACK_BINS", copy_back_bins.as_str()),
            ("BUILD_REMOTE_WORK_DIR", self.work_dir.as_str()),
            ("BUILD_REMOTE_CONNECT_TIMEOUT_SECS", timeout.as_str()),
            ("BUILD_REMOTE_CONTROL_PERSIST_SECS", control_persist.as_str()),
            ("BUILD_REMOTE_WORKTREE_IDLE_HOURS", worktree_idle_hours.as_str()),
            ("BUILD_REMOTE_SLOTS", slots.as_str()),
            ("BUILD_REMOTE_OVERFLOW_LOAD_PER_CORE", overflow_load.as_str()),
            ("BUILD_REMOTE_ADMIT_LOAD_PER_CORE", admit_load.as_str()),
            ("BUILD_REMOTE_MEMORY_MAX_GB", memory_max.as_str()),
            ("BUILD_REMOTE_TEST_MEMORY_MAX_GB", test_memory_max.as_str()),
            ("BUILD_REMOTE_MEMORY_RESERVE_GB", memory_reserve.as_str()),
            ("BUILD_REMOTE_TARGET_MAX_GB", target_max.as_str()),
            ("BUILD_REMOTE_GATE_TARGET_POOL", gate_pool.as_str()),
            ("BUILD_REMOTE_VERIFY_TARGET_POOL", verify_pool.as_str()),
            ("BUILD_REMOTE_CACHE_GB", cache.as_str()),
            ("BUILD_REMOTE_RUN_TIMEOUT_SECS", run_timeout.as_str()),
            ("BUILD_REMOTE_DISK_FLOOR_GB", disk_floor.as_str()),
            ("BUILD_REMOTE_METADATA_MAX_PERCENT", metadata_max.as_str()),
            ("BUILD_REMOTE_PEAK_MIN_RECORDS", peak_min_records.as_str()),
            (
                "BUILD_REMOTE_BALANCE_COMMAND",
                self.balance_command.as_str(),
            ),
            ("BUILD_CARGO_THREADS", cargo_threads.as_str()),
        ]
        .into_iter()
        .map(|(key, value)| (key, value.to_owned()))
        .collect()
    }
}

/// Why a build the setting turned on still runs here: the machine key is empty, or no row answers it.
fn missing_machine_note(state: &RemotePlan) -> String {
    if state.machine.is_empty() {
        "build.remote.machine is not set (frank build remote on NAME sets it)".to_owned()
    } else {
        format!("no [machines.{}] row answers the name", state.machine)
    }
}

/// Writes `build.remote.enabled`, and `build.remote.machine` when one is named, into the global
/// settings.toml and prints the state it left. The machine is read back from the file it wrote
/// to, not from the settings loaded before the write.
fn set_enabled(
    on: bool,
    machine: Option<&str>,
    global_file: &Path,
    reload: &dyn Fn() -> anyhow::Result<Box<Loaded>>,
) -> anyhow::Result<()> {
    let mut edit = settings::Edit::new();
    edit.set("build.remote.enabled", on);
    if let Some(name) = machine {
        edit.set("build.remote.machine", name.to_owned());
    }
    settings::save_scope(global_file, &edit)?;
    let state = RemotePlan::from_settings(&reload()?.settings, None);
    if on && state.missing_machine {
        println!(
            "build remote: on, but {}, so builds run locally",
            missing_machine_note(&state)
        );
    } else {
        println!("build remote: {}", if on { "on" } else { "off" });
    }
    Ok(())
}

pub fn remote_on(
    machine: Option<&str>,
    global_file: &Path,
    reload: &dyn Fn() -> anyhow::Result<Box<Loaded>>,
) -> anyhow::Result<()> {
    set_enabled(true, machine, global_file, reload)
}

pub fn remote_off(
    global_file: &Path,
    reload: &dyn Fn() -> anyhow::Result<Box<Loaded>>,
) -> anyhow::Result<()> {
    set_enabled(false, None, global_file, reload)
}

pub fn remote_status(settings: &Settings) -> anyhow::Result<()> {
    let state = RemotePlan::from_settings(settings, None);
    if !state.enabled() {
        println!("build remote: off");
        if state.missing_machine {
            println!(
                "the setting says on, but {}, so builds run locally",
                missing_machine_note(&state)
            );
        }
        return Ok(());
    }
    println!(
        "build remote: on, machine {} (ssh {}), workDir {}, slots {}, jobs {}, cpuset '{}', nice {}, cpuQuotaPercent {}, cpuWeights {:?}, memoryMaxGb {}, memoryReserveGb {}",
        state.machine,
        state.host.as_deref().unwrap_or(""),
        state.work_dir,
        state.slots,
        state.jobs,
        state.cpuset,
        state.nice,
        state.cpu_quota_percent,
        state.cpu_weights,
        state.memory_max_gb,
        state.memory_reserve_gb
    );
    Ok(())
}

/// The machine-readable form `tools/build-slot.sh` and `tools/scratch.sh` eval. A settings error
/// is an error here: the caller reads a non-zero exit as "run locally".
pub fn remote_print(settings: &Settings, target: Option<&str>) -> anyhow::Result<()> {
    print!("{}", RemotePlan::from_settings(settings, target).print_lines());
    Ok(())
}
