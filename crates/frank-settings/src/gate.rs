use super::*;
use frank_fs::path_utils::resolve_under;
use std::sync::LazyLock;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GateSettings {
    /// The one Frank home: every key in [`HOME_DERIVED`] that still holds its shipped value takes
    /// its path under it. Empty means the agent directory's parent.
    pub home: String,
    pub root: String,
    pub slot_dir: String,
    pub slots: u32,
    #[serde(default = "default_disk_floor")]
    pub disk_floor_gb: u64,
    #[serde(default)]
    pub disk_floor_exempt_schedules: Vec<String>,
    #[serde(default = "default_scratch_status_rows")]
    pub scratch_status_rows: u64,
    #[serde(default = "default_scratch_unit_gb")]
    pub scratch_unit_gb: u64,
    #[serde(default = "default_cargo_threads")]
    pub cargo_threads: u64,
    pub landings_file: String,
    pub status_hours: u64,
    #[serde(default = "default_status_ready_wait_secs")]
    pub status_ready_wait_secs: u64,
    #[serde(default = "default_status_ready_cache_secs")]
    pub status_ready_cache_secs: u64,
    #[serde(default)]
    pub status_milestone: String,
    pub scratch_script: String,
    pub scratch_root: String,
    #[serde(default = "default_scratch_root_max_gb")]
    pub scratch_root_max_gb: u64,
    #[serde(default)]
    pub home_scratch_dir: String,
    #[serde(default)]
    pub home_scratch_max_gb: u64,
    #[serde(default)]
    pub native_cache_dir: String,
    #[serde(default)]
    pub native_cache_glob: String,
    #[serde(default)]
    pub native_cache_keep: u64,
    #[serde(default)]
    pub native_cache_recent_mins: u64,
    pub drain_script: String,
    pub cargo_runner: String,
    pub direct_runner: String,
    pub report_check: String,
    pub identity: String,
}

fn default_disk_floor() -> u64 {
    25
}

fn default_scratch_status_rows() -> u64 {
    12
}

fn default_scratch_unit_gb() -> u64 {
    5
}

fn default_scratch_root_max_gb() -> u64 {
    40
}

fn default_cargo_threads() -> u64 {
    0
}

fn default_status_ready_wait_secs() -> u64 {
    2
}

