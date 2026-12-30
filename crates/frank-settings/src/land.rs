use super::*;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LandSettings {
    pub target_ref: String,
    pub live_command: Vec<String>,
    pub command_timeout_secs: u64,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "land.targetRef",
        category: Category::Build,
        ty: SettingTy::Str,
        default: "",
        doc: "Git ref frank land merges the worktree into. Empty refuses the land and asks for this key.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "land.liveCommand",
        category: Category::Build,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Command frank land runs in the target checkout after the merge. Empty skips the step. A nonzero exit undoes the merge and leaves the target ref unchanged, unless the ref moved after this merge, in which case that newer ref stays.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "land.commandTimeoutSecs",
        category: Category::Build,
        ty: SettingTy::Int,
        default: "1200",
        doc: "Seconds `land.liveCommand` may run, and the execution bound for each detached stale-batch retry run (the batch lander after a STALE refusal). A command still running at the limit is killed with its process group. A timed-out live command is a failed live step: the merge is undone unless the target ref moved after this merge. The settle no longer waits for a stale batch: the retry runs detached in the daemon's coalescer, and the wait in that queue before a batch executes is not bounded by this value. 0 is not allowed. 1200 matches `lanes.landTimeoutSecs`, the p99 gate tail, so a normal gate is not cut short.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "land.targetRef" => settings.get::<LandSettings>().target_ref.clone(),
        "land.liveCommand" => list_value(&settings.get::<LandSettings>().live_command),
        "land.commandTimeoutSecs" => settings
            .get::<LandSettings>()
            .command_timeout_secs
            .to_string(),
        _ => return None,
    })
}

/// The trunk ref a landing merges into and a landed check reads: `land.targetRef` when set, else
/// `<update.remote>/<update.branch>`.
pub fn trunk_ref(settings: &Settings) -> String {
    let target = &settings.get::<LandSettings>().target_ref;
    if !target.is_empty() {
        return target.clone();
    }
    let update = settings.get::<crate::update::UpdateSettings>();
    format!("{}/{}", update.remote, update.branch)
}

fn list_value(items: &[String]) -> String {
    if items.is_empty() {
        "[]".to_string()
    } else {
        items.join(",")
    }
}

pub fn check(settings: &Settings) -> Result<()> {
    ensure!(
        settings.get::<LandSettings>().command_timeout_secs >= 1,
        "land.commandTimeoutSecs must be at least 1, got 0"
    );
    Ok(())
}

impl Group for LandSettings {
    type Doc = Settings;
    const KEY: &'static str = "land";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# frank land. An empty targetRef refuses the land. An empty command skips that step.
targetRef = ""
liveCommand = []
commandTimeoutSecs = 1200
"#;
}
