use super::*;
use super::remote::Machine;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BuildSettings {
    pub store_dir: String,
    pub lock_dir: String,
    /// Seconds `frank build request` waits for a scope lock before it gives up.
    pub lock_timeout_secs: u64,
    /// Seconds a killed build's process group may take to exit before the request fails.
    pub group_wait_secs: u64,
    /// Fewest recorded peaks a command needs before its booking uses the percentile of them;
    /// with fewer, the booking is the largest recorded peak. `tools/build-slot.sh` passes it to
    /// `frank balance admit`, and the build pool ranking of `frank balance place` reads it.
    pub peak_min_records: usize,
    #[serde(default)]
    pub remote: RemoteBuildSettings,
}

/// The `[build.remote]` table: whether `tools/build-slot.sh` runs its checking-class cargo
/// commands on another machine instead of this one. Every value is read by the script through
/// `frank build remote print`; nothing in this group is read by Rust code at build time.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteBuildSettings {
    pub enabled: bool,
    /// A `[machines.<name>]` row. Its `ssh` is the destination the build ssh's to; the row must
    /// exist, so a build never invents a host.
    pub machine: String,
    /// The `[machines.<name>]` row a `linux` cargo target runs on. Empty means `machine`.
    pub route_linux: String,
    /// The `[machines.<name>]` row an `apple-darwin` cargo target runs on. Empty means `machine`.
    pub route_darwin: String,
    /// An ordered list of `[machines.<name>]` rows for build pool routing. `tools/build-slot.sh`
    /// tries them in order, overflowing to the next machine with a free slot before it waits or
    /// falls back to local. Empty falls back to `machine`, `routeLinux` and `routeDarwin`.
    pub machines: Vec<String>,
    /// One-minute load per core above which an admitted route overflows to the next pool machine, 0 is off; while `admit_load_per_core` is unset it is also the limit above which a claim is refused with why=remote-cpu-busy.
    pub overflow_load_per_core: f64,
    /// One-minute load per core above which a machine refuses a build; unset uses overflowLoadPerCore, 0 turns the refusal off.
    pub admit_load_per_core: Option<f64>,
    /// The CPU list `taskset -c` pins remote builds to, empty for no pinning. The default keeps
    /// builds off the cores a local model server pins itself to.
    pub cpuset: String,
    /// The `nice` level remote cargo runs at, 0 to 19.
    pub nice: u32,
    /// `CARGO_BUILD_JOBS` on the remote, 0 for cargo's own default.
    pub jobs: u32,
    /// Tokens of the one make jobserver every build on the machine shares, 0 for its core count.
    pub job_tokens: u32,
    /// Most CPU one remote build may use, percent of one core (400 = 4 cores), as its systemd
    /// scope's `CPUQuota`; 0 for none.
    pub cpu_quota_percent: u32,
    /// The systemd scope's `CPUWeight` for each queue priority: 0 update/update-* holders, 1
    /// urgent/high/top/skip builds, 2 gate-*/master-tests builds, 3 every other (lane) build.
    /// Each 1 to 10000.
    pub cpu_weights: [u32; 4],
    /// KiB per second the copy-back of a remote build's executables to this Mac may take, 0 for no
    /// bound. The copy-back is one gzip stream read through a rate limiter on this Mac, so a bound
    /// leaves the link's control traffic (ssh forward, hellos, keepalives) its share.
    pub copy_back_kib_per_sec: u64,
    /// The executable names a remote build copies back. Empty copies every executable.
    pub copy_back_bins: Vec<String>,
    /// The directory on the machine the synced tree and the persistent target live under, as the
    /// remote shell sees it, so `~` expands there.
    pub work_dir: String,
    /// How many remote builds run at once, 1 to 64.
    pub slots: u32,
    /// Most memory one remote build may use, in GiB: its systemd scope's `MemoryMax`, with no swap.
    pub memory_max_gb: u32,
    /// GiB cap on the memory of one test-class claim (`cargo test`, `cargo nextest`), global only.
    pub test_memory_max_gb: u32,
    /// GiB of the machine's available memory that stay available even when every slot is at its cap.
    pub memory_reserve_gb: u32,
    /// GiB cap on the total of the machine's holder targets `.cargo-target-frank`; `machines.<name>.buildTargetMaxGb` overrides it for that machine.
    pub target_max_gb: u32,
    /// How many pooled persistent targets, `.cargo-target-frank/gate-pool-<k>`, the gate-* holders share on the machine. 0 gives every holder its own target.
    pub gate_target_pool: u32,
    /// How many pooled persistent slots, `.cargo-target-frank/verify-pool-<k>` paired with `wt/verify-pool-<k>`, the verify-kit-* holders share on the machine. 0 gives every verify-kit build its own cold target.
    pub verify_target_pool: u32,
    /// Btrfs metadata-used percent at which the machine runs its balance command.
    pub metadata_max_percent: u32,
    /// GiB cap on the shared remote compile seed and the sccache dir. 0 turns both off. `machines.<name>.buildCacheGb` overrides it for that machine, 0 included.
    pub cache_gb: u32,
    /// Whole seconds one remote build run may take before tools/build-slot.sh ends it and exits 124; 0 is no bound.
    pub run_timeout_secs: u64,
    /// Seconds an ssh control master that the build-slot probe and copy-back calls share to `build.remote.machine` stays open after its last use (ssh ControlPersist); 0 turns ssh multiplexing off, so every call connects directly.
    pub control_persist_secs: u64,
    /// Hours a `wt/<holder>` worktree on `build.remote.machine` must sit idle before the remote prune reaps it; 0 disables the idle worktree reap. Idle `.cargo-target-frank/<holder>` target dirs are reaped by the same idle pass, oldest last use first, never the claiming holder and never while a runner holds the holder lock or a process is using the holder.
    pub worktree_idle_hours: u64,
    /// Whether a checking-class cargo command that cannot run on the machine runs on this machine
    /// instead. False refuses it with exit 75.
    pub local_fallback: bool,
}