fn default_status_ready_cache_secs() -> u64 {
    300
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "gate.home",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The one Frank home every path key named by HOME_DERIVED takes its folder under, while that key still holds its shipped value: `gate.root` (`builds/land`), `gate.slotDir` (`builds/slots`), `lanes.targetDir` and `lanes.warmTargetDir` (`builds/land/target`), `update.binDir` (`bin`) and `lanes.retroLedger` (`agent/retros.tsv`). A value you set on one of those keys wins over this home. Empty, the default, is the agent directory's parent, so an agent folder inside `.frank` reads the `.frank` folder itself and no home path is written anywhere. A relative path resolves against the agent directory, and `~` expands. `frank config show` prints each derived key at the path it resolves to. Global layer only: one machine keeps its build state in one place.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.root",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "/tmp/frank-land",
        doc: "The gate directory the side panel's Gates tab reads: `.gate.lock` for the landing lock and the `*.log` receipts in `receipts/` (or in the directory itself when it has no `receipts/`) for recorded runs. the lander keeps its own state in the same default directory but writes `land.lock` and `install.lock` (the landing record and the gate-step log live beside `gate.landingsFile` in the agent data dir), none of which the tab reads, so the tab shows no landing lock or recorded run from it. The daemon feed's `activities` section reads `land.lock` and `install.lock` here, and the chat footer's `activity` segment draws them. A relative path resolves against the agent directory, and `~` expands. Global layer only: the tab reads one machine's gates.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.slotDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "/tmp/frank-build-slots",
        doc: "Where the Gates tab looks for the slot links the build-slot script writes: `.local-slots/slot-N`, each carrying the holding process as `<pid>:<epoch>`. The script takes its directory from `BUILD_SLOT_DIR` (default `/tmp/frank-build-slots`), not from this setting, so move both together. Same path rules as `gate.root`. The daemon feed's `activities` section reads the live slot directories here, holder and remote marker included, for the chat footer's `activity` segment. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.diskFloorGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "25",
        doc: "Free GiB under which the daemon refuses to admit a lane and `frank doctor` fails its disk check. Admission (`frank lane spawn`, the `task` tool, an auto-revive, `frank lane revive <id>`) reads the volume `lanes.workspaceDir` is on, measured on the nearest existing parent when the dir is not made yet; `frank doctor` reads the gate lock dir's volume; the pool refill (`lanes.refill`) reads the build slot dir's volume. A refused spawn starts nothing and leaves no lane row. A refused auto-revive is not retried: the lane stays failed until `frank lane revive <id>`. 0 turns the admission check off. A restart reads the `lanes.workspaceDir` volume once against this floor: under it the restart resumes no lane, every revivable lane settles revivable, and `frank lane revive --batch` launches none. The local build gate reads its own floor from `BUILD_DISK_FLOOR_GB` (default 15) and not this key; a remote claim reads this key as the free-space floor of the machine it routes to (`build.remote.machine`, or `build.remote.routeDarwin` / `routeLinux` for that target) unless that machine's `buildDiskFloorGb` row sets one, prunes its least-recently-used holder targets while the free space is under it, and refuses with `why=remote-disk-full` when still under it. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.diskFloorExemptSchedules",
        category: Category::Build,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Schedule ids whose daemon fires are admitted under `gate.diskFloorGb`, so a scheduled reclaim can run when the disk is full. A fire of a listed schedule skips only the disk-floor refusal; every other spawn is still refused under the floor. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.scratchStatusRows",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "12",
        doc: "Candidates the doctor scratch row takes from the scratch script's `status` before it stops and prints an over-N-rows line: past N, the first N are sized (SIZE rows) and none is judged; a whole number of at least 1. A status run with no bound judges every candidate.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.scratchUnitGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "5",
        doc: "Size in GiB above which a scratch unit gets a BIG line in the scratch script's `status`: a unit whose bytes exceed N GiB is marked BIG. A whole number. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.cargoThreads",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "0",
        doc: "Total cargo threads the local build slots hold at once, the most the CPU budget allows. 0 is the core count. The budget is the cores less the reserve in `$BUILD_SLOT_DIR/cpu-reserve`, and never more than this value. A claim takes what the budget has free, at most `$BUILD_SLOT_DIR/claim-jobs`. A caller that sets `CARGO_BUILD_JOBS` takes the lower of its value and that. `frank build remote print` hands the value to the build-slot script as `BUILD_CARGO_THREADS`, and that env var, when set, overrides the print. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.slots",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "12",
        doc: "How many build slots the Gates tab lists. The script's pool is the whole number of 1 to 9 digits in `$BUILD_SLOT_DIR/slots` when that file exists (a file that holds anything else, 0 included, exits 64) (write it atomically, a temp file then `mv` over it, to set the pool for every caller; remove it to fall back), else the core count at runtime, not this key. 12 is that count on the host the default was measured on. No caller's env sets the pool: `BUILD_SLOTS` and `CARGO_BUILD_JOBS` do not. The refill does not read this key or the pool file: it does not count build slots (an earlier issue). This key sizes only the Gates tab. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.landingsFile",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "data/landings.tsv",
        doc: "The landing record `frank status` reads: one tab-separated row per landing (`time`, `unit`, `sha`, `duration`, `kind`, `issues`, `review`, `rss`, `hold`, `install`, `gated`, `metric`, `direction`, `before`, `observable`, `after`, `verdict`, `lane`) that the landers append to. `lane` is the lane that reported the gated head as READY, or `-`. `gated` is the sha the gate ran, the READY head before a merge (empty for old rows). `rss` is the bench's idle footprint for the landed build, read from `ramp-bench.tsv` (the landing runs no measure), or `-` when the bench has not run on that tree (see docs/usage.md); the `RSS-RISE` check compares the build's footprint with the previous figured landing's, using the build's own spread. The default keeps it in the agent data dir, which survives a reboot; the script writes `landings.tsv` and `gate-steps.tsv` into `${FRANK_CODING_AGENT_DIR:-~/.frank/agent}/data` and reads no path setting, so move both together when you set this. A relative path resolves against the agent directory, and `~` expands. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.statusHours",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "12",
        doc: "How many hours back `frank status` looks for settled lanes, landings and unmerged `fix/*` branches. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.statusReadyWaitSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "2",
        doc: "How many seconds `frank status` waits for the ready-branch scan (the drain script, the GREEN branches not on master) before it prints the line `ready branches: scanning` and moves on. The scan keeps running after `frank status` returns; the next call starts its own. 0 prints the scanning line without waiting. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.statusReadyCacheSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "300",
        doc: "How old, in seconds, the cached ready-branch scan may be before `frank status` starts a fresh one (the drain script, the GREEN branches not on master). The cache is `ready-branches-<N>h.txt` beside `gate.landingsFile`, N being `gate.statusHours`. A call with a fresh cache reads it and runs no scan. A failed scan is recorded beside the cache as `ready-branches-<N>h.failed` with the script's stderr, and that failure is reused for the same window: a call inside it runs no scan and reports `scan failed` with the error's first line. 0 makes every call start a scan. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.statusMilestone",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "",
        doc: "The GitHub milestone whose issues, and the chat asks, are the rows of `frank status --asks`. Empty, the default, names none, and that command says so. `gh` finds the repository from the project directory.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.scratchScript",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The scratch script: the `frank doctor` scratch row runs it with its `status` verb, and the shell runs its `clean` verbs, with the dry-run flag `-n` and without it. Empty, the default, leaves the doctor row out. A relative path resolves against the directory the command runs in.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.scratchRoot",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The scratch root the scratch script works in, read through `frank config show`. Empty, the default, makes the script print `scratch root: not configured` and exit 0. A relative path resolves against the directory the command runs in, and `~` expands.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.scratchRootMaxGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "40",
        doc: "Total size in GiB the scratch root may hold: the scratch script removes the oldest units past this bound. 0 leaves the root unbounded. Global layer only.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.homeScratchDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "A home scratch directory the scratch script also keeps under `gate.homeScratchMaxGb`. Empty, the default, names none. A relative path resolves against the directory the command runs in, and `~` expands.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.homeScratchMaxGb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "0",
        doc: "Total size in GiB `gate.homeScratchDir` may hold: the scratch script removes the oldest entries past this bound. 0 leaves it unbounded.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.nativeCacheDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "A native cache directory (for example a compiler or toolchain cache) the scratch script keeps trimmed. Empty, the default, names none. A relative path resolves against the directory the command runs in, and `~` expands.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.nativeCacheGlob",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "",
        doc: "The glob of entries under `gate.nativeCacheDir` the scratch script keeps: entries the glob names are trimmed to `gate.nativeCacheKeep` newest, sparing any touched within `gate.nativeCacheRecentMins` minutes. Empty names no entries to trim.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.nativeCacheKeep",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "0",
        doc: "How many newest entries matching `gate.nativeCacheGlob` under `gate.nativeCacheDir` the scratch script keeps; older ones are removed. 0 keeps none past the recent window.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.nativeCacheRecentMins",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "0",
        doc: "Minutes a native cache entry matching `gate.nativeCacheGlob` is spared however old it ranks, counted from its newest mtime. 0 spares nothing on recency.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.drainScript",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The script `frank status` runs with no argument to list the GREEN branches not on master (the ready-branch scan). Empty, the default, skips the scan, and `frank status` says the scan is not configured. A relative path resolves against the directory the command runs in.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.cargoRunner",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "",
        doc: "The runner words the generic gate puts before `cargo` in each cargo step of `frank-factory gate`, for example the build-slot script and its holder (`{gate}` in it is replaced per gate run with the head's short sha and the process id), so the compile queues through the build machines. Empty, the default, runs cargo directly on this machine, through `gate.directRunner` when that is set. With no `--cargo-runner` flag, the gate reads this value from the trunk's `.frank/settings.toml` after the fetch; a leading `~/` expands to HOME; it is split on whitespace, so a path with a space cannot be named. A relative path resolves against the directory the gate runs in.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.directRunner",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "",
        doc: "The script a direct cargo step of `frank-factory gate` runs through, one whose profile argv has no `{runner}` element or whose runner words are empty. The gate runs it as `<script> gate-<pid> cargo ...`, so direct gates share the machine's build queue. Empty, the default, runs cargo itself. Read from the trunk's `.frank/settings.toml` the same way as `gate.cargoRunner`; a leading `~/` expands to HOME, and a relative path resolves against the gated worktree.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.reportCheck",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The script `frank land` and `frank-factory land` run on each head they land, as `<script> <sha> [<branch>]`, to refuse a head whose lane report says its done-when did not run. Exit 0 lands the head, exit 4 lands a head that no lane reported, and any other exit refuses it with the script's output. Empty, the default, checks no report. Read from the trunk's `.frank/settings.toml`, and the script is the trunk's own copy, so the path must be under `tools/`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "gate.identity",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "",
        doc: "The commit identity the gate stamps on the commits it makes, in the form `Name <email>`, read from the trunk's `.frank/settings.toml` `gate` table the same way as `gate.cargoRunner`: the merge commits it makes in its throwaway clone, any commit a profile step commits there, and the green-record commit. Empty, the default, inherits the global git identity, as the gate has always done. A value that is not exactly one `<...>` with a nonempty name and a nonempty email with no whitespace (spaces in the name are allowed) is refused, naming this key.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "gate.home" => settings.get::<GateSettings>().home.clone(),
        "gate.root" => derived_value(settings, "gate.root"),
        "gate.slotDir" => derived_value(settings, "gate.slotDir"),
        "gate.slots" => settings.get::<GateSettings>().slots.to_string(),
        "gate.diskFloorGb" => settings.get::<GateSettings>().disk_floor_gb.to_string(),
        "gate.diskFloorExemptSchedules" => settings
            .get::<GateSettings>()
            .disk_floor_exempt_schedules
            .join(","),
        "gate.scratchStatusRows" => settings
            .get::<GateSettings>()
            .scratch_status_rows
            .to_string(),
        "gate.scratchUnitGb" => settings.get::<GateSettings>().scratch_unit_gb.to_string(),
        "gate.cargoThreads" => settings.get::<GateSettings>().cargo_threads.to_string(),
        "gate.landingsFile" => settings.get::<GateSettings>().landings_file.clone(),
        "gate.statusHours" => settings.get::<GateSettings>().status_hours.to_string(),
        "gate.statusReadyWaitSecs" => settings
            .get::<GateSettings>()
            .status_ready_wait_secs
            .to_string(),
        "gate.statusReadyCacheSecs" => settings
            .get::<GateSettings>()
            .status_ready_cache_secs
            .to_string(),
        "gate.statusMilestone" => settings.get::<GateSettings>().status_milestone.clone(),
        "gate.scratchScript" => settings.get::<GateSettings>().scratch_script.clone(),
        "gate.scratchRoot" => settings.get::<GateSettings>().scratch_root.clone(),
        "gate.scratchRootMaxGb" => settings.get::<GateSettings>().scratch_root_max_gb.to_string(),
        "gate.homeScratchDir" => settings.get::<GateSettings>().home_scratch_dir.clone(),
        "gate.homeScratchMaxGb" => settings.get::<GateSettings>().home_scratch_max_gb.to_string(),
        "gate.nativeCacheDir" => settings.get::<GateSettings>().native_cache_dir.clone(),
        "gate.nativeCacheGlob" => settings.get::<GateSettings>().native_cache_glob.clone(),
        "gate.nativeCacheKeep" => settings.get::<GateSettings>().native_cache_keep.to_string(),
        "gate.nativeCacheRecentMins" => settings
            .get::<GateSettings>()
            .native_cache_recent_mins
            .to_string(),
        "gate.drainScript" => settings.get::<GateSettings>().drain_script.clone(),
        "gate.cargoRunner" => settings.get::<GateSettings>().cargo_runner.clone(),
        "gate.directRunner" => settings.get::<GateSettings>().direct_runner.clone(),
        "gate.reportCheck" => settings.get::<GateSettings>().report_check.clone(),
        "gate.identity" => settings.get::<GateSettings>().identity.clone(),
        _ => return None,
    })
}

