use super::*;
use super::build::BuildSettings;
use super::lanes::LanesSettings;
use super::remote::{LOCAL, MachinesSettings};
use serde::Serialize;

/// The keys one `[balance.modelServers.<name>]` row holds, spelled as the settings file spells them.
pub const MODEL_SERVER_FIELDS: &[&str] = &["machine", "provider", "share"];

/// One configured model server: the machine and provider it serves and its share of model work.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelServer {
    pub machine: String,
    pub provider: String,
    pub share: f64,
}

/// The pattern below stops compiling when a field is added to `ModelServer` or renamed.
const _: fn(&ModelServer) = |row| {
    let ModelServer {
        machine: _,
        provider: _,
        share: _,
    } = row;
};

/// The keys one `[balance.inference.<name>]` row holds, spelled as the settings file spells them.
pub const INFERENCE_FIELDS: &[&str] = &[
    "machine",
    "process",
    "laneSlots",
    "buildSlots",
    "cpuReserve",
    "ramGb",
    "buildNice",
];

/// One inference server sharing a machine's resources. When two rows on one machine both match,
/// the lane cap is the min of their `laneSlots`, the build cap is the min of their `buildSlots`,
/// cpu and RAM claims are summed by the existing probe sum (one claim per matched row, holder
/// `inference:<row-name>`), and build nice is the max of their `buildNice`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct InferenceServer {
    pub machine: String,
    pub process: String,
    pub lane_slots: u32,
    pub build_slots: u32,
    pub cpu_reserve: u32,
    pub ram_gb: u32,
    pub build_nice: u32,
}

impl Default for InferenceServer {
    fn default() -> Self {
        Self {
            machine: String::new(),
            process: String::new(),
            lane_slots: 0,
            build_slots: 0,
            cpu_reserve: 0,
            ram_gb: 0,
            build_nice: 10,
        }
    }
}

/// The pattern below stops compiling when a field is added to `InferenceServer` or renamed.
const _: fn(&InferenceServer) = |row| {
    let InferenceServer {
        machine: _,
        process: _,
        lane_slots: _,
        build_slots: _,
        cpu_reserve: _,
        ram_gb: _,
        build_nice: _,
    } = row;
};

/// The `[balance.local]` table: the numbers `tools/build-slot.sh` runs the local build pool by.
/// Every key is read through `frank config show`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct LocalSettings {
    /// Local build claims at once (the pool size), at least 1. `None` when no layer sets it.
    pub slots: Option<u32>,
    /// Cores kept out of the local cargo-thread budget. `None` when no layer sets it.
    pub cpu_reserve: Option<u32>,
    /// Most cargo jobs one local build claim takes from the budget, at least 1.
    pub claim_jobs: u32,
    /// Most gate coordinators that hold a local build slot at once, at least 1. `None` when no
    /// layer sets it.
    pub coord_slots: Option<u32>,
    /// `nice` level local builds run at, 0 to 19; 0 turns it off.
    pub nice: u32,
    /// `ionice` best-effort level local builds run at on Linux, 0 to 7.
    pub ionice: u32,
}

impl Default for LocalSettings {
    fn default() -> Self {
        Self {
            slots: None,
            cpu_reserve: None,
            claim_jobs: 6,
            coord_slots: None,
            nice: 10,
            ionice: 7,
        }
    }
}

/// The `[balance]` settings table: its `modelServers` and `inference` rows, keyed by row name, the
/// `local` build pool numbers and the numbers the daemon's balancer loop runs by. `modelServers`
/// and `inference` are empty by default; there is no built-in row.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct ModelServersSettings {
    model_servers: BTreeMap<String, ModelServer>,
    inference: BTreeMap<String, InferenceServer>,
    local: LocalSettings,
    /// Seconds between two samples of every machine; 0 turns the balancer off.
    pub sample_secs: u64,
    /// One-minute load per core at or above which the balancer holds a machine.
    pub hold_high_load_per_core: f64,
    /// One-minute load per core below which the hold ends. Below the high mark, so a load that
    /// sits near one mark does not switch the hold on and off.
    pub hold_low_load_per_core: f64,
}

impl Default for ModelServersSettings {
    fn default() -> Self {
        Self {
            model_servers: BTreeMap::new(),
            inference: BTreeMap::new(),
            local: LocalSettings::default(),
            sample_secs: 15,
            hold_high_load_per_core: 2.0,
            hold_low_load_per_core: 1.5,
        }
    }
}

impl ModelServersSettings {
    /// Every configured model server row, by row name, in name order.
    pub fn rows(&self) -> &BTreeMap<String, ModelServer> {
        &self.model_servers
    }