/// Where one remote cargo job runs: the machine's row name, and whether it is a darwin machine.
pub struct Route<'a> {
    pub machine: &'a str,
    pub darwin: bool,
}

impl RemoteBuildSettings {
    /// The enforced build slot limit for `machine`'s row: its `buildSlots`, else `build.remote.slots`.
    pub fn slots_on(&self, machine: Option<&Machine>) -> u32 {
        machine
            .and_then(|machine| machine.build_slots)
            .unwrap_or(self.slots)
    }

    /// The route for a cargo job with `target` as its `--target` triple (`None` when it has none).
    pub fn route(&self, target: Option<&str>) -> Route<'_> {
        let target = target.unwrap_or("");
        if target.contains("apple-darwin") && !self.route_darwin.is_empty() {
            Route {
                machine: &self.route_darwin,
                darwin: true,
            }
        } else if target.contains("linux") && !self.route_linux.is_empty() {
            Route {
                machine: &self.route_linux,
                darwin: false,
            }
        } else {
            Route {
                machine: &self.machine,
                darwin: false,
            }
        }
    }
}

/// The text form of `DEFAULTS`' `[remote]` table. A settings file with a `[build]` table but no
/// `[build.remote]` merges over the group defaults, so this only answers when even the group
/// defaults are absent.
impl Default for RemoteBuildSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            machine: String::new(),
            route_linux: String::new(),
            route_darwin: String::new(),
            machines: Vec::new(),
            overflow_load_per_core: 1.5,
            admit_load_per_core: None,
            cpuset: String::new(),
            nice: 19,
            jobs: 6,
            job_tokens: 0,
            cpu_quota_percent: 0,
            cpu_weights: [500, 300, 250, 100],
            copy_back_kib_per_sec: 0,
            copy_back_bins: Vec::new(),
            work_dir: String::new(),
            slots: 2,
            memory_max_gb: 4,
            test_memory_max_gb: 12,
            memory_reserve_gb: 2,
            target_max_gb: 300,
            gate_target_pool: 4,
            verify_target_pool: 4,
            metadata_max_percent: 90,
            cache_gb: 100,
            run_timeout_secs: 0,
            control_persist_secs: 60,
            worktree_idle_hours: 6,
            local_fallback: true,
        }
    }
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "build.storeDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "Directory of `frank build request` records and logs. Empty means `build/` under the agent directory. A relative path resolves against the agent directory, and `~` expands. Global layer only: every request in a scope must find the same records.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.lockDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "Directory of the scope lock files `frank build request` takes while it starts a build. Empty means `build/locks/` under the agent directory. Same path rules as `build.storeDir`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.lockTimeoutSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "30",
        doc: "Whole seconds `frank build request` waits for a scope lock held by another request before it fails with a timeout. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.groupWaitSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "10",
        doc: "Whole seconds a previous build's process group may take to exit after `frank build request` kills it, before the request fails with `did not exit`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.peakMinRecords",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "10",
        doc: "Fewest recorded peaks a command needs before a claim books the 90th percentile of its last 100 recorded peaks; with fewer, the claim books the largest one. `tools/build-slot.sh` passes it to `frank balance admit`, and the build pool ranking of `frank balance place` reads it. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.enabled",
        category: Category::Build,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Run the checking-class cargo commands (`check`, `clippy`, `test`) of the build-slot script on `build.remote.machine` instead of this machine, and cross-compile `cargo build` and `cargo run` there for this Mac's rustc host triple with the built executables copied back into this machine's target dir. The environment variable `BUILD_REMOTE=0` keeps one command on this machine whatever the setting says (`BUILD_REMOTE=1` turns nothing on: the setting must be on). A machine that does not answer within `remote.connectTimeoutSecs`, too little available memory there, a missing cross toolchain, a machine that cannot take the job or drops the connection falls back to a local run at once; a cargo failure on the machine passes through unchanged. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.localFallback",
        category: Category::Build,
        ty: SettingTy::Bool,
        default: "true",
        doc: "When false, a checking-class cargo command (`check`, `clippy`, `test`) of the build-slot script that cannot run on `build.remote.machine` is refused with exit 75 instead of running on this Mac. The same refusal covers a command the env `BUILD_REMOTE=0` keeps here (wait.log `fallback=refused why=env-BUILD-REMOTE-0`); with it on, `BUILD_REMOTE=0` still runs the command here. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.machine",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "",
        doc: "The `[machines.<name>]` row the build runs on. Its `ssh` is the destination. A build with no row for this name runs locally. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.routeLinux",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "",
        doc: "The `[machines.<name>]` row a cargo job whose `--target` contains `linux` runs on. Empty means `build.remote.machine`, the default for every job. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.routeDarwin",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "",
        doc: "The `[machines.<name>]` row a cargo job whose `--target` contains `apple-darwin` runs on. Empty means `build.remote.machine`, the default for every job. A darwin route runs nice and slots only: no taskset, no cgroup memory scope and no memory watcher. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.machines",
        category: Category::Build,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "An ordered list of `[machines.<name>]` rows for build pool routing. The build-slot script tries them in order, overflowing to the next machine with a free slot before it waits or falls back to local. Empty falls back to `build.remote.machine`, `build.remote.routeLinux` and `build.remote.routeDarwin`. Each entry must be a row name with no whitespace. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.overflowLoadPerCore",
        category: Category::Build,
        ty: SettingTy::Float,
        default: "1.5",
        doc: "One-minute load per core above which an admitted route overflows to the next pool machine with the load per core below it; `0` turns that off. While `build.remote.admitLoadPerCore` is unset, a claim is also refused with why=remote-cpu-busy above this value while the host has no free build slot, and `0` turns the refusal off too. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.admitLoadPerCore",
        category: Category::Build,
        ty: SettingTy::Float,
        default: "unset",
        doc: "One-minute load per core above which a machine with no free build slot refuses a build with why=remote-cpu-busy. Unset (the default) uses `build.remote.overflowLoadPerCore`; `0` turns the refusal off. Overflow placement does not read it. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.cpuset",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "",
        doc: "The CPU list `taskset -c` pins remote builds to, empty for no pinning. Empty is the measured default: builds pinned to cores 12-23 at nice 10 still dropped the machine's local model server from a decode median of 80 tok/s to 64, while nice 19 without pinning matched baseline (both measured on the build machine, 2026-11-03). Pin only when the machine runs no latency-sensitive server. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.nice",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "19",
        doc: "The `nice` level remote cargo runs at, 0 to 19. 19 is the measured default: it is the only level that kept the machine's local model server at its baseline decode speed while builds ran (2026-11-03). Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.jobs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "6",
        doc: "`CARGO_BUILD_JOBS` on the machine, 0 for cargo's own default. 6 is the level the nice-19 baseline measurement ran at, with three builds at once; the default of two slots stays under it. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.jobTokens",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "0",
        doc: "Tokens of the one make jobserver that the rustc processes of every build on the machine share: each rustc takes one when one is free and draws its codegen and LTO threads from the rest, so the rustc threads of all builds stay near the larger of this number and the count of rustc processes. cargo's own limit stays `build.remote.jobs`. 0 (the default) is the machine's core count. 0 to 4096. Only builds with the sccache wrapper (`build.remote.cacheGb` above 0) use it, and a machine without `flock` or `mkfifo` has none. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.cpuQuotaPercent",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "0",
        doc: "Most CPU one remote build may use, percent of one core, as its systemd scope's `CPUQuota`; 0 is no quota. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.cpuWeights",
        category: Category::Build,
        ty: SettingTy::List("int"),
        default: "[500, 300, 250, 100]",
        doc: "The systemd scope's `CPUWeight` for a remote build, by queue priority in order: 0 update/update-* holders, 1 urgent/high/top/skip builds, 2 gate-*/master-tests builds, 3 every other (lane) build. A higher weight gets a larger share only when the CPU is full; 100 is what a unit with no weight has, so by default a lane build equals one and the other three classes rank above it. A darwin machine has neither. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.workDir",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "",
        doc: "The build root on the machine, as the remote shell sees it, so `~` expands there: the bare mirror `mirror.git`, the per-sha worktrees `wt/<holder>` and the persistent targets `.cargo-target-frank/<unit>` live under it. Empty is refused while `build.remote.enabled` is on, so set the gate root the box keeps. the scratch script's `clean` removes a landed unit's target and mirror ref and prunes stale worktrees. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.slots",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "2",
        doc: "How many remote builds run at once, 1 to 64. A remote build still takes one local build slot (priority 0, no disk reserve), so it is counted in the machine-wide cap while it uses no local CPU or disk. A slot reserves no memory: each claim is admitted against the measured peak of its command (`build.remote.memoryReserveGb` keeps the headroom), so more slots only let more claims run at once. A build that finds every slot taken runs on this machine at once. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.memoryMaxGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "4",
        doc: "Most memory one remote build may use, in GiB. The build runs in its own systemd scope on the machine with `MemoryMax` set to this and no swap, at the kernel's highest OOM score, so a build that outgrows it is the only thing the kernel stops there; the command then reruns on this machine. A build never starts on the machine without a cap. Measured on the build machine at the default 6 jobs (2026-11-03): a clippy of one crate with its dependencies peaked at 2.3 GiB, a cold clippy of the whole workspace at 3.5 GiB and a cold `cargo build -p frank-cli` at 3.8 GiB (94 s), so 4 covers all three with little to spare; every run prints its peak (`memory peak N MiB of M MiB`) and how often the scope hit its cap (`cap reached Nx`) to size this by. Admission does not reserve this cap: it admits a claim against its command's recorded peak (its cap until one run of that command finishes), and the scope's `MemoryMax` stays this. 1 or more. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.testMemoryMaxGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "12",
        doc: "GiB cap on the memory of one test-class remote claim: `cargo test` and `cargo nextest` on `build.remote.machine`. Admission counts this claim at its recorded peak (its cap until one `cargo nextest` or `cargo test` run finishes) and each live claim at its own need, so a test claim starts only while `MemAvailable` covers its need, the live claims' needs and `build.remote.memoryReserveGb`. A frank that prints no test cap runs `cargo test` with `build.remote.memoryMaxGb` and runs `cargo nextest` on this machine, as before. 1 or more. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.targetMaxGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "300",
        doc: "GiB cap on the total of the machine's holder targets, `.cargo-target-frank/<holder>`, one persistent cargo target per build holder. Before each remote claim the machine prunes them to this cap, least-recently-used first (by the newest mtime of the holder's profile dir), skipping any holder a running cargo or rustc builds into, any runner still holding one, the `update` holder and every `update-*` holder, whose warm state is their point, and `_seed`, the shared compile seed; `gate-*` holders are pruned like the others. Each deletion is a `remote-prune` row in the slot directory's wait.log. When the machine's free space is under its floor (`machines.<name>.buildDiskFloorGb`, else `gate.diskFloorGb`) the same pruning continues, least-recently-used first and under the same protections, until free space clears the floor or no unprotected holder is left; then, while free space is still under the floor, idle `wt/<holder>` worktrees go least-recently-used first (a worktree is idle when no running process argv carries its holder; the runner re-adds a missing one). Only after that does the claim refuse with `why=remote-disk-full`. `machines.<name>.buildTargetMaxGb` overrides this cap for that machine. 1 or more. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.gateTargetPool",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "4",
        doc: "Number of pooled persistent cargo targets, `.cargo-target-frank/gate-pool-pair-<k>`, that `gate-*` holders share on `build.remote.machine`. Each is paired with the worktree `wt/gate-pool-pair-<k>`, so a gate of a new sha re-checks only what changed since that slot's last run. A gate run takes the first free pool target from a hash of its holder name, so a new gate holder reuses a warm target instead of compiling cold (measured 2026-12-17: `cargo check -p frank-build` 54.6 s cold, 27.1 s warm). A slot takes no seed, so its first run is cold; after a failed run its worktree is made again, so the next run re-checks the whole workspace once. A pooled target is never deleted by the prune; it counts toward `build.remote.targetMaxGb`. When every pooled target is busy the run waits for a free pooled target and retries the remote run, and never builds on the caller's machine. 0 gives every gate holder its own target, as other holders have. 0 to 64. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.verifyTargetPool",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "4",
        doc: "Number of pooled persistent slots that `verify-kit-*` holders share on the machine. A slot is a cargo target `.cargo-target-frank/verify-pool-<k>` paired with a worktree `wt/verify-pool-<k>`, so a verify-kit build of a new sha recompiles only what changed since the slot's last build. A build takes the lowest free slot; when every slot is busy it uses its own target. A pooled slot is never deleted by the prune; its target counts toward `build.remote.targetMaxGb`. After a failed build the slot's worktree is made again, so the next build recompiles the workspace crates. Lowering the size leaves the higher slots on disk until they are removed by hand. 0 gives every verify-kit build its own target. 0 to 64. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.metadataMaxPercent",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "90",
        doc: "Btrfs metadata-used percent ceiling of the machine's work volume, 1 to 100. Before each remote claim the machine reads its metadata usage (`btrfs filesystem usage`); at or over this ceiling the prune script runs the machine's `balanceCommand` (`machines.<name>.balanceCommand`) with `FRANK_BALANCE_USAGE=10`, a bounded `btrfs balance start -dusage=10`, and an empty `balanceCommand` answers `needs-balance` in the slot directory's wait.log as `remote-needs-balance`. Nothing outside the Frank work dir is deleted for it. `machines.<name>.metadataMaxPercent` overrides this per machine. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.cacheGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "100",
        doc: "GiB cap on the shared compile seed `.cargo-target-frank/_seed` and on `SCCACHE_CACHE_SIZE` for remote builds. 0 turns the seed overlay and `RUSTC_WRAPPER` off. Default 100. `machines.<name>.buildCacheGb` (in the same global file) overrides this per machine; 0 there turns both off on that machine. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.runTimeoutSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "0",
        doc: "Seconds one remote build run (the ssh that runs the build on `build.remote.machine`) may take before the build-slot script ends it, kills the ssh, writes a wait.log row `why=remote-run-timeout` and exits 124 without running the command here. 0 (the default) is no bound. Keep it below `lanes.yieldJobWaitSecs` (3600) or that bound stops the ssh first. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.controlPersistSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "60",
        doc: "Seconds an ssh control master that the build-slot probe and copy-back calls share to `build.remote.machine` stays open after its last use (ssh ControlPersist). 0 turns ssh multiplexing off, so every call connects directly. Not the same key as `doctor.silentFaults.controlPersistSecs`, which only ages stale sockets. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.worktreeIdleHours",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "6",
        doc: "Hours a `wt/<holder>` worktree on `build.remote.machine` must sit idle before the remote prune reaps it. Idle means no running process argv carries its holder. 0 disables the idle worktree reap. Idle `.cargo-target-frank/<holder>` target dirs are reaped by the same idle pass, oldest last use first, never the claiming holder and never while a runner holds the holder lock or a process is using the holder. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.copyBackKibPerSec",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "0",
        doc: "KiB per second the copy-back of a remote build's executables to this Mac may take, 0 for no bound. Off by default; the bound is for a slow or distant link. The copy-back is one compressed stream (zstd when both ends have it, else gzip) read through a rate limiter on this Mac, so a bound leaves the link's control traffic (ssh forward, hellos, keepalives) its share. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.copyBackBins",
        category: Category::Build,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Executables a remote build copies back into this machine's target dir: a name the build did not write is skipped, and an empty list copies every executable, as before. The env BUILD_SLOT_COPY_BACK (space-separated names) overrides this for one build. A debug frank that starts a scratch daemon needs frank-daemon beside it, so that unit asks for it. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "build.remote.memoryReserveGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "2",
        doc: "GiB of the machine's available memory (`MemAvailable`) that must stay available on top of the claims' needs. A claim starts on the machine only while `MemAvailable` is at least its command's recorded peak (its cap until one run of that command finishes) plus the live claims' needs plus this, checked once before the build queues and again just before it starts; otherwise it runs on this machine and says why. Measured 2026-11-29 on one remote build machine by one `ps` read: frank-daemon 1,051,580 and 231,820 KiB, tailscaled 172,208 KiB and dockerd 156,048 KiB, 1.54 GiB together (the model server's footprint was not measured), plus a 0.46 GiB margin, so 2. While the build runs the machine's `MemAvailable` is read every 2 seconds, and a build whose machine falls under this is stopped and rerun on this machine. 1 or more. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let build = settings.get::<BuildSettings>();
    let remote = &build.remote;
    Some(match id {
        "build.storeDir" => build.store_dir.clone(),
        "build.lockDir" => build.lock_dir.clone(),
        "build.lockTimeoutSecs" => build.lock_timeout_secs.to_string(),
        "build.groupWaitSecs" => build.group_wait_secs.to_string(),
        "build.peakMinRecords" => build.peak_min_records.to_string(),
        "build.remote.enabled" => remote.enabled.to_string(),
        "build.remote.localFallback" => remote.local_fallback.to_string(),
        "build.remote.machine" => remote.machine.clone(),
        "build.remote.routeLinux" => remote.route_linux.clone(),
        "build.remote.routeDarwin" => remote.route_darwin.clone(),
        "build.remote.machines" => remote.machines.join(", "),
        "build.remote.overflowLoadPerCore" => remote.overflow_load_per_core.to_string(),
        "build.remote.admitLoadPerCore" => remote
            .admit_load_per_core
            .map_or_else(|| "unset".to_owned(), |load| load.to_string()),
        "build.remote.cpuset" => remote.cpuset.clone(),
        "build.remote.nice" => remote.nice.to_string(),
        "build.remote.jobs" => remote.jobs.to_string(),
        "build.remote.jobTokens" => remote.job_tokens.to_string(),
        "build.remote.cpuQuotaPercent" => remote.cpu_quota_percent.to_string(),
        "build.remote.cpuWeights" => remote
            .cpu_weights
            .iter()
            .map(|weight| weight.to_string())
            .collect::<Vec<_>>()
            .join(", "),
        "build.remote.workDir" => remote.work_dir.clone(),
        "build.remote.slots" => remote.slots.to_string(),
        "build.remote.memoryMaxGb" => remote.memory_max_gb.to_string(),
        "build.remote.testMemoryMaxGb" => remote.test_memory_max_gb.to_string(),
        "build.remote.memoryReserveGb" => remote.memory_reserve_gb.to_string(),
        "build.remote.targetMaxGb" => remote.target_max_gb.to_string(),
        "build.remote.gateTargetPool" => remote.gate_target_pool.to_string(),
        "build.remote.verifyTargetPool" => remote.verify_target_pool.to_string(),
        "build.remote.metadataMaxPercent" => remote.metadata_max_percent.to_string(),
        "build.remote.cacheGb" => remote.cache_gb.to_string(),
        "build.remote.runTimeoutSecs" => remote.run_timeout_secs.to_string(),
        "build.remote.controlPersistSecs" => remote.control_persist_secs.to_string(),
        "build.remote.worktreeIdleHours" => remote.worktree_idle_hours.to_string(),
        "build.remote.copyBackKibPerSec" => remote.copy_back_kib_per_sec.to_string(),
        "build.remote.copyBackBins" => remote.copy_back_bins.join(", "),
        _ => return None,
    })
}

