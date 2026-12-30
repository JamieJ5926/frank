use super::*;

// tools/install.sh reads this line with sed; doctor reads the settings key, whose default is this const.
pub const LAUNCH_AGENT_LABEL: &str = "com.frank.capacity-sample";

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapacitySettings {
    /// MiB of swap in use above which the capacity sampler records the top processes.
    pub swap_incident_mb: u32,
    /// MiB of resident set above which a frank process triggers the capacity sampler's record.
    pub frank_rss_incident_mb: u32,
    /// launchd Label of the capacity sampler. On macOS the plist is `$HOME/Library/LaunchAgents/<label>.plist`. Empty is refused by frank doctor. Global layer only.
    pub launch_agent_label: String,
    /// The capacity job's script, as the update worktree names it (`capacity.jobScript`). `frank doctor` checks the plist runs its copy in `<binDir>/tools`. Empty is refused by frank doctor.
    pub job_script: String,
    /// Hours of capacity.tsv RSS samples that `frank doctor`'s rss row and the rss section of `frank status --all` read for their trend. Global layer only.
    pub rss_trend_hours: u32,
}

impl Default for CapacitySettings {
    fn default() -> Self {
        Self {
            swap_incident_mb: 8000,
            frank_rss_incident_mb: 8000,
            launch_agent_label: LAUNCH_AGENT_LABEL.to_owned(),
            job_script: String::new(),
            rss_trend_hours: 24,
        }
    }
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "capacity.swapIncidentMb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "8000",
        doc: "When swap in use (vm.swapusage) is above this many MiB, the capacity sample script appends the top 10 processes by RSS to its .incident file. 0 records every sample that has any swap in use. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "capacity.frankRssIncidentMb",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "8000",
        doc: "When any frank process (installed, under test, or a scratch one) has a resident set above this many MiB, the capacity sample script appends the top 10 processes to its .incident file. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "capacity.launchAgentLabel",
        category: Category::Build,
        ty: SettingTy::Str,
        default: LAUNCH_AGENT_LABEL,
        doc: "launchd Label of the capacity sampler. On macOS the plist is `$HOME/Library/LaunchAgents/<label>.plist`. Empty is refused by frank doctor. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "capacity.jobScript",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The capacity job's script, a path in the update worktree (for example the capacity sample script). `frank doctor` checks that the capacity plist runs its copy under `update.binDir/tools`, and the install script writes the plist for it. Empty, the default, makes that check fail with a hint naming this key. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "capacity.rssTrendHours",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "24",
        doc: "Hours of capacity.tsv RSS samples that `frank doctor`'s rss row and the rss section of `frank status --all` read for their trend. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let capacity = settings.get::<CapacitySettings>();
    Some(match id {
        "capacity.swapIncidentMb" => capacity.swap_incident_mb.to_string(),
        "capacity.frankRssIncidentMb" => capacity.frank_rss_incident_mb.to_string(),
        "capacity.launchAgentLabel" => capacity.launch_agent_label.clone(),
        "capacity.jobScript" => capacity.job_script.clone(),
        "capacity.rssTrendHours" => capacity.rss_trend_hours.to_string(),
        _ => return None,
    })
}

impl Group for CapacitySettings {
    type Doc = Settings;
    const KEY: &'static str = "capacity";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"swapIncidentMb = 8000
frankRssIncidentMb = 8000
# install.sh and the SettingMeta default are LAUNCH_AGENT_LABEL in this file.
launchAgentLabel = "com.frank.capacity-sample"
jobScript = ""
rssTrendHours = 24
"#;
}