impl Group for GateSettings {
    type Doc = Settings;
    const KEY: &'static str = "gate";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"home = ""
root = "/tmp/frank-land"
slotDir = "/tmp/frank-build-slots"
slots = 12
diskFloorGb = 25
diskFloorExemptSchedules = []
scratchStatusRows = 12
scratchUnitGb = 5
cargoThreads = 0
landingsFile = "data/landings.tsv"
statusHours = 12
statusReadyWaitSecs = 2
statusReadyCacheSecs = 300
statusMilestone = ""
scratchScript = ""
scratchRoot = ""
scratchRootMaxGb = 40
homeScratchDir = ""
homeScratchMaxGb = 0
nativeCacheDir = ""
nativeCacheGlob = ""
nativeCacheKeep = 0
nativeCacheRecentMins = 0
drainScript = ""
cargoRunner = ""
directRunner = ""
reportCheck = ""
identity = ""
"#;
}

/// Whether `identity` is a `gate.identity` value the gate accepts: empty (inherit the global git
/// identity), or exactly one `<...>` with a nonempty trimmed name and a nonempty trimmed email
/// with no whitespace, and nothing but whitespace after the `>`. The same condition the
/// frank-build trunk loader enforces in `parse_identity`, so a value that passes here is a value
/// the gate accepts.
pub fn check_identity(identity: &str) -> Result<()> {
    let value = identity.trim();
    if value.is_empty() {
        return Ok(());
    }
    let message = format!(
        "gate.identity must be `Name <email>` with exactly one `<...>` and a nonempty name and a nonempty email with no whitespace, got {value:?}"
    );
    ensure!(
        value.matches('<').count() == 1 && value.matches('>').count() == 1,
        "{message}"
    );
    let Some((name, rest)) = value.split_once('<') else {
        bail!("{message}");
    };
    let Some((email, after)) = rest.split_once('>') else {
        bail!("{message}");
    };
    let (name, email) = (name.trim(), email.trim());
    ensure!(
        !name.is_empty()
            && !email.is_empty()
            && !email.contains(char::is_whitespace)
            && after.trim().is_empty(),
        "{message}"
    );
    Ok(())
}