/// The most remote builds `build.remote.slots` and `machines.<name>.buildSlots` may run at once.
pub const MAX_BUILD_SLOTS: u32 = 64;

pub fn check(settings: &Settings) -> Result<()> {
    let remote = &settings.get::<BuildSettings>().remote;
    ensure!(
        remote.nice <= 19,
        "build.remote.nice must be 0 to 19, got {}",
        remote.nice
    );
    for weight in remote.cpu_weights {
        ensure!(
            (1..=10_000).contains(&weight),
            "build.remote.cpuWeights entries must be 1 to 10000, got {}",
            weight
        );
    }
    ensure!(
        (1..=MAX_BUILD_SLOTS).contains(&remote.slots),
        "build.remote.slots must be 1 to {MAX_BUILD_SLOTS}, got {}",
        remote.slots
    );
    // The tokens are written into a FIFO before anything reads it, so they must fit its buffer.
    ensure!(
        remote.job_tokens <= 4096,
        "build.remote.jobTokens must be 0 to 4096, got {}",
        remote.job_tokens
    );
    ensure!(
        remote.memory_max_gb >= 1,
        "build.remote.memoryMaxGb must be at least 1, got {}",
        remote.memory_max_gb
    );
    ensure!(
        remote.overflow_load_per_core.is_finite() && remote.overflow_load_per_core >= 0.0,
        "build.remote.overflowLoadPerCore must be finite and non-negative, got {}",
        remote.overflow_load_per_core
    );
    if let Some(load) = remote.admit_load_per_core {
        ensure!(
            load.is_finite() && load >= 0.0,
            "build.remote.admitLoadPerCore must be finite and non-negative, got {}",
            load
        );
    }
    ensure!(
        remote.test_memory_max_gb >= 1,
        "build.remote.testMemoryMaxGb must be at least 1, got {}",
        remote.test_memory_max_gb
    );
    ensure!(
        remote.memory_reserve_gb >= 1,
        "build.remote.memoryReserveGb must be at least 1, got {}",
        remote.memory_reserve_gb
    );
    ensure!(
        remote.target_max_gb >= 1,
        "build.remote.targetMaxGb must be at least 1, got {}",
        remote.target_max_gb
    );
    ensure!(
        remote.gate_target_pool <= 64,
        "build.remote.gateTargetPool must be 0 to 64, got {}",
        remote.gate_target_pool
    );
    ensure!(
        remote.verify_target_pool <= 64,
        "build.remote.verifyTargetPool must be 0 to 64, got {}",
        remote.verify_target_pool
    );
    ensure!(
        (1..=100).contains(&remote.metadata_max_percent),
        "build.remote.metadataMaxPercent must be from 1 to 100, got {}",
        remote.metadata_max_percent
    );
    ensure!(
        remote.control_persist_secs <= 2_147_483_647,
        "build.remote.controlPersistSecs must be 0 to 2147483647, got {}",
        remote.control_persist_secs
    );
    ensure!(
        remote.worktree_idle_hours <= 1_000_000,
        "build.remote.worktreeIdleHours must be 0 to 1000000, got {}",
        remote.worktree_idle_hours
    );
    // Blank is the shipped value, so it is refused only where a remote route would clear under it. A command-backed
    // value in the validation layer carries the command marker: its real value is not known until the real load runs it.
    if !remote.work_dir.starts_with(super::UNRESOLVED_COMMAND) && (remote.enabled || !remote.work_dir.trim().is_empty()) {
        ensure!(
            !unsafe_work_dir(&remote.work_dir),
            "build.remote.workDir must be a directory of its own, not blank, \"/\" or \"~\": it is the build root the prune clears under, got {:?}",
            remote.work_dir
        );
    }
    for machine in &remote.machines {
        ensure!(
            !machine.is_empty() && !machine.chars().any(char::is_whitespace),
            "build.remote.machines entries must be non-empty row names without whitespace, got {:?}",
            machine
        );
    }
    if !remote.cpuset.is_empty() {
        for part in remote.cpuset.split(',') {
            let range = part.split_once('-');
            let numbers: &[&str] = match range {
                Some((from, to)) => &[from, to],
                None => &[part],
            };
            ensure!(
                numbers
                    .iter()
                    .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
                "build.remote.cpuset must be a CPU list taskset accepts, got {:?}",
                remote.cpuset
            );
        }
    }
    Ok(())
}

