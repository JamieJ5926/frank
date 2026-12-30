use super::*;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InitSettings {
    pub seed_dir: String,
    pub volume_projects_dir: String,
    pub volume_lanes_dir: String,
    pub volume_scratch_dir: String,
}

impl Group for InitSettings {
    type Doc = Settings;
    const KEY: &'static str = "init";
    const ROWS: &'static [SettingMeta] = ROWS;
    /// `frank init` copies the seed directory `init.seedDir` names, `../share/frank/seed` beside the
    /// binary's directory by default.
    const DEFAULTS: &'static str = r#"seedDir = "../share/frank/seed"
volumeProjectsDir = "Projects"
volumeLanesDir = "lanes"
volumeScratchDir = "scratch"
"#;
}

/// The global settings file a new install is seeded with on Linux: writes `sandbox.mode = "bubblewrap"`
/// into `path` when bubblewrap works here (`frank_sandbox::bubblewrap_works`), and nothing otherwise.
/// Returns whether it wrote the key. Off Linux it writes nothing and returns false.
pub fn first_sandbox_mode(path: &std::path::Path) -> anyhow::Result<bool> {
    if !cfg!(target_os = "linux") || !frank_sandbox::bubblewrap_works() {
        return Ok(false);
    }
    write_value(path, "sandbox.mode", "bubblewrap")?;
    Ok(true)
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "init.seedDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "../share/frank/seed",
        doc: "The seed directory `frank init` copies from, `../share/frank/seed` by default: the layout the installer writes, beside the binary's directory. Same path rules as `update.binDir`: `~` expands to the home directory, and a relative path is taken under the binary's directory. Empty is an error. Global layer only. `frank init --seed-from` first refreshes that seed directory from the given folder; when the seed is an installed location (beside the installed binary, or under `update.binDir`) and the target agent directory is a different agent directory, the refresh is refused and names both the seed path and the agent directory path, so a scratch run cannot rewrite the installed seed. Allowed: a seed equal to the `--seed-from` folder (the refresh is then a no-op), a seed inside the target agent directory, and any seed when the target is the live agent directory of the install the seed belongs to, by identity: the resolved target equals the bin directory's parent or grandparent joined with the agent directory name, for every matched root (the running binary's directory, and `update.binDir` from settings, which carries the same live allow). The parent covers an exe or bin dir directly under home (the home directory's `bin` folder, its agent folder under it); the grandparent covers one in a prefix's `bin` folder or the conventional `.local/bin` under home (the prefix's agent folder, the home directory's own agent folder). The live allow needs no companions and no marker beside the binary. The process `HOME` never allows the refresh: a scratch `HOME` under which the target is the default agent directory still cannot rewrite an installed seed that sits outside it.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "init.volumeProjectsDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "Projects",
        doc: "The folder on the volume `frank init --volume NAME` makes for projects, `Projects` by default, relative to the volume's top folder. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "init.volumeLanesDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "lanes",
        doc: "The folder on the volume `frank init --volume NAME` makes for lane worktrees, `lanes` by default, relative to the volume's top folder. `frank init --volume` points `lanes.workspaceDir` at this folder. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "init.volumeScratchDir",
        category: Category::Build,
        ty: SettingTy::Path,
        default: "scratch",
        doc: "The folder on the volume `frank init --volume NAME` makes for scratch work, `scratch` by default, relative to the volume's top folder. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let init = settings.get::<InitSettings>();
    Some(match id {
        "init.seedDir" => init.seed_dir.clone(),
        "init.volumeProjectsDir" => init.volume_projects_dir.clone(),
        "init.volumeLanesDir" => init.volume_lanes_dir.clone(),
        "init.volumeScratchDir" => init.volume_scratch_dir.clone(),
        _ => return None,
    })
}