/// One path key that derives from the one Frank home: the key `frank config show` names, and the
/// folders it takes under the home.
pub struct HomeDerived {
    pub key: &'static str,
    pub parts: &'static [&'static str],
}

/// Every key that derives from `gate.home`, so one home moves them all. A key's shipped value is
/// read from its own group's `DEFAULTS` text ([`shipped`]), so no default is written twice.
pub const HOME_DERIVED: &[HomeDerived] = &[
    HomeDerived {
        key: "gate.root",
        parts: &["builds", "land"],
    },
    HomeDerived {
        key: "gate.slotDir",
        parts: &["builds", "slots"],
    },
    HomeDerived {
        key: "lanes.targetDir",
        parts: &["builds", "land", "target"],
    },
    HomeDerived {
        key: "lanes.warmTargetDir",
        parts: &["builds", "land", "target"],
    },
    HomeDerived {
        key: "update.binDir",
        parts: &["bin"],
    },
    HomeDerived {
        key: "lanes.retroLedger",
        parts: &["agent", "retros.tsv"],
    },
];

/// Each derived key's shipped value, parsed once from the three groups' `DEFAULTS` text: the value a
/// key holds when no layer set it, which counts as unset so the home decides that key.
static SHIPPED: LazyLock<std::collections::BTreeMap<&'static str, String>> = LazyLock::new(|| {
    let mut shipped = std::collections::BTreeMap::new();
    for (group, text) in [
        (GateSettings::KEY, GateSettings::DEFAULTS),
        (
            crate::lanes::LanesSettings::KEY,
            crate::lanes::LanesSettings::DEFAULTS,
        ),
        (
            crate::update::UpdateSettings::KEY,
            crate::update::UpdateSettings::DEFAULTS,
        ),
    ] {
        let Ok(table) = toml::from_str::<toml::Table>(text) else {
            continue;
        };
        for row in HOME_DERIVED {
            let Some(field) = row
                .key
                .strip_prefix(group)
                .and_then(|rest| rest.strip_prefix('.'))
            else {
                continue;
            };
            if let Some(value) = table.get(field).and_then(toml::Value::as_str) {
                shipped.insert(row.key, value.to_owned());
            }
        }
    }
    shipped
});