    /// Every configured inference server row, by row name, in name order.
    pub fn inference(&self) -> &BTreeMap<String, InferenceServer> {
        &self.inference
    }
}

impl Group for ModelServersSettings {
    type Doc = Settings;
    const KEY: &'static str = "balance";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = "";
}

/// The local pool size a settings layer set; `None` when no layer sets `balance.local.slots`,
/// and `tools/build-slot.sh` then takes the core count.
pub fn configured_local_slots(settings: &Settings) -> Option<usize> {
    let slots = settings.get::<ModelServersSettings>().local.slots?;
    usize::try_from(slots).ok()
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let balance = settings.get::<ModelServersSettings>();
    let or_unset =
        |number: Option<u32>| number.map_or_else(|| "unset".to_owned(), |n| n.to_string());
    Some(match id {
        "balance.modelServers" => {
            let servers: BTreeMap<&str, serde_json::Value> = balance
                .model_servers
                .iter()
                .map(|(name, server)| {
                    let row = serde_json::json!({
                        "machine": server.machine,
                        "provider": server.provider,
                        "share": server.share,
                    });
                    (name.as_str(), row)
                })
                .collect();
            serde_json::to_string(&servers).unwrap_or_else(|_| "{}".to_owned())
        }
        "balance.inference" => {
            serde_json::to_string(&balance.inference).unwrap_or_else(|_| "{}".to_owned())
        }
        "balance.local.slots" => or_unset(balance.local.slots),
        "balance.local.cpuReserve" => or_unset(balance.local.cpu_reserve),
        "balance.local.claimJobs" => balance.local.claim_jobs.to_string(),
        "balance.local.coordSlots" => or_unset(balance.local.coord_slots),
        "balance.local.nice" => balance.local.nice.to_string(),
        "balance.local.ionice" => balance.local.ionice.to_string(),
        "balance.sampleSecs" => balance.sample_secs.to_string(),
        "balance.holdHighLoadPerCore" => balance.hold_high_load_per_core.to_string(),
        "balance.holdLowLoadPerCore" => balance.hold_low_load_per_core.to_string(),
        _ => return None,
    })
}

