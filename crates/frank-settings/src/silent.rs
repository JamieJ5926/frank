//! `[doctor.silentFaults]`: the thresholds of the silent-fault checks that `frank doctor` prints and
//! `frank status` counts (`crates/frank-diagnostics/src/silent_faults.rs`). The checks read these values
//! and carry no threshold of their own.

use super::*;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DoctorSettings {
    pub daemon_cpu_percent: u64,
    pub probe_models: Vec<String>,
    pub tmp_max_gb: u64,
    pub git_store_max_gb: u64,
    pub sessions_db_max_gb: u64,
    pub lanes_max_gb: u64,
    pub lane_tmp_max_gb: u64,
    pub store_walk_hours: u64,
    pub extra_stores: Vec<ExtraStore>,
    pub silent_faults: SilentFaultSettings,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtraStore {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub max_gb: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SilentFaultSettings {
    pub window_minutes: u64,
    pub max_fallback_pct: u64,
    pub ssh_timeout_secs: u64,
    pub control_persist_secs: u64,
    pub min_unallocated_gb: u64,
    pub max_metadata_pct: u64,
    pub scratch_glob: String,
    pub scratch_scan_secs: u64,
    pub scratch_dir: String,
    pub reclaim_script: String,
    pub stale_minutes: u64,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "doctor.daemonCpuPercent",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "10",
        doc: "Percent of one core. The `cpu` row of `frank doctor` fails when the 24 h median of the daemon's average CPU per sampler window (the `daemon_cpu_avg` column of `data/capacity.tsv`) is at or above this. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.probeModels",
        category: Category::Build,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Model rows `frank doctor` sends one reply prompt to: `Reply with the word ready.`, in memory, with no session and no memory pass; that reply is the only model call for the row. Each named row prints a `models` row that passes when it replies. Name a row as `provider/id` or a bare id, as `modelRoles` does. Empty: no `models` row. A probe spends the row's tokens on every doctor run, so name a local row (a server on this machine, or a tunnel to the home PC model), not a subscription or cloud row. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.tmpMaxGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "10",
        doc: "GiB bound on the `tmp-roots` row of `frank doctor`: the total size of `tmp.*` entries directly under $TMPDIR and /private/tmp. 0 fails on any byte. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.gitStoreMaxGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "20",
        doc: "GiB bound on the `git-store` row of `frank doctor`: the size of `<build.remote.workDir>/mirror.git`. When `build.remote.workDir` is empty the row shows 0 and passes. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.sessionsDbMaxGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "20",
        doc: "GiB bound on the `sessions_db` row of `frank doctor`: the size of the session sqlite file. Report and fail only; the archive vacuum reclaims it. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.lanesMaxGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "200",
        doc: "GiB bound on the `lanes_workspace` row of `frank doctor`: the size of the lane worktree store (`lanes.workspaceDir`). Report and fail only; the `lane-reclaim` schedule reclaims it. 0 means no cap. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.laneTmpMaxGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "10",
        doc: "GiB bound on the `lane-tmp` row of `frank doctor`: the total size of `<agent>/lanes/*/tmp`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.storeWalkHours",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "6",
        doc: "Hours a directory store's last sample in `data/store-sizes.tsv` is reused by `frank doctor` before the directory is walked again. Database files are measured on every run, and a store over its cap is walked on every run. 0 walks on every run. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.extraStores",
        category: Category::Build,
        ty: SettingTy::List("set"),
        default: "[]",
        doc: "Stores with no setting of their own that `frank doctor` samples beside the built-in ones, one `[[doctor.extraStores]]` table each: `name` (its row and its key in `data/store-sizes.tsv`), `path` (`~` expands) and an optional `maxGb` that fails the row above it. A path that does not exist is skipped. Empty, the default, adds none.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.silentFaults.windowMinutes",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "60",
        doc: "Minutes back the `remote` row of `frank doctor` reads in the slot dir's `wait.log` (`gate.slotDir`), and the `lane-retro` row reads in `daemon.log`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.silentFaults.maxFallbackPct",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "10",
        doc: "The `remote` row fails when the share of build claims that fell back to this Mac (`fallback=local` rows over all claim rows in the window) is above this percent. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.silentFaults.sshTimeoutSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "5",
        doc: "Whole seconds bounding each ssh call the `ssh`, `peer-disk` and `memory` rows of `frank doctor` make to a `[machines.<name>]` machine: the connect, the keepalive and the whole call. It also bounds each `ps` read the silent-fault rows make. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.silentFaults.controlPersistSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "600",
        doc: "Seconds a `~/.ssh/cm-*` control socket may sit before the `ssh` row of `frank doctor` lists it as stale. It is only that stale-socket age, not a probe bound. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.silentFaults.minUnallocatedGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "1",
        doc: "GiB of unallocated space under which the `peer-disk` row of `frank doctor` fails a btrfs peer whose data or metadata chunks are also over `doctor.silentFaults.maxMetadataPct`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.silentFaults.maxMetadataPct",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "90",
        doc: "Percent of a btrfs peer's metadata allocation that may be used. The `peer-disk` row of `frank doctor` fails a peer above it. It is also the percent of data allocation used that counts as near full when unallocated space is under `doctor.silentFaults.minUnallocatedGb`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.silentFaults.scratchGlob",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "frank-*",
        doc: "Glob (`*` matches any run of characters) the `scratch` row of `frank doctor` matches against the entry names in `doctor.silentFaults.scratchDir`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.silentFaults.scratchScanSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "1",
        doc: "Whole seconds bounding one `scratch` row's mtime walk (`newest_and_git` scan) of `doctor.silentFaults.scratchDir`; a walk that reaches it stops, the entry's own mtime stands, and the row names the entry `unscanned (deadline)` instead of calling it stale. Does not bound ssh or `ps`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.silentFaults.scratchDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "/tmp",
        doc: "The directory the `scratch` row of `frank doctor` lists. Read as written; `~` is not expanded. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.silentFaults.reclaimScript",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "",
        doc: "The script the `scratch` row of `frank doctor` names in its fix line, run from the repository root with `--root`, `--glob`, `--stale-minutes`, `--min-mb 0`, the standing-state `--keep`s and `--delete`. Empty, the default, turns it off: the fix line is empty. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "doctor.silentFaults.staleMinutes",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "60",
        doc: "Minutes an entry matching `doctor.silentFaults.scratchGlob` may sit before the `scratch` row of `frank doctor` counts it stale, when no running process names its path in its command line (`ps -A -o args=`); whether a file under it is held open, or is a process's cwd, is decided at delete time by the tmp reclaim script and the scratch script's `clean`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let doctor = settings.get::<DoctorSettings>();
    let silent = &doctor.silent_faults;
    Some(match id {
        "doctor.daemonCpuPercent" => doctor.daemon_cpu_percent.to_string(),
        "doctor.silentFaults.windowMinutes" => silent.window_minutes.to_string(),
        "doctor.silentFaults.maxFallbackPct" => silent.max_fallback_pct.to_string(),
        "doctor.silentFaults.sshTimeoutSecs" => silent.ssh_timeout_secs.to_string(),
        "doctor.silentFaults.controlPersistSecs" => silent.control_persist_secs.to_string(),
        "doctor.silentFaults.minUnallocatedGb" => silent.min_unallocated_gb.to_string(),
        "doctor.silentFaults.maxMetadataPct" => silent.max_metadata_pct.to_string(),
        "doctor.silentFaults.scratchGlob" => silent.scratch_glob.clone(),
        "doctor.silentFaults.scratchScanSecs" => silent.scratch_scan_secs.to_string(),
        "doctor.silentFaults.scratchDir" => silent.scratch_dir.clone(),
        "doctor.silentFaults.reclaimScript" => silent.reclaim_script.clone(),
        "doctor.silentFaults.staleMinutes" => silent.stale_minutes.to_string(),
        "doctor.tmpMaxGb" => doctor.tmp_max_gb.to_string(),
        "doctor.gitStoreMaxGb" => doctor.git_store_max_gb.to_string(),
        "doctor.sessionsDbMaxGb" => doctor.sessions_db_max_gb.to_string(),
        "doctor.lanesMaxGb" => doctor.lanes_max_gb.to_string(),
        "doctor.laneTmpMaxGb" => doctor.lane_tmp_max_gb.to_string(),
        "doctor.storeWalkHours" => doctor.store_walk_hours.to_string(),
        "doctor.extraStores" => {
            let stores: Vec<String> = doctor
                .extra_stores
                .iter()
                .map(|store| match store.max_gb {
                    Some(max) => format!("{} = {} (maxGb {max})", store.name, store.path),
                    None => format!("{} = {}", store.name, store.path),
                })
                .collect();
            format!("[{}]", stores.join(", "))
        }
        "doctor.probeModels" => {
            let names = &doctor.probe_models;
            if names.is_empty() {
                "[]".to_owned()
            } else {
                format!("[{}]", names.join(", "))
            }
        }
        _ => return None,
    })
}

impl Group for DoctorSettings {
    type Doc = Settings;
    const KEY: &'static str = "doctor";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"daemonCpuPercent = 10
probeModels = []
tmpMaxGb = 10
gitStoreMaxGb = 20
sessionsDbMaxGb = 20
lanesMaxGb = 200
laneTmpMaxGb = 10
storeWalkHours = 6
extraStores = []
[silentFaults]
windowMinutes = 60
maxFallbackPct = 10
sshTimeoutSecs = 5
controlPersistSecs = 600
minUnallocatedGb = 1
maxMetadataPct = 90
scratchGlob = "frank-*"
scratchScanSecs = 1
scratchDir = "/tmp"
reclaimScript = ""
staleMinutes = 60
"#;
}