/// True for a build.remote.workDir the remote prune must never clear under: blank, `~` (the peer expands it to its
/// home), or a path that normalizes lexically to the filesystem root (`/`, `//`, `/./`, `/foo/..`). A symlink to `/`
/// is refused by the peer's prune, which resolves the path (tools/build-slot.sh, an earlier issue).
fn unsafe_work_dir(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.trim_end_matches('/') == "~" {
        return true;
    }
    if !value.starts_with('/') {
        return false;
    }
    let mut depth = 0usize;
    for part in value.split('/') {
        match part {
            "" | "." => {}
            ".." => depth = depth.saturating_sub(1),
            _ => depth += 1,
        }
    }
    depth == 0
}

impl Group for BuildSettings {
    type Doc = Settings;
    const KEY: &'static str = "build";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"storeDir = ""
lockDir = ""
lockTimeoutSecs = 30
groupWaitSecs = 10
peakMinRecords = 10

[remote]
enabled = false
localFallback = true
machine = ""
routeLinux = ""
routeDarwin = ""
machines = []
overflowLoadPerCore = 1.5
cpuset = ""
nice = 19
jobs = 6
jobTokens = 0
cpuQuotaPercent = 0
cpuWeights = [500, 300, 250, 100]
copyBackKibPerSec = 0
copyBackBins = []
workDir = ""
slots = 2
memoryMaxGb = 4
testMemoryMaxGb = 12
memoryReserveGb = 2
targetMaxGb = 300
gateTargetPool = 4
verifyTargetPool = 4
metadataMaxPercent = 90
cacheGb = 100
runTimeoutSecs = 0
controlPersistSecs = 60
worktreeIdleHours = 6
"#;
}
