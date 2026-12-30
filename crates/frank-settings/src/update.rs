use super::*;

/// The prefix of the error line a daemon returns when a non-forced `frank daemon reload` is deferred
/// by its loaded `update.install` policy; the CLI prints it after `frank: `.
pub const RELOAD_DEFERRED_PREFIX: &str = "reload deferred, still serving: ";

/// When a landing installs the binaries, from `update.install`. `Quiet` installs only while no turn or
/// lane runs, and the daemon holds its own exec while one runs; `Manual` installs nothing from a landing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstallPolicy {
    EachLanding,
    Quiet,
    Manual,
}

impl InstallPolicy {
    /// Why a non-forced `frank daemon reload` defers under this policy: `quiet` while a turn or lane is
    /// in flight, `manual` for every unforced reload, and `each-landing` never holds. `--force` is the
    /// explicit override.
    pub fn reload_hold(self, in_flight: usize) -> Option<&'static str> {
        match self {
            Self::Quiet if in_flight > 0 => {
                Some("update.install = quiet holds the reload while work is in flight")
            }
            Self::Manual => Some("update.install = manual holds an unforced reload"),
            Self::EachLanding | Self::Quiet => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateSettings {
    pub repo: String,
    pub remote: String,
    pub branch: String,
    pub bin_dir: String,
    pub sign_identity: String,
    pub worktree_dir: String,
    pub target_dir: String,
    pub note_commits: usize,
    pub note_skip_subjects: Vec<String>,
    pub note_name_dir: String,
    pub install: InstallPolicy,
    pub install_poll_secs: u64,
    pub ready_wait_secs: u64,
    pub ready_poll_secs: u64,
    pub timings_over_secs: u64,
    pub probes: Vec<String>,
    pub record_build_metrics: bool,
    /// How many replaced builds stay under <binDir>/builds/, the newest. 0 keeps none.
    pub keep_builds: usize,
    /// Files of the update worktree `frank update` and tools/install.sh copy into <binDir>/tools (`update.installedScripts`).
    pub installed_scripts: Vec<String>,
    pub build_script: String,
    pub install_script: String,
    pub probe_script: String,
    pub build_metrics_script: String,
}

impl Group for UpdateSettings {
    type Doc = Settings;
    const KEY: &'static str = "update";
    const ROWS: &'static [SettingMeta] = ROWS;
    /// `frank update` fetches `remote`/`branch` into `worktreeDir`, builds in the dev profile into
    /// `lanes.warmTargetDir` when set, and installs into `binDir`. An empty `repo` refuses the
    /// update.
    const DEFAULTS: &'static str = r#"repo = ""
remote = "origin"
branch = "main"
binDir = "~/.local/bin"
signIdentity = ""
worktreeDir = ""
targetDir = ""
noteCommits = 3
noteSkipSubjects = ["Merge", "FMT:", "WIP:"]
noteNameDir = "manifest"
install = "each-landing"
installPollSecs = 10
readyWaitSecs = 1800
readyPollSecs = 5
timingsOverSecs = 300
probes = ["prompt", "daemon-stable", "turn", "resume", "attach"]
recordBuildMetrics = true
keepBuilds = 5
installedScripts = []
buildScript = ""
installScript = ""
probeScript = ""
buildMetricsScript = ""
"#;
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "update.repo",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The git checkout `frank update` fetches and builds from. Empty refuses the update with an error that names this key. A clone install is told to run git pull and tools/install.sh in the Frank clone it came from; an archive install (`tools/install.sh --prebuilt`, no clone) is told to rerun tools/install.sh --prebuilt with newer binaries, then frank daemon reload. Global layer only: a project file must not be able to point an install at another checkout.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.remote",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "origin",
        doc: "The remote `frank update` fetches. Its branch is `update.branch`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.branch",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "main",
        doc: "The branch `frank update` builds, taken from `update.remote`. A commit on that branch is what a run installs. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.binDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "~/.local/bin",
        doc: "The directory `frank update` installs `frank`, `frank-daemon`, `frank-panel`, `frank-chan`, `frank-factory`, `frank-remind`, `frank-omfg`, `frank-extract` and `frank-github` into. Same path rules as `lanes.targetDir`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.signIdentity",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "",
        doc: "The codesign identity `frank update` signs each of the nine installed binaries with, after copying it into `update.binDir`: `codesign --force --sign <identity> --identifier <name>` on each copy, then `codesign --verify --strict`, and a failed sign or check fails the install before anything is renamed into place. Use a keychain identity such as `Apple Development: <name> (<team>)`, or its hash, so a file-access approval given to `frank-daemon` (a removable volume, say) survives installs; the first signed install makes macOS ask for keychain access to the key once, so allow it. Empty signs each copy ad hoc (`--sign -`) under the same stable `--identifier <name>` on macOS, and signs nothing elsewhere. That keeps the identifier fixed across installs, but macOS keys a file-access approval to each ad-hoc build, so it is lost at every install. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.worktreeDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The detached worktree `frank update` builds in, never your checkout. Empty means `update/wt` under the agent directory. The path stays put between runs so the warm target's cargo fingerprints still match. Same path rules as `lanes.targetDir`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.targetDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The cargo target `frank update` builds into and stamps with the sha it built. Empty uses `lanes.warmTargetDir`, then `lanes.targetDir`, then `$LAND_STATE/target` (`/tmp/frank-land/target`). Only `frank update` reads it; a lane's target does not change. Same path rules as `lanes.targetDir`. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.noteCommits",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "3",
        doc: "Most commit subjects the update note lists under each landed unit, oldest first. The rest are counted as `+N more`. 0 lists the unit names only. The note is what `frank update` prints and what a chat prints after the daemon reloads onto the new build. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.noteSkipSubjects",
        category: Category::Build,
        ty: SettingTy::List("str"),
        default: r#"["Merge", "FMT:", "WIP:"]"#,
        doc: "Commit subjects the update note leaves out of a unit's list and out of its `+N more` count: any subject that starts with one of these. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.noteNameDir",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "manifest",
        doc: "The directory in `update.repo` whose files name a landed unit in the update note. A lane lands as `frank/lane/lane-N`, which says nothing, so a unit whose own commits add exactly one file there is named after it (`manifest/size-caps.md` names `size-caps`), with the lane id after the name. A unit that adds none or several is named by the word that all its subjects start with before a colon, skipped subjects aside, else it keeps the lane id. Empty turns the file naming off. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.install",
        category: Category::Build,
        ty: SettingTy::Enum(&["each-landing", "quiet", "manual"]),
        default: "each-landing",
        doc: "When a landing installs `frank` into `update.binDir`. `each-landing` installs after every landing. `quiet` installs once no chat turn or lane runs, and a landing during an install queues one re-run; a landing that must wait writes its sha and one detached waiter installs it once the daemon is quiet. The daemon holds its own exec while a turn or lane runs under `quiet`, so a reload never cuts one. `manual` installs nothing from a landing: run `frank update` by hand. `frank update` run by hand installs at once under every value. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.installPollSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "10",
        doc: "Under `update.install = quiet`, the seconds between the waiter's looks at whether the daemon is quiet. 0 counts as 1. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.readyWaitSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "1800",
        doc: "How long `frank host update` waits for a peer's daemon to answer this build. Every update waits, after its `frank daemon start` (which adopts a daemon already running) or after the update's `frank daemon reload` went to it. The peer daemon binds its socket only after its state loads, which can take many minutes on a busy disk. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.readyPollSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "5",
        doc: "The seconds between `frank host update`'s probes of a peer's daemon during the wait for it to answer. Global layer only. 0 counts as 1.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.timingsOverSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "300",
        doc: "The build time, in seconds, past which an update keeps cargo's --timings report of that build beside the update target as <target>-timing-<sha8>.html. The build time includes its wait for a build slot. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.probes",
        category: Category::Build,
        ty: SettingTy::List("str"),
        default: r#"["prompt", "daemon-stable", "turn", "resume", "attach"]"#,
        doc: "The probe names `frank update` passes to `update.probeScript` after a successful install; a probe runs only when both keys are set. The script runs detached: this update does not wait for it or read its results, which land in `data/probes-after-install.out` under the agent directory, and a later install waits for it to finish. `frank update` itself checks `frank config show` and the installed `frank --version`, and prints the running daemon's build when it differs. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.recordBuildMetrics",
        category: Category::Build,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether `frank update` starts the `update.buildMetricsScript` script in the update worktree as a detached background job after a successful install, with `--build <sha> --prev <sha>`. Its output appends to `data/build-metrics.log` under the agent directory. The install never waits for it and never fails because of it. `false` starts nothing. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.installedScripts",
        category: Category::Build,
        ty: SettingTy::List("path"),
        default: "[]",
        doc: "Files of the update worktree that `frank update` and the install script copy into `<binDir>/tools` under their own file names, so a launchd job runs the installed copy and never a checkout's. Empty, the default, copies none. A relative path resolves against the update worktree. A project layer may set it for its own scripts, and its list replaces the global one.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.buildScript",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The build-slot script `frank update` runs in the update worktree as `<script> update-<sha> cargo build ...`, so the build queues through the machine's build slots. Empty refuses `frank update` with a message that names this key. A relative path resolves against the update worktree. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.installScript",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The install script `frank update` runs in the update worktree with `--seed-only --prefix <update.binDir>` to refresh the shipped seats after an install. Empty is a failure that names the key. A relative path resolves against the update worktree. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.probeScript",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The probe script `frank update` runs after an install with the names in `update.probes`, once for all of them. Empty runs none: with `update.probes` set, `frank update` prints `no probes configured: update.probeScript is empty`. A relative path resolves against the update worktree. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.buildMetricsScript",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "",
        doc: "The script `frank update` starts as a detached background job after a successful install, with `--build <sha> --prev <sha>`, when `update.recordBuildMetrics` is true. Its output appends to `data/build-metrics.log` under the agent directory. Empty starts nothing. A relative path resolves against the update worktree. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "update.keepBuilds",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "5",
        doc: "How many replaced builds `frank update` keeps under `update.binDir`'s `builds/` directory, newest first, with older ones removed; 0 keeps none, `frank update --list` prints them, `--rollback` puts one back, and the default is 5. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let update = settings.get::<UpdateSettings>();
    Some(match id {
        "update.repo" => update.repo.clone(),
        "update.remote" => update.remote.clone(),
        "update.branch" => update.branch.clone(),
        "update.binDir" => crate::gate::derived_value(settings, "update.binDir"),
        "update.signIdentity" => update.sign_identity.clone(),
        "update.worktreeDir" => update.worktree_dir.clone(),
        "update.targetDir" => update.target_dir.clone(),
        "update.noteCommits" => update.note_commits.to_string(),
        "update.noteSkipSubjects" => update.note_skip_subjects.join(", "),
        "update.noteNameDir" => update.note_name_dir.clone(),
        "update.install" => match update.install {
            InstallPolicy::EachLanding => "each-landing",
            InstallPolicy::Quiet => "quiet",
            InstallPolicy::Manual => "manual",
        }
        .to_string(),
        "update.installPollSecs" => update.install_poll_secs.to_string(),
        "update.readyWaitSecs" => update.ready_wait_secs.to_string(),
        "update.readyPollSecs" => update.ready_poll_secs.to_string(),
        "update.timingsOverSecs" => update.timings_over_secs.to_string(),
        "update.probes" => update.probes.join(", "),
        "update.recordBuildMetrics" => update.record_build_metrics.to_string(),
        "update.keepBuilds" => update.keep_builds.to_string(),
        "update.installedScripts" => update.installed_scripts.join(", "),
        "update.buildScript" => update.build_script.clone(),
        "update.installScript" => update.install_script.clone(),
        "update.probeScript" => update.probe_script.clone(),
        "update.buildMetricsScript" => update.build_metrics_script.clone(),
        _ => return None,
    })
}