/// The shipped value of a derived key, the value that counts as unset.
fn shipped(key: &str) -> &'static str {
    SHIPPED.get(key).map_or("", String::as_str)
}

/// The folders a derived key takes under the home, as one path.
fn parts(row: &HomeDerived) -> std::path::PathBuf {
    row.parts
        .iter()
        .fold(std::path::PathBuf::new(), |path, part| path.join(part))
}

/// The value a derived key holds before the home decides it: the user's value, or the shipped one.
fn configured<'a>(settings: &'a Settings, key: &str) -> &'a str {
    match key {
        "gate.root" => settings.get::<GateSettings>().root.trim(),
        "gate.slotDir" => settings.get::<GateSettings>().slot_dir.trim(),
        "lanes.targetDir" => settings
            .get::<crate::lanes::LanesSettings>()
            .target_dir
            .trim(),
        "lanes.warmTargetDir" => settings
            .get::<crate::lanes::LanesSettings>()
            .warm_target_dir
            .trim(),
        "lanes.retroLedger" => settings
            .get::<crate::lanes::LanesSettings>()
            .retro_ledger
            .trim(),
        "update.binDir" => settings
            .get::<crate::update::UpdateSettings>()
            .bin_dir
            .trim(),
        _ => "",
    }
}

/// The one Frank home: the `gate.home` value with `~` expanded and a relative path taken under the
/// agent directory, else the agent directory's parent, so a machine that sets no home keeps `agent`
/// beside its build state.
pub fn home(settings: &Settings, agent_dir: &std::path::Path) -> Result<std::path::PathBuf> {
    let configured = settings.get::<GateSettings>().home.trim();
    if configured.is_empty() {
        return Ok(agent_dir.parent().unwrap_or(agent_dir).to_path_buf());
    }
    resolve_under(agent_dir, configured, "", "gate.home")
}