/// Checks the `balance.local` numbers the local build pool runs by and the balancer loop's numbers.
/// `tools/build-slot.sh` reads the `local` ones from `frank config show`, so a load refusing an
/// out-of-range value keeps the script from seeing one.
pub fn check(settings: &Settings) -> Result<()> {
    let balance = settings.get::<ModelServersSettings>();
    let local = &balance.local;
    ensure!(
        local.slots != Some(0),
        "balance.local.slots must be at least 1, got 0"
    );
    ensure!(
        local.claim_jobs >= 1,
        "balance.local.claimJobs must be at least 1, got {}",
        local.claim_jobs
    );
    ensure!(
        local.coord_slots != Some(0),
        "balance.local.coordSlots must be at least 1, got 0"
    );
    ensure!(
        local.nice <= 19,
        "balance.local.nice must be 0 to 19, got {}",
        local.nice
    );
    ensure!(
        local.ionice <= 7,
        "balance.local.ionice must be 0 to 7, got {}",
        local.ionice
    );
    ensure!(
        balance.sample_secs == 0 || (5..=3600).contains(&balance.sample_secs),
        "balance.sampleSecs must be 0 or from 5 to 3600, got {}",
        balance.sample_secs
    );
    let high = balance.hold_high_load_per_core;
    let low = balance.hold_low_load_per_core;
    ensure!(
        high.is_finite() && high > 0.0,
        "balance.holdHighLoadPerCore must be finite and above 0, got {high}"
    );
    ensure!(
        low.is_finite() && low > 0.0,
        "balance.holdLowLoadPerCore must be finite and above 0, got {low}"
    );
    ensure!(
        low < high,
        "balance.holdLowLoadPerCore must be below balance.holdHighLoadPerCore ({high}), got {low}"
    );
    let machines = settings.get::<MachinesSettings>();
    let remote_build = &settings.get::<BuildSettings>().remote;
    let lanes_max_total = settings.get::<LanesSettings>().max_total;
    for (name, row) in &balance.inference {
        ensure!(
            !row.process.is_empty()
                && !row.process.contains('/')
                && !row.process.chars().any(char::is_whitespace),
            "balance.inference.{name}.process must be a non-empty basename without '/' or whitespace, got {:?}",
            row.process
        );
        let machine = if row.machine == LOCAL {
            None
        } else {
            Some(machines.get(&row.machine).ok_or_else(|| {
                anyhow::anyhow!(
                    "balance.inference.{name}.machine must be `local` or a `[machines.<name>]` row, got {}",
                    row.machine
                )
            })?)
        };
        ensure!(
            row.lane_slots >= 1,
            "balance.inference.{name}.laneSlots must be at least 1, got {}",
            row.lane_slots
        );
        let lane_cap = match &machine {
            Some(machine) => Some(u64::from(machine.slots)),
            None if lanes_max_total > 0 => Some(lanes_max_total as u64),
            None => None,
        };
        if let Some(cap) = lane_cap {
            ensure!(
                u64::from(row.lane_slots) <= cap,
                "balance.inference.{name}.laneSlots must not exceed {cap}, got {}",
                row.lane_slots
            );
        }
        ensure!(
            row.build_slots >= 1,
            "balance.inference.{name}.buildSlots must be at least 1, got {}",
            row.build_slots
        );
        let build_cap = match &machine {
            Some(machine) => Some(remote_build.slots_on(Some(machine))),
            // The local runtime slot count is not a settings value when balance.local.slots is unset.
            None => local.slots,
        };
        if let Some(cap) = build_cap {
            ensure!(
                row.build_slots <= cap,
                "balance.inference.{name}.buildSlots must not exceed {cap}, got {}",
                row.build_slots
            );
        }
        ensure!(
            row.build_nice <= 19,
            "balance.inference.{name}.buildNice must be 0 to 19, got {}",
            row.build_nice
        );
    }
    Ok(())
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "balance.modelServers",
        category: Category::Daemon,
        ty: SettingTy::Table("server"),
        default: "{}",
        doc: "Model servers a balance places model work on, one `[balance.modelServers.<name>]` table each with `machine` (the `[machines.<name>]` row the server runs on), `provider` (the provider id the server serves) and `share` (its share of model work). Each row adds one `model_share` resource to the machine its `machine` names; a `machine` that is neither `local` nor a `[machines.<name>]` row is an error. Empty by default; there is no built-in row. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "balance.inference",
        category: Category::Daemon,
        ty: SettingTy::Table("server"),
        default: "{}",
        doc: "Inference servers sharing machine resources, one `[balance.inference.<name>]` table each with `machine` (`local` or a `[machines.<name>]` row name), `process` (the exact process basename to match), `laneSlots` (lane cap, at least 1 and within the machine's lane slots), `buildSlots` (build cap, at least 1 and within the machine's build slots), `cpuReserve`, `ramGb` and `buildNice` (0 to 19, default 10). When two rows on one machine both match, the lane cap is the min of their laneSlots, the build cap the min of their buildSlots, cpu/RAM claims are summed (one claim per matched row, holder `inference:<row-name>`), and build nice is the max of their buildNice. Empty by default. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "balance.local.slots",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "unset",
        doc: "How many local build claims the build-slot script runs at once (its pool). At least 1. Unset means the host core count. Not the same as `devices.local`, the device roster's slot count for this machine. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "balance.local.cpuReserve",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "unset",
        doc: "Cores kept out of the local cargo-thread budget: the budget is the host core count less this reserve. Unset means a quarter of the cores, rounded up, and at least 2. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "balance.local.claimJobs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "6",
        doc: "Most cargo jobs one local build claim takes from the budget. At least 1. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "balance.local.coordSlots",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "unset",
        doc: "Most gate coordinators (class `coord`) that hold a local build slot at once; the build-slot script caps it at one less than `balance.local.slots` while another slot exists. At least 1. Unset means half the pool size, rounded down, and at least 1, under the same cap. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "balance.local.nice",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "10",
        doc: "The `nice` level local builds run at, 0 to 19; 0 turns it off. On Linux the build also runs under `ionice -c2 -n balance.local.ionice` where `ionice` exists; macOS has no ionice and the build is only niced. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "balance.local.ionice",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "7",
        doc: "The `ionice` best-effort level (`ionice -c2 -n`) local builds run at on Linux, 0 to 7. Used only while `balance.local.nice` is above 0 and the host has `ionice`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "balance.sampleSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "15",
        doc: "How often, in seconds, the daemon samples every machine's load, memory, build slots, queue and lanes. 0 turns the balancer off; otherwise 5 to 3600. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "balance.holdHighLoadPerCore",
        category: Category::Daemon,
        ty: SettingTy::Float,
        default: "2",
        doc: "The one-minute load per core at or above which new lanes prefer any other machine. Above 0. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "balance.holdLowLoadPerCore",
        category: Category::Daemon,
        ty: SettingTy::Float,
        default: "1.5",
        doc: "The load per core below which a machine's hold ends. Above 0 and below `balance.holdHighLoadPerCore`; the gap between the two marks is what stops the hold flapping. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];
