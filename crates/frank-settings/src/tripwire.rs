use super::*;

/// Thresholds for `tools/tripwire.py`, the regression tripwire that flags a metric which jumped
/// against its recent baseline and names the changes near it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TripwireSettings {
    /// Factor over the baseline a window's value must reach to trip.
    pub ratio: f64,
    /// Gate step seconds a window must reach to trip.
    pub floor_secs: u32,
    /// cpu_busy (percent of the machine busy, from the kernel's CPU tick counters over about 2 s) a window must reach to trip.
    pub floor_cpu_busy: f64,
    /// Resident set in MiB (frank and daemon) a window must reach to trip.
    pub floor_rss_mb: u32,
    /// Swap in use in MiB a window must reach to trip.
    pub floor_swap_mb: u32,
    /// Landings in a window a window must reach to trip.
    pub floor_landings: u32,
    /// Hours of windows before a window that form its baseline.
    pub baseline_hours: u32,
    /// Samples a window and its baseline need before either can trip.
    pub min_samples: u32,
    /// Consecutive tripping windows that make one flag.
    pub confirm_windows: u32,
    /// Hours before a flag's time whose landings, installs and edits it names as suspects.
    pub suspect_hours: u32,
    /// The vault's Changes folder, read for instruction and settings edits. Empty reads none.
    pub changes_dir: String,
    /// Percent change over the best week that flags a regress.py metric for the regression check.
    pub regress_pct: f64,
    /// Samples the flagged week needs before the regression check posts its flag.
    pub regress_post_samples: u32,
    /// Distinct days the flagged week needs before the regression check posts its flag.
    pub regress_post_days: u32,
    /// Metric ids the regression check never posts: their change is a recording change, not a regression.
    pub regress_ignore: Vec<String>,
}

impl Default for TripwireSettings {
    fn default() -> Self {
        Self {
            ratio: 1.5,
            floor_secs: 60,
            floor_cpu_busy: 50.0,
            floor_rss_mb: 1000,
            floor_swap_mb: 1024,
            floor_landings: 5,
            baseline_hours: 6,
            min_samples: 5,
            confirm_windows: 2,
            suspect_hours: 2,
            changes_dir: String::new(),
            regress_pct: 20.0,
            regress_post_samples: 100,
            regress_post_days: 3,
            regress_ignore: [
                "tool.task.duration_p95",
                "seat.explorer.tokens_in",
                "seat.implementer.tokens_in",
                "seat.researcher.tokens_in",
            ]
            .map(str::to_owned)
            .to_vec(),
        }
    }
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "tripwire.ratio",
        category: Category::Build,
        ty: SettingTy::Float,
        default: "1.5",
        doc: "Factor over its baseline that a window's value must reach for the tripwire script to trip on it. Default `1.5`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.floorSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "60",
        doc: "Absolute floor in seconds: a gate step's window median must reach this for the tripwire script to trip on it, whatever the ratio. Default `60`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.floorCpuBusy",
        category: Category::Build,
        ty: SettingTy::Float,
        default: "50",
        doc: "Absolute floor for cpu_busy, the percent of the machine busy from the kernel's CPU tick counters over about 2 s: a window's median must reach this for the tripwire script to trip on it. Default `50`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.floorRssMb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Absolute floor in MiB for the frank and daemon resident sets: a window's median must reach this for the tripwire script to trip on it. Default `1000`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.floorSwapMb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "1024",
        doc: "Absolute floor in MiB for swap in use: a window's median must reach this for the tripwire script to trip on it. Default `1024`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.floorLandings",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "5",
        doc: "Absolute floor for landings in a window: the count must reach this for the tripwire script to trip on it. Default `5`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.baselineHours",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "6",
        doc: "Hours of windows before a window that form its baseline for the tripwire script. Default `6`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.minSamples",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "5",
        doc: "Samples a window and its baseline need before the tripwire script may trip on them. Default `5`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.confirmWindows",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "2",
        doc: "Consecutive tripping windows that the tripwire script needs before it writes one flag, stamped at the first of them. Default `2`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.suspectHours",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "2",
        doc: "Hours before a flag's time whose landings, installs and instruction or settings edits the tripwire script names as suspects. Default `2`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.changesDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The vault's Changes folder, e.g. `<vault>/Changes`, read by the tripwire script for instruction and settings edits to name as suspects. Empty reads no edits. Default empty. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.regressPct",
        category: Category::Build,
        ty: SettingTy::Float,
        default: "20",
        doc: "Percent change over the best week that flags a metric for the regression check, which runs on a timer only when the checks file has an entry for it. The checks file is the one the tripwire script reads: STANDING_CHECKS, else standing-checks.toml in the agent folder, else tools/standing-checks.toml. Default `20`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.regressPostSamples",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "100",
        doc: "Samples the flagged week needs before the regression check posts the flag: a week with fewer posts nothing. Default `100`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.regressPostDays",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "3",
        doc: "Distinct days the flagged week needs before the regression check posts the flag. Default `3`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tripwire.regressIgnore",
        category: Category::Build,
        ty: SettingTy::List("str"),
        default: r#"["tool.task.duration_p95", "seat.explorer.tokens_in", "seat.implementer.tokens_in", "seat.researcher.tokens_in"]"#,
        doc: "Metric ids the regression check never posts, because their change is a recording change, not a regression. Default: the four known artifacts. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let t = settings.get::<TripwireSettings>();
    Some(match id {
        "tripwire.ratio" => t.ratio.to_string(),
        "tripwire.floorSecs" => t.floor_secs.to_string(),
        "tripwire.floorCpuBusy" => t.floor_cpu_busy.to_string(),
        "tripwire.floorRssMb" => t.floor_rss_mb.to_string(),
        "tripwire.floorSwapMb" => t.floor_swap_mb.to_string(),
        "tripwire.floorLandings" => t.floor_landings.to_string(),
        "tripwire.baselineHours" => t.baseline_hours.to_string(),
        "tripwire.minSamples" => t.min_samples.to_string(),
        "tripwire.confirmWindows" => t.confirm_windows.to_string(),
        "tripwire.suspectHours" => t.suspect_hours.to_string(),
        "tripwire.changesDir" => t.changes_dir.clone(),
        "tripwire.regressPct" => t.regress_pct.to_string(),
        "tripwire.regressPostSamples" => t.regress_post_samples.to_string(),
        "tripwire.regressPostDays" => t.regress_post_days.to_string(),
        "tripwire.regressIgnore" => t.regress_ignore.join(", "),
        _ => return None,
    })
}

impl Group for TripwireSettings {
    type Doc = Settings;
    const KEY: &'static str = "tripwire";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"ratio = 1.5
floorSecs = 60
floorCpuBusy = 50
floorRssMb = 1000
floorSwapMb = 1024
floorLandings = 5
baselineHours = 6
minSamples = 5
confirmWindows = 2
suspectHours = 2
changesDir = ""
regressPct = 20
regressPostSamples = 100
regressPostDays = 3
regressIgnore = ["tool.task.duration_p95", "seat.explorer.tokens_in", "seat.implementer.tokens_in", "seat.researcher.tokens_in"]
"#;
}