/// `key`'s path from the home, or `None` when no home is set or the user set the key.
pub fn derived(
    settings: &Settings,
    agent_dir: &std::path::Path,
    key: &str,
) -> Result<Option<std::path::PathBuf>> {
    let Some(row) = HOME_DERIVED.iter().find(|row| row.key == key) else {
        return Ok(None);
    };
    if settings.get::<GateSettings>().home.trim().is_empty()
        || configured(settings, key) != shipped(key)
    {
        return Ok(None);
    }
    Ok(Some(home(settings, agent_dir)?.join(parts(row))))
}

/// The value `frank config show` prints for a derived key: the user's value, else `<home>/<subdir>`
/// once a home is set, else the key's shipped value.
pub fn derived_value(settings: &Settings, key: &str) -> String {
    let current = configured(settings, key);
    let home = settings.get::<GateSettings>().home.trim();
    let Some(row) = HOME_DERIVED.iter().find(|row| row.key == key) else {
        return current.to_owned();
    };
    if !home.is_empty() && current == shipped(key) {
        return format!("{}/{}", home.trim_end_matches('/'), row.parts.join("/"));
    }
    current.to_owned()
}

/// The slot directory resolved the way every path row resolves: `~` expands, a relative path
/// sits against the agent directory, and an unset value falls to `build-slots` under it.
pub fn slot_dir(settings: &Settings, agent_dir: &std::path::Path) -> Result<std::path::PathBuf> {
    if let Some(dir) = derived(settings, agent_dir, "gate.slotDir")? {
        return Ok(dir);
    }
    resolve_under(
        agent_dir,
        &settings.get::<GateSettings>().slot_dir,
        "build-slots",
        "gate.slotDir",
    )
}

/// The gate root resolved the same way, where `tools/land-branch.sh` keeps `land.lock` and
/// `install.lock` and the landing receipts. The default is `/tmp/frank-land` (`root` above), or
/// `builds/land` under `gate.home` once a home is set.
pub fn root(settings: &Settings, agent_dir: &std::path::Path) -> Result<std::path::PathBuf> {
    if let Some(dir) = derived(settings, agent_dir, "gate.root")? {
        return Ok(dir);
    }
    resolve_under(
        agent_dir,
        &settings.get::<GateSettings>().root,
        "frank-land",
        "gate.root",
    )
}

/// The gate-step ledger `tools/land-branch.sh` appends to: `data/gate-steps.tsv` under the agent directory.
pub fn steps_file(agent_dir: &std::path::Path) -> std::path::PathBuf {
    agent_dir.join("data").join("gate-steps.tsv")
}
